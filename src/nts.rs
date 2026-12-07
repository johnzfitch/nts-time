//! One server: NTS key exchange, then a few authenticated NTPv4 exchanges, keeping every
//! sample and the lowest-delay one.

use std::io::Cursor;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use statime_base::PollInterval;
use statime_ntp::{Cipher, KeyExchangeClient, NtpPacket, NtpVersion};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::time::timeout;

pub(crate) const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

#[derive(Serialize, Clone)]
pub(crate) struct Sample {
    /// Local send time, nanoseconds since the Unix epoch.
    pub(crate) t1_unix_ns: u128,
    /// Server receive / transmit times and local receive time, seconds after t1.
    pub(crate) t2_rel: f64,
    pub(crate) t3_rel: f64,
    pub(crate) t4_rel: f64,
    pub(crate) offset: f64,
    pub(crate) delay: f64,
    pub(crate) stratum: u8,
    pub(crate) root_delay: f64,
    pub(crate) root_dispersion: f64,
}

impl Sample {
    /// Half-width λ of the error interval around `offset`: half the round trip, the server's
    /// root distance, and a 2 ms floor for local jitter.
    pub(crate) fn radius(&self) -> f64 {
        self.delay / 2.0 + self.root_delay / 2.0 + self.root_dispersion + 0.002
    }
}

#[derive(Serialize)]
pub(crate) struct ServerResult {
    pub(crate) host: String,
    pub(crate) group: String,
    pub(crate) ke_ms: Option<f64>,
    pub(crate) ntp_server: Option<String>,
    pub(crate) samples: Vec<Sample>,
    /// One per request that failed, so that with `samples` they count the requests made.
    pub(crate) sample_errors: Vec<String>,
    /// Addresses of the NTP server that could not even be set up to ask (no request sent):
    /// kept apart so they never count as samples. Left out of the log when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) address_errors: Vec<String>,
    pub(crate) best: Option<Sample>,
    pub(crate) error: Option<String>,
}

/// Era-less NTP timestamp (32.32 fixed point, as on the wire) and Unix nanoseconds.
/// statime-ntp no longer exports its timestamp type, so the arithmetic is done here.
pub(crate) fn to_ntp(t: SystemTime) -> Result<(u64, u128), String> {
    let d = t
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "clock before 1970")?;
    let secs = (d.as_secs() + NTP_UNIX_OFFSET) as u32; // era wrap is handled by ntp_diff
    let frac = (u64::from(d.subsec_nanos()) << 32) / 1_000_000_000;
    Ok(((u64::from(secs) << 32) | frac, d.as_nanos()))
}

/// Signed `a - b` in seconds; wrapping subtraction picks the nearest era (RFC 5905).
pub(crate) fn ntp_diff(a: u64, b: u64) -> f64 {
    a.wrapping_sub(b) as i64 as f64 / 4_294_967_296.0
}

/// The server's receive (T2) and transmit (T3) timestamps from an NTPv4 header of at least
/// 48 bytes (RFC 5905, figure 8).
fn server_times(header: &[u8]) -> (u64, u64) {
    let at = |i: usize| u64::from_be_bytes(header[i..i + 8].try_into().expect("8 bytes"));
    (at(32), at(40))
}

/// From the four timestamps of one exchange: T2, T3 and T4 in seconds after T1, then the
/// clock offset and the round-trip delay (RFC 5905, 8).
fn exchange_times(t1: u64, t2: u64, t3: u64, t4: u64) -> [f64; 5] {
    let (t2_rel, t3_rel, t4_rel) = (ntp_diff(t2, t1), ntp_diff(t3, t1), ntp_diff(t4, t1));
    let offset = (t2_rel + (t3_rel - t4_rel)) / 2.0;
    let delay = t4_rel - (t3_rel - t2_rel);
    [t2_rel, t3_rel, t4_rel, offset, delay]
}

/// Every server's `connect` (key exchange) finishes before any server's `sample` (timing)
/// starts; within each phase they all run at once. Each `connect` runs on a thread of its
/// own, with a runtime of its own (`own_runtime`), so one that blocks its thread delays no
/// other server's and runs down no other server's timeouts; the samples then share `rt`.
/// See [`connect_server`] for why.
pub(crate) fn in_two_phases<T: Send, S: Future>(
    rt: &tokio::runtime::Runtime,
    connects: impl IntoIterator<Item = impl FnOnce() -> T + Send>,
    sample: impl FnMut(T) -> S,
    progress: &mut dyn FnMut(usize, usize),
) -> Vec<S::Output> {
    let connected: Vec<T> = std::thread::scope(|scope| {
        let threads: Vec<_> = connects.into_iter().map(|c| scope.spawn(c)).collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    rt.block_on(join_in_order(connected.into_iter().map(sample), progress))
}

/// A runtime for one thread.
pub(crate) fn own_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// `f` on a runtime of its own, as phase one runs each server (see `in_two_phases`). The
/// runtime is let go without waiting for work it handed to its blocking pool: a name lookup
/// that hangs past its timeout must not hold every server out of phase two.
pub(crate) fn on_own_runtime<F: Future>(f: F) -> F::Output {
    let rt = own_runtime();
    let out = rt.block_on(f);
    rt.shutdown_background();
    out
}

/// Runs every future concurrently on the current task and returns their outputs in the
/// order given, whatever order they finish in. `progress(done, total)` is called as each one
/// finishes. (A local stand-in for `futures::future::join_all`, without the dependency.)
pub(crate) async fn join_in_order<F: Future>(
    futures: impl IntoIterator<Item = F>,
    progress: &mut dyn FnMut(usize, usize),
) -> Vec<F::Output> {
    let mut pending: Vec<_> = futures.into_iter().map(Box::pin).collect();
    let mut out: Vec<Option<F::Output>> = pending.iter().map(|_| None).collect();
    let (total, mut done) = (pending.len(), 0);
    std::future::poll_fn(|cx| {
        for (slot, fut) in out.iter_mut().zip(pending.iter_mut()) {
            if slot.is_none()
                && let std::task::Poll::Ready(v) = fut.as_mut().poll(cx)
            {
                *slot = Some(v);
                done += 1;
                progress(done, total);
            }
        }
        if done == total {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    out.into_iter()
        .map(|v| v.expect("every future finished"))
        .collect()
}

/// A server's NTS session after key exchange, ready to be sampled.
pub(crate) struct Session {
    /// One per request: `samples` of them, then spares for trying another address.
    cookies: Vec<Vec<u8>>,
    samples: usize,
    c2s: Box<dyn Cipher>,
    s2c: Box<dyn Cipher>,
    /// Connected to `addr`, one of the NTP server's addresses. A plain socket, as phase one
    /// runs on a runtime of its own: phase two's runtime takes it over (`UdpSocket::from_std`).
    sock: std::net::UdpSocket,
    addr: SocketAddr,
    /// The server's other addresses, in the resolver's order, not tried yet.
    others: Vec<SocketAddr>,
    /// The NTP server as the key exchange named it, `host:port`.
    name: String,
    reply_timeout: Duration,
}

/// How many more of an NTP server's addresses are tried when the first gives no answer at
/// all: a name with an IPv6 address on a PC without an IPv6 route, say. Each costs a cookie
/// and at most one more reply timeout.
const MORE_ADDRESSES: usize = 2;

/// Whether a failed exchange is one that another address of the server might answer: no
/// valid reply at all, or the request could not be sent. Not a reply that was authentic and
/// turned down (kiss-o'-death, unsynchronised, implausible): that is the server's answer.
fn unanswered(error: &str) -> bool {
    error.starts_with("no valid response") || error.starts_with("send") || error.starts_with("recv")
}

/// The resolver's addresses with IPv4 and IPv6 taking turns, starting with the family the
/// resolver put first (as Happy Eyeballs, RFC 8305, orders them), so that the second address
/// tried is of the other family whenever there is one. Otherwise a PC without a working IPv6
/// route could spend every try on a name's IPv6 addresses and never reach its IPv4 ones.
/// Within a family, the resolver's order is kept.
fn alternate_families(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else {
        return addrs;
    };
    let first_v4 = first.is_ipv4();
    let (mut same, mut other): (std::collections::VecDeque<_>, std::collections::VecDeque<_>) =
        addrs.into_iter().partition(|a| a.is_ipv4() == first_v4);
    let mut out = Vec::with_capacity(same.len() + other.len());
    while !same.is_empty() || !other.is_empty() {
        out.extend(same.pop_front());
        out.extend(other.pop_front());
    }
    out
}

/// A nonblocking UDP socket connected to `addr`, for any runtime to take over. (Connecting a
/// UDP socket sends nothing, so it never waits.)
fn connect_udp(addr: SocketAddr) -> Result<std::net::UdpSocket, String> {
    let bind = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = std::net::UdpSocket::bind(bind).map_err(|e| format!("bind for {addr}: {e}"))?;
    sock.connect(addr)
        .map_err(|e| format!("connect udp {addr}: {e}"))?;
    sock.set_nonblocking(true)
        .map_err(|e| format!("udp {addr}: {e}"))?;
    Ok(sock)
}

/// `sock` on the runtime this runs on.
fn on_this_runtime(sock: std::net::UdpSocket, addr: SocketAddr) -> Result<UdpSocket, String> {
    UdpSocket::from_std(sock).map_err(|e| format!("udp {addr}: {e}"))
}

/// Phase one for a server: NTS key exchange, resolving the NTP address and connecting the
/// socket. `None` (with `error` set) when any of that fails.
///
/// Kept apart from sampling because key exchange is not all asynchronous: on Windows the
/// certificate check (`CertGetCertificateChain`, which may fetch revocation data for up to
/// 10 s) and the TLS handshake's own computation block the thread. Every server shares one
/// thread, so a block during another server's exchange would delay reading its reply and
/// add to its measured delay, and would run down its timeouts. So each server's key exchange
/// has a thread of its own, and every one finishes before any server is timed (see
/// `in_two_phases`).
pub(crate) async fn connect_server(
    ke: &KeyExchangeClient,
    host: &str,
    group: &str,
    n: usize,
) -> (ServerResult, Option<Session>) {
    let mut r = ServerResult {
        host: host.into(),
        group: group.into(),
        ke_ms: None,
        ntp_server: None,
        samples: vec![],
        sample_errors: vec![],
        address_errors: vec![],
        best: None,
        error: None,
    };
    match key_exchange(ke, &mut r, n).await {
        Ok(session) => (r, Some(session)),
        Err(e) => {
            r.error = Some(e);
            (r, None)
        }
    }
}

/// Phase two for a server: the authenticated NTP exchanges, keeping the lowest-delay sample.
/// Until a reply comes, an address that gives no answer is left for the server's next one
/// (at most `MORE_ADDRESSES` more); once one has answered, the rest of the samples go there.
pub(crate) async fn sample_server(mut r: ServerResult, session: Option<Session>) -> ServerResult {
    if let Some(session) = session {
        let Session {
            cookies,
            samples,
            c2s,
            s2c,
            sock,
            mut addr,
            others,
            name,
            reply_timeout,
        } = session;
        let mut sock = match on_this_runtime(sock, addr) {
            Ok(s) => s,
            Err(e) => {
                r.error = Some(e);
                return r;
            }
        };
        let c2s: Option<&dyn Cipher> = Some(c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(s2c.as_ref());
        let mut others = others.into_iter();
        let mut switched = 0;
        let mut counted = 0;
        for (i, cookie) in cookies.iter().enumerate() {
            if counted == samples {
                break;
            }
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            match one_sample(&sock, cookie, &c2s, &s2c, reply_timeout).await {
                Ok(s) => {
                    r.samples.push(s);
                    counted += 1;
                }
                Err(e) => {
                    r.sample_errors.push(format!("{addr}: {e}"));
                    let mut moved = false;
                    if r.samples.is_empty() && unanswered(&e) && switched < MORE_ADDRESSES {
                        for next in others.by_ref() {
                            match connect_udp(next).and_then(|s| on_this_runtime(s, next)) {
                                Ok(s) => {
                                    (sock, addr) = (s, next);
                                    moved = true;
                                    break;
                                }
                                Err(e) => r.address_errors.push(e),
                            }
                        }
                    }
                    if moved {
                        // This request does not count against the samples: it is made again
                        // to the next address, with a spare cookie.
                        switched += 1;
                        r.ntp_server = Some(format!("{name} ({addr})"));
                    } else {
                        counted += 1;
                    }
                }
            }
        }
        if r.samples.is_empty() {
            r.error = Some("no valid authenticated responses".into());
        }
    }
    r.best = r
        .samples
        .iter()
        .min_by(|a, b| a.delay.total_cmp(&b.delay))
        .cloned();
    r
}

async fn key_exchange(
    ke: &KeyExchangeClient,
    r: &mut ServerResult,
    n: usize,
) -> Result<Session, String> {
    let ke_start = Instant::now();
    let tcp = timeout(
        Duration::from_secs(5),
        TcpStream::connect((r.host.as_str(), 4460)),
    )
    .await
    .map_err(|_| "NTS-KE connect timed out".to_string())?
    .map_err(|e| format!("NTS-KE connect: {e}"))?;
    let res = timeout(
        Duration::from_secs(10),
        ke.exchange_keys(tcp, r.host.clone(), std::iter::empty()),
    )
    .await
    .map_err(|_| "NTS-KE timed out".to_string())?
    .map_err(|e| format!("NTS-KE: {e}"))?;
    r.ke_ms = Some(ke_start.elapsed().as_secs_f64() * 1e3);

    let mut nts = res.nts;
    // Each request consumes its own cookie; cookies are never reused. Spares, when the
    // server gave enough, for asking another of its addresses (see `sample_server`).
    let cookies: Vec<Vec<u8>> = (0..n + MORE_ADDRESSES)
        .filter_map(|_| nts.get_cookie())
        .collect();
    let (c2s, s2c) = (*nts).get_keys();

    // Every address now, in phase one, so phase two never waits on the resolver.
    let mut addrs: Vec<SocketAddr> = vec![];
    for a in timeout(
        Duration::from_secs(5),
        lookup_host((res.remote.as_str(), res.port)),
    )
    .await
    .map_err(|_| format!("resolve {}: timed out", res.remote))?
    .map_err(|e| format!("resolve {}: {e}", res.remote))?
    {
        if !addrs.contains(&a) {
            addrs.push(a);
        }
    }
    let name = format!("{}:{}", res.remote, res.port);
    let mut addrs = alternate_families(addrs).into_iter();
    let mut problems = vec![];
    for addr in addrs.by_ref() {
        match connect_udp(addr) {
            Ok(sock) => {
                r.ntp_server = Some(format!("{name} ({addr})"));
                r.address_errors = problems;
                return Ok(Session {
                    cookies,
                    samples: n,
                    c2s,
                    s2c,
                    sock,
                    addr,
                    others: addrs.collect(),
                    name,
                    reply_timeout: Duration::from_secs(3),
                });
            }
            Err(e) => problems.push(e),
        }
    }
    Err(if problems.is_empty() {
        format!("resolve {}: no address", res.remote)
    } else {
        problems.join("; ")
    })
}

pub(crate) async fn one_sample(
    sock: &UdpSocket,
    cookie: &[u8],
    c2s: &Option<&dyn Cipher>,
    s2c: &Option<&dyn Cipher>,
    response_timeout: Duration,
) -> Result<Sample, String> {
    // Ask for one replacement cookie; we do not keep them between runs anyway.
    let (packet, id) = NtpPacket::nts_poll_message(cookie, 1, PollInterval::from_byte(6));
    let mut buf = [0u8; 1024];
    let mut cur = Cursor::new(&mut buf[..]);
    packet
        .serialize(&mut cur, c2s, None)
        .map_err(|e| format!("serialize: {e}"))?;
    let len = cur.position() as usize;

    // Bound draining: a peer continuously sending datagrams must not prevent the request.
    // Request identifiers below reject any stale packets left in the queue.
    let mut rbuf = [0u8; 2048];
    for _ in 0..32 {
        if sock.try_recv(&mut rbuf).is_err() {
            break;
        }
    }

    let t1 = SystemTime::now();
    let deadline = Instant::now() + response_timeout;
    timeout(response_timeout, sock.send(&buf[..len]))
        .await
        .map_err(|_| "send timed out".to_string())?
        .map_err(|e| format!("send: {e}"))?;
    let mut last_rejection = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // timeout() alone is insufficient when recv() is continuously ready.
        if left.is_zero() {
            return Err(format!(
                "no valid response before deadline; last rejection: {last_rejection:?}"
            ));
        }
        let received = timeout(left, sock.recv(&mut rbuf)).await.map_err(|_| {
            format!("no valid response before deadline; last rejection: {last_rejection:?}")
        })?;
        let n = match received {
            Ok(n) => n,
            Err(e) => match datagram_error(&e) {
                Some(what) => {
                    last_rejection = Some(what.into());
                    continue;
                }
                None => return Err(format!("recv: {e}")),
            },
        };
        let t4 = SystemTime::now();

        // Fails if the NTS authenticator does not decrypt with our server-to-client key.
        let resp = match NtpPacket::deserialize(&rbuf[..n], s2c) {
            Ok((p, _)) => p,
            Err(e) => {
                last_rejection = Some(format!("rejected packet: {e}"));
                continue;
            }
        };
        // Requires our unique identifier inside the authenticated part and our origin timestamp.
        if !resp.valid_server_response(id, true) {
            // not a reply to this request; keep waiting until the deadline
            last_rejection = Some("response does not match this request".into());
            continue;
        }
        // An NTS NAK is the one reply statime-ntp accepts without an authenticator, and the
        // identifier and origin timestamp it echoes travel in clear in our request. Anyone who
        // can see the request can forge one, so it must not end the wait (RFC 8915, 5.7).
        if resp.is_kiss_ntsn() {
            last_rejection = Some("unauthenticated NTS NAK".into());
            continue;
        }
        // Every other kiss code only gets this far with a valid authenticator.
        if resp.is_kiss() {
            return Err(format!("kiss-o'-death {:?}", resp.reference_id()));
        }
        // statime-ntp no longer exports its mode, leap or timestamp types, so those fields are
        // read from the NTPv4 header bytes. The header is NTS associated data, and it is
        // authenticated by this point: deserialize() checked the authenticator if there was
        // one, valid_server_response(id, true) required our identifier inside the
        // authenticated part, and the one reply allowed without an authenticator, the NTS
        // NAK, was turned away above. Keep these field reads after all three.
        let raw = &rbuf[..n];
        if resp.version() != NtpVersion::V4 || raw[0] & 0x07 != 4 {
            return Err("unexpected version or mode".into());
        }
        // Leap bits 3: the server is not synchronised (and has no way to say "unknown" in v4).
        if raw[0] >> 6 == 3 {
            return Err("server reports itself unsynchronised".into());
        }
        let stratum = resp.stratum();
        if !(1..=15).contains(&stratum) {
            return Err(format!("bad stratum {stratum}"));
        }
        let (t1n, t1_unix_ns) = to_ntp(t1)?;
        let (t4n, _) = to_ntp(t4)?;
        let (t2, t3) = server_times(raw);
        let [t2_rel, t3_rel, t4_rel, offset, delay] = exchange_times(t1n, t2, t3, t4n);
        let root_delay = resp.root_delay().to_seconds();
        let root_dispersion = resp.root_dispersion().to_seconds();
        if !(0.0..=2.0).contains(&delay) || t3_rel < t2_rel {
            return Err(format!("implausible timestamps (delay {delay:.6} s)"));
        }
        // statime-ntp 0.1.0 parses both root fields as unsigned, so a negative value cannot
        // arrive off the wire today; the selector must still never see one.
        if root_delay < 0.0 || root_dispersion < 0.0 {
            return Err("negative root delay or dispersion".into());
        }
        if root_delay / 2.0 + root_dispersion > 1.0 {
            return Err("server root distance above 1 s".into());
        }
        if !offset.is_finite() {
            return Err("non-finite offset".into());
        }
        return Ok(Sample {
            t1_unix_ns,
            t2_rel,
            t3_rel,
            t4_rel,
            offset,
            delay,
            stratum,
            root_delay,
            root_dispersion,
        });
    }
}

/// Receive errors that describe a single datagram or ICMP message, not a broken socket.
/// Windows reports these on connected UDP sockets, and an attacker who cannot see the
/// request can still provoke the ICMP ones, so none of them may end the wait for a reply.
pub(crate) fn datagram_error(e: &std::io::Error) -> Option<&'static str> {
    match e.raw_os_error() {
        Some(10040) => Some("oversized datagram"), // WSAEMSGSIZE, instead of truncating
        Some(10052) => Some("ICMP time exceeded"), // WSAENETRESET
        Some(10054) => Some("ICMP port unreachable"), // WSAECONNRESET
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// statime-ntp hides the header field types, so tests take field values from a plain
    /// NTPv4 header parsed by the library itself.
    fn header_template(leap: u8, mode: u8, receive: u64) -> NtpPacket<'static> {
        let mut b = [0u8; 48];
        b[0] = (leap << 6) | (4 << 3) | mode;
        b[32..40].copy_from_slice(&receive.to_be_bytes());
        NtpPacket::deserialize(&b, &statime_ntp::NoCipher)
            .unwrap()
            .0
            .into_owned()
    }

    #[test]
    fn only_a_server_that_does_not_answer_is_asked_at_its_next_address() {
        assert!(unanswered(
            "no valid response before deadline; last rejection: None"
        ));
        assert!(unanswered(
            "send: A socket operation was attempted to an unreachable network. (os error 10051)"
        ));
        assert!(!unanswered("kiss-o'-death RATE"));
        assert!(!unanswered("server reports itself unsynchronised"));
        assert!(!unanswered("implausible timestamps (delay 3.000000 s)"));
    }

    #[test]
    fn the_second_address_tried_is_of_the_other_family() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let (v6a, v6b, v6c) = (
            a("[2001:db8::1]:123"),
            a("[2001:db8::2]:123"),
            a("[2001:db8::3]:123"),
        );
        let (v4a, v4b) = (a("192.0.2.1:123"), a("192.0.2.2:123"));
        // Codex's case: three IPv6 addresses ahead of the IPv4 ones.
        assert_eq!(
            alternate_families(vec![v6a, v6b, v6c, v4a, v4b]),
            vec![v6a, v4a, v6b, v4b, v6c]
        );
        assert_eq!(alternate_families(vec![v4a, v4b, v6a]), vec![v4a, v6a, v4b]);
        // One family: the resolver's order exactly.
        assert_eq!(alternate_families(vec![v6c, v6a, v6b]), vec![v6c, v6a, v6b]);
        assert_eq!(alternate_families(vec![]), vec![]);
    }

    /// Answers each request on `server` as a synchronised stratum-1 server would.
    async fn answer(server: &UdpSocket, count: usize) {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        for _ in 0..count {
            let mut buf = [0u8; 2048];
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let (mut packet, _) = NtpPacket::deserialize(&buf[..n], &c2s).unwrap();
            let now = to_ntp(SystemTime::now()).unwrap().0;
            let fields = header_template(0, 4, now);
            packet.set_mode(fields.mode());
            packet.set_stratum(1);
            packet.set_leap(fields.leap());
            packet.set_origin_timestamp(packet.transmit_timestamp());
            packet.set_receive_timestamp(fields.receive_timestamp());
            packet.set_transmit_timestamp(fields.receive_timestamp());
            let mut out = [0u8; 2048];
            let mut cur = Cursor::new(&mut out[..]);
            packet.serialize(&mut cur, &s2c, None).unwrap();
            let len = cur.position() as usize;
            server.send_to(&out[..len], peer).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_server_silent_at_its_first_address_is_sampled_at_the_next() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (first, second) = (silent.local_addr().unwrap(), server.local_addr().unwrap());
        let keys = statime_ntp::test_cookie();
        let session = Session {
            cookies: vec![vec![0; 32]; 2 + MORE_ADDRESSES],
            samples: 2,
            c2s: keys.c2s,
            s2c: keys.s2c,
            sock: connect_udp(first).unwrap(),
            addr: first,
            // Windows will not connect a socket to 0.0.0.0: no request goes there, so no sample.
            others: vec!["0.0.0.0:123".parse().unwrap(), second],
            name: "ntp.example:123".into(),
            reply_timeout: Duration::from_millis(300),
        };
        let r = ServerResult {
            host: "ntp.example".into(),
            group: "example".into(),
            ke_ms: None,
            ntp_server: Some(format!("ntp.example:123 ({first})")),
            samples: vec![],
            sample_errors: vec![],
            address_errors: vec![],
            best: None,
            error: None,
        };
        // Bounded, so a client that never asks the second address fails here, not hangs.
        let serve = timeout(Duration::from_secs(5), answer(&server, 2));
        let (r, _) = tokio::join!(sample_server(r, Some(session)), serve);
        // Both samples, from the second address; the first one's silence on record.
        assert_eq!(r.samples.len(), 2, "{:?}", r.sample_errors);
        assert!(r.error.is_none());
        assert_eq!(r.ntp_server, Some(format!("ntp.example:123 ({second})")));
        assert_eq!(r.sample_errors.len(), 1);
        assert_eq!(r.address_errors.len(), 1, "{:?}", r.address_errors);
        assert!(r.sample_errors[0].starts_with(&first.to_string()));
    }

    #[test]
    fn servers_are_queried_concurrently_and_reported_in_order() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut seen = Vec::new();
        let start = Instant::now();
        let out = rt.block_on(join_in_order(
            [300u64, 200, 100].map(|ms| async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                ms
            }),
            &mut |done, total| seen.push((done, total)),
        ));
        let elapsed = start.elapsed();
        assert_eq!(
            out,
            [300, 200, 100],
            "results in the order given, not finishing order"
        );
        assert_eq!(seen, [(1, 3), (2, 3), (3, 3)]);
        assert!(
            elapsed < Duration::from_millis(550),
            "ran one after another: {elapsed:?}"
        );
        let empty: Vec<u8> = rt.block_on(join_in_order(
            Vec::<std::future::Ready<u8>>::new(),
            &mut |_, _| {},
        ));
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn malformed_datagram_does_not_discard_later_authenticated_reply() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(server.local_addr().unwrap()).await.unwrap();
        let reply = async {
            let mut buf = [0u8; 2048];
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let (mut packet, _) = NtpPacket::deserialize(&buf[..n], &c2s).unwrap();
            let now = header_template(0, 4, to_ntp(SystemTime::now()).unwrap().0);
            packet.set_mode(now.mode());
            packet.set_stratum(1);
            packet.set_leap(now.leap());
            packet.set_origin_timestamp(packet.transmit_timestamp());
            packet.set_receive_timestamp(now.receive_timestamp());
            packet.set_transmit_timestamp(now.receive_timestamp());
            let mut response_buf = [0u8; 2048];
            let mut response = Cursor::new(&mut response_buf[..]);
            packet.serialize(&mut response, &s2c, None).unwrap();
            let len = response.position() as usize;
            server.send_to(b"not an NTP packet", peer).await.unwrap();
            server.send_to(&[0; 4096], peer).await.unwrap();
            let mut tampered = response_buf[..len].to_vec();
            // Header modification invalidates the NTS tag; the matching identifier alone is insufficient.
            tampered[1] = 2;
            server.send_to(&tampered, peer).await.unwrap();
            // Even a valid authenticator must echo this request's origin timestamp.
            packet.set_origin_timestamp(header_template(0, 4, 0).receive_timestamp());
            packet.set_stratum(3);
            let mut wrong_origin_buf = [0u8; 2048];
            let mut wrong_origin = Cursor::new(&mut wrong_origin_buf[..]);
            packet.serialize(&mut wrong_origin, &s2c, None).unwrap();
            let wrong_len = wrong_origin.position() as usize;
            server
                .send_to(&wrong_origin_buf[..wrong_len], peer)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            server.send_to(&response_buf[..len], peer).await.unwrap();
        };
        let (sample, ()) = tokio::join!(
            one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_secs(3)),
            reply
        );
        assert_eq!(sample.unwrap().stratum, 1);
    }

    /// Builds the authenticated reply a well-behaved server would send to `request`.
    fn genuine_reply(
        request: &[u8],
        c2s: &Option<&dyn Cipher>,
        s2c: &Option<&dyn Cipher>,
    ) -> Vec<u8> {
        let (mut packet, _) = NtpPacket::deserialize(request, c2s).unwrap();
        let now = header_template(0, 4, to_ntp(SystemTime::now()).unwrap().0);
        packet.set_mode(now.mode());
        packet.set_stratum(1);
        packet.set_leap(now.leap());
        packet.set_origin_timestamp(packet.transmit_timestamp());
        packet.set_receive_timestamp(now.receive_timestamp());
        packet.set_transmit_timestamp(now.receive_timestamp());
        let mut buf = [0u8; 2048];
        let mut cur = Cursor::new(&mut buf[..]);
        packet.serialize(&mut cur, s2c, None).unwrap();
        let len = cur.position() as usize;
        buf[..len].to_vec()
    }

    #[tokio::test]
    async fn forged_nts_nak_does_not_discard_later_authenticated_reply() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(server.local_addr().unwrap()).await.unwrap();
        let reply = async {
            let mut buf = [0u8; 2048];
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            // An NTS NAK carries no authenticator: anyone who saw the request (its unique
            // identifier and origin timestamp travel in clear) can forge one.
            let (request, _) = NtpPacket::deserialize(&buf[..n], &c2s).unwrap();
            let nak = NtpPacket::nts_nak_response(request);
            let unkeyed: Option<&dyn Cipher> = None;
            let mut nak_buf = [0u8; 2048];
            let mut cur = Cursor::new(&mut nak_buf[..]);
            nak.serialize(&mut cur, &unkeyed, None).unwrap();
            let nak_len = cur.position() as usize;
            server.send_to(&nak_buf[..nak_len], peer).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            let genuine = genuine_reply(&buf[..n], &c2s, &s2c);
            server.send_to(&genuine, peer).await.unwrap();
        };
        let (sample, ()) = tokio::join!(
            one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_secs(3)),
            reply
        );
        assert_eq!(sample.unwrap().stratum, 1);
    }

    #[tokio::test]
    async fn forged_nts_nak_alone_is_reported_when_no_reply_follows() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(server.local_addr().unwrap()).await.unwrap();
        let reply = async {
            let mut buf = [0u8; 2048];
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let (request, _) = NtpPacket::deserialize(&buf[..n], &c2s).unwrap();
            let nak = NtpPacket::nts_nak_response(request);
            let unkeyed: Option<&dyn Cipher> = None;
            let mut nak_buf = [0u8; 2048];
            let mut cur = Cursor::new(&mut nak_buf[..]);
            nak.serialize(&mut cur, &unkeyed, None).unwrap();
            let nak_len = cur.position() as usize;
            server.send_to(&nak_buf[..nak_len], peer).await.unwrap();
        };
        let (sample, ()) = tokio::join!(
            one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_millis(200)),
            reply
        );
        let error = sample.err().unwrap();
        assert!(error.contains("deadline"), "{error}");
        assert!(error.contains("NTS NAK"), "{error}");
    }

    #[tokio::test]
    async fn only_an_authenticated_kiss_ends_the_wait() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        // Serializes a stratum-0 reply carrying kiss code DENY, with or without the NTS keys.
        let deny = |request: &[u8], authenticated: bool| {
            let (request, _) = NtpPacket::deserialize(request, &c2s).unwrap();
            let unkeyed: Option<&dyn Cipher> = None;
            let (mut packet, cipher) = if authenticated {
                let mut packet = request;
                packet.set_mode(header_template(0, 4, 0).mode());
                packet.set_stratum(0);
                packet.set_origin_timestamp(packet.transmit_timestamp());
                (packet, &s2c)
            } else {
                (NtpPacket::nts_nak_response(request), &unkeyed)
            };
            packet.set_reference_id(statime_ntp::ReferenceId::KISS_DENY);
            let mut buf = [0u8; 2048];
            let mut cur = Cursor::new(&mut buf[..]);
            packet.serialize(&mut cur, cipher, None).unwrap();
            let len = cur.position() as usize;
            buf[..len].to_vec()
        };
        for authenticated in [false, true] {
            let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client.connect(server.local_addr().unwrap()).await.unwrap();
            let reply = async {
                let mut buf = [0u8; 2048];
                let (n, peer) = server.recv_from(&mut buf).await.unwrap();
                let kiss = deny(&buf[..n], authenticated);
                server.send_to(&kiss, peer).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                let genuine = genuine_reply(&buf[..n], &c2s, &s2c);
                server.send_to(&genuine, peer).await.unwrap();
            };
            let (sample, ()) = tokio::join!(
                one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_secs(3)),
                reply
            );
            if authenticated {
                let error = sample.err().unwrap();
                assert!(error.contains("kiss-o'-death"), "{error}");
            } else {
                assert_eq!(sample.unwrap().stratum, 1);
            }
        }
    }

    #[tokio::test]
    async fn icmp_port_unreachable_does_not_end_the_wait_early() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        // A port nothing listens on: Windows turns the ICMP port-unreachable into
        // WSAECONNRESET on the next receive of a connected UDP socket.
        let closed = UdpSocket::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(closed).await.unwrap();
        let error = one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_millis(300))
            .await
            .err()
            .unwrap();
        assert!(error.contains("deadline"), "{error}");
    }

    /// The mode, leap and server timestamps are read from the header bytes themselves since
    /// the move to statime-ntp, so all of them are tested here on authenticated, otherwise
    /// genuine replies. The server's receive (T2) and transmit (T3) times differ, so a swap
    /// or a duplicate of the two byte ranges shows up in the sample.
    #[tokio::test]
    async fn header_fields_read_from_the_bytes_are_checked_and_used() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        // (leap, mode, T2 and T3 in ms after the request arrived, what one_sample must report;
        // empty when the reply must be accepted)
        for (leap, mode, t2_ms, t3_ms, expected) in [
            (0, 3, 100_000, 100_010, "version or mode"), // client mode, echoed back
            (0, 5, 100_000, 100_010, "version or mode"), // broadcast
            (3, 4, 100_000, 100_010, "unsynchronised"),  // leap bits 3
            (0, 4, 100_010, 100_000, "implausible"),     // sent before it was received
            (0, 4, 100_000, 100_010, ""),                // no leap second pending
            (1, 4, 100_000, 100_010, ""),                // leap second to be inserted
            (2, 4, 100_000, 100_010, ""),                // leap second to be deleted
        ] {
            let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client.connect(server.local_addr().unwrap()).await.unwrap();
            let reply = async {
                let mut buf = [0u8; 2048];
                let (n, peer) = server.recv_from(&mut buf).await.unwrap();
                let (mut packet, _) = NtpPacket::deserialize(&buf[..n], &c2s).unwrap();
                let now = SystemTime::now();
                let at = |ms| to_ntp(now + Duration::from_millis(ms)).unwrap().0;
                let fields = header_template(leap, mode, at(t2_ms));
                packet.set_mode(fields.mode());
                packet.set_stratum(1);
                packet.set_leap(fields.leap());
                packet.set_origin_timestamp(packet.transmit_timestamp());
                packet.set_receive_timestamp(fields.receive_timestamp());
                packet.set_transmit_timestamp(header_template(0, 4, at(t3_ms)).receive_timestamp());
                let mut out = [0u8; 2048];
                let mut cur = Cursor::new(&mut out[..]);
                packet.serialize(&mut cur, &s2c, None).unwrap();
                let len = cur.position() as usize;
                // The round trip must outlast the 10 ms the server says it held the request,
                // or the delay comes out negative.
                tokio::time::sleep(Duration::from_millis(40)).await;
                server.send_to(&out[..len], peer).await.unwrap();
            };
            let (sample, ()) = tokio::join!(
                one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_millis(500)),
                reply
            );
            let case = format!("leap {leap} mode {mode} T2 +{t2_ms} ms T3 +{t3_ms} ms");
            if expected.is_empty() {
                let s = sample.unwrap_or_else(|e| panic!("{case}: rejected: {e}"));
                // The server held the request for exactly T3 - T2 = 10 ms.
                assert!((s.t3_rel - s.t2_rel - 0.010).abs() < 1e-6, "{case}");
                // The server's clock is 100 s ahead; the round trip of a few tens of ms
                // moves the offset by half of that at most.
                assert!(
                    (99.9..100.1).contains(&s.offset),
                    "{case}: offset {}",
                    s.offset
                );
            } else {
                let error = sample.err().unwrap_or_else(|| panic!("{case}: accepted"));
                assert!(error.contains(expected), "{case}: {error}");
            }
        }
    }

    #[test]
    fn server_timestamps_are_read_and_combined_across_the_2036_rollover() {
        // T1 a quarter second before NTP era 0 ends; T3 and T4 fall in era 1.
        let t1: u64 = 0xFFFF_FFFF_C000_0000; // era end - 0.25 s
        let t2: u64 = 0xFFFF_FFFF_E000_0000; // T1 + 0.125 s
        let t3: u64 = 0x0000_0000_1000_0000; // T2 + 0.1875 s
        let t4: u64 = 0x0000_0000_4000_0000; // T1 + 0.5 s
        let mut header = [0u8; 48];
        header[24..32].copy_from_slice(&0x1111_1111_1111_1111u64.to_be_bytes()); // origin
        header[32..40].copy_from_slice(&t2.to_be_bytes());
        header[40..48].copy_from_slice(&t3.to_be_bytes());
        assert_eq!(server_times(&header), (t2, t3));
        let [t2_rel, t3_rel, t4_rel, offset, delay] = exchange_times(t1, t2, t3, t4);
        // All exact in binary: a wrong field or era changes them by far more than rounding.
        assert_eq!([t2_rel, t3_rel, t4_rel], [0.125, 0.3125, 0.5]);
        assert_eq!(offset, -0.03125);
        assert_eq!(delay, 0.3125);
    }

    #[test]
    fn a_key_exchange_that_blocks_its_thread_holds_up_no_other_server() {
        use std::sync::{Mutex, mpsc};
        let rt = own_runtime();
        let events = Mutex::new(vec![]);
        let (done, until_done) = mpsc::channel::<()>();
        let until_done = Mutex::new(until_done);
        // Server 0's key exchange blocks its thread, as Windows' certificate check can, until
        // server 1's is over: that can only happen while server 1's runs elsewhere, with its
        // timeout running as it should. (One after the other, server 0 would wait out its 5 s
        // and fail.) Neither is timed until both are done.
        let connects = [0u64, 1].map(|i| {
            let (events, done, until_done) = (&events, &done, &until_done);
            move || {
                on_own_runtime(async move {
                    let ok = if i == 0 {
                        let waited = until_done.lock().unwrap();
                        waited.recv_timeout(Duration::from_secs(5)).is_ok()
                    } else {
                        let quick = tokio::time::sleep(Duration::from_millis(20));
                        let in_time = timeout(Duration::from_secs(2), quick).await.is_ok();
                        done.send(()).unwrap();
                        in_time
                    };
                    events.lock().unwrap().push(format!("connected {i}"));
                    (i, ok)
                })
            }
        });
        let out = in_two_phases(
            &rt,
            connects,
            |(i, ok)| {
                let events = &events;
                async move {
                    events.lock().unwrap().push(format!("timing {i}"));
                    (i, ok)
                }
            },
            &mut |_, _| {},
        );
        assert_eq!(out, [(0, true), (1, true)]);
        let events = events.lock().unwrap();
        assert_eq!(&events[2..], ["timing 0", "timing 1"]);
    }

    #[test]
    fn ntp_conversion_handles_era_wrap_and_rejects_pre_epoch_time() {
        assert!(to_ntp(UNIX_EPOCH - Duration::from_secs(1)).is_err());
        let wrap = UNIX_EPOCH + Duration::from_secs((1u64 << 32) - NTP_UNIX_OFFSET);
        let (before, _) = to_ntp(wrap - Duration::from_secs(1)).unwrap();
        let (after, _) = to_ntp(wrap + Duration::from_secs(1)).unwrap();
        // The fixed-point conversion is accurate to one NTP fractional unit.
        assert!((ntp_diff(after, before) - 2.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn invalid_traffic_cannot_extend_the_response_deadline() {
        let keys = statime_ntp::test_cookie();
        let c2s: Option<&dyn Cipher> = Some(keys.c2s.as_ref());
        let s2c: Option<&dyn Cipher> = Some(keys.s2c.as_ref());
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(server.local_addr().unwrap()).await.unwrap();
        let peer = client.local_addr().unwrap();
        let flood = async {
            loop {
                server.send_to(b"bad packet", peer).await.unwrap();
                tokio::task::yield_now().await;
            }
        };
        let sample = one_sample(&client, &[0; 32], &c2s, &s2c, Duration::from_millis(20));
        let result = timeout(Duration::from_secs(1), async {
            tokio::select! {
                result = sample => result,
                () = flood => unreachable!(),
            }
        })
        .await
        .expect("invalid traffic kept the request alive");
        assert!(result.err().unwrap().contains("deadline"));
    }
}
