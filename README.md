![nts-time — Authenticated time for Windows](assets/nts-time-graphite-banner.png)

nts-time
========

**Authenticated time for Windows.** Your PC's clock syncs over plain <abbr title="Network Time Protocol">NTP</abbr>, which anyone on the network path can spoof. nts-time switches it to <abbr title="Network Time Security">NTS</abbr> ([RFC&nbsp;8915][rfc8915]), so every time reply is cryptographically tied to a TLS-verified server.

[![CI][ci-badge]][ci] [![Release][release-badge]][releases] [![License][license-badge]](#license)

> [!NOTE]
> Windows' built-in time service (W32Time) has no NTS support, and the well-known NTS clients (chrony, NTPsec, and Statime, formerly ntpd-rs) don't run on Windows. nts-time fills that gap with one small `.exe` and a scheduled task. The `.exe` installs itself: no background service, no driver, no installer framework.

---

Quick start
-----------

1. Download `nts-time-<version>-windows-x64.exe` from the [latest release][releases].
2. Double-click it and approve the Windows administrator prompt. Setup shows each step as it goes:

<p align="center"><img src="assets/setup-window.png" width="560" alt="The nts-time setup window: seven steps, each marked done, under the heading 'nts-time is installed'"></p>

If Group Policy sets this PC's time source, or the PC takes its time from a Windows domain, setup stops before anything else and changes nothing (see [Domain and managed PCs](#domain-and-managed-pcs)). If the servers don't answer or don't agree, setup stops at the first step, before Windows' time settings are touched. If a later step fails after Windows time sync was turned off, or the first scheduled run cannot start nts-time, setup turns Windows time sync back on with your original settings; a failed reinstall leaves the previous installation running. The window can't be closed while setup is changing things. That's it: nts-time now re-syncs at boot and every 15&nbsp;minutes, and appears in **Settings &rarr; Apps**. Double-clicking it again shows when it last synced and how closely the servers agreed, with buttons to update to the file you double-clicked (keeping the servers and interval it was installed with), to uninstall, or to open the folder of logs. Its headline only says the clock is being kept when the last run was recent and corrected it; otherwise it says the check is overdue or did not correct the clock.

The release isn't code-signed yet, so Windows may first show <samp>Windows protected your PC</samp>: choose **More info** &rarr; **Run anyway**, after [verifying the download](#verify).

From a terminal instead, where it also prints the full per-server report:

```powershell
.\nts-time-<version>-windows-x64.exe              # look first: report only
.\nts-time-<version>-windows-x64.exe install      # asks for administrator approval
```

```text
time.cloudflare.com          offset -0.004260 s  delay 0.003396 s  stratum 3  (4 of 4 samples ok)
nts.netnod.se                offset -0.009442 s  delay 0.164931 s  stratum 1  (4 of 4 samples ok)
...
agreeing: time.cloudflare.com, nts.netnod.se, ... -> 9 of 9 responding servers agree
dry run: would correct -0.004354 s
```

<details id="verify">
<summary><b>Verify the download before running it</b></summary>

Every release is built by GitHub Actions from the tagged source, and it carries a signed [build provenance attestation](https://docs.github.com/actions/security-for-github-actions/using-artifact-attestations). With the [GitHub CLI](https://cli.github.com/):

```powershell
gh attestation verify .\nts-time-<version>-windows-x64.exe --repo johnzfitch/nts-time
```

Or compare against the release's `SHA256SUMS.txt`:

```powershell
(Get-FileHash .\nts-time-<version>-windows-x64.exe -Algorithm SHA256).Hash.ToLower()
```

</details>

<details>
<summary><b>Build from source instead</b></summary>

Needs Rust 1.95 or later (MSVC target), from [rustup.rs](https://rustup.rs).

```powershell
git clone https://github.com/johnzfitch/nts-time
cd nts-time
cargo build --release --locked
.\target\release\nts-time.exe            # look first
.\target\release\nts-time.exe install
```

Building needs `rc.exe` from the Windows SDK (installed with the Visual Studio C++ build tools) to embed the icon and version information.

</details>

---

What the installer changes
--------------------------

Everything it touches is listed here, and uninstalling reverses all of it.

| | Before | After |
|:--|:--|:--|
| Time source | W32Time, plain NTP to `time.windows.com` | `nts-time.exe` over NTS, 9 independent operators |
| W32Time `Parameters\Type` | `NTP` | `NoSync` |
| W32Time Secure Time Seeding[^sts] (`Config\UtilizeSslTimeData`) | `1` | `0` |
| Tasks `\Microsoft\Windows\Time Synchronization\*` | Ready | Disabled |
| New scheduled task | &mdash; | `\nts-time\Sync`, runs as SYSTEM at boot (+1&nbsp;min) and every 15&nbsp;min |
| Program | &mdash; | `%ProgramFiles%\nts-time\nts-time.exe` |
| Data | &mdash; | `%ProgramData%\nts-time\` (run log, monthly archives, backup, `clock.lock`; writable by SYSTEM and Administrators only) |
| Settings &rarr; Apps | &mdash; | *nts-time* entry (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nts-time`, with `IntervalMinutes` for the status window) |

Your original W32Time settings are saved once, to `%ProgramData%\nts-time\w32time-backup.json`, before anything changes. A reinstall never overwrites that backup.

Before writing anything, the installer checks the program and data directories and every file and folder already inside them, not only the files it writes. It refuses reparse points (including junctions and symbolic links), untrusted owners, and files or directories writable by untrusted principals. Existing SYSTEM, Administrators, and Windows TrustedInstaller permissions are trusted. Installed directories receive a protected ACL granting SYSTEM and Administrators full access and Users read/execute access. Uninstalling makes the same checks before it reads the backup, and only writes back the kinds of value Windows stores in those settings.

The elevated installer only loads system DLLs from `System32`, never from the folder it was started from (such as Downloads), and copies itself into Program Files from its own image, so the program installed is the one you approved.

> [!WARNING]
> Turning <mark>Settings &rarr; Time &amp; language &rarr; Set time automatically</mark> back **on** switches W32Time back to plain NTP. It will then fight nts-time over the clock. Leave it off, or uninstall nts-time first.

### Domain and managed PCs

Setup first checks what sets the clock now, and leaves it alone when someone else is in charge of it:

- **Group Policy sets the time source** (`HKLM\SOFTWARE\Policies\Microsoft\W32Time\Parameters\Type`, from *Configure Windows NTP Client*): setup refuses. W32Time takes that policy over its own settings, so it would go on setting the clock alongside nts-time. Whoever manages the PC can change the policy.
- **The PC takes its time from its Windows domain** (W32Time type `NT5DS` or `AllSync`, unless a policy *Type* of `NoSync` overrides it): setup refuses unless you run `nts-time install --replace-domain-time` from an administrator prompt. Think before you do: domain sign-in (Kerberos) fails when this PC's clock is too far from the domain controllers' (more than 5&nbsp;minutes by default; the domain's Kerberos policy sets the limit), and nts-time sets the clock from its NTS servers, not from the domain. That is only safe when the domain controllers themselves keep accurate time, and the domain's time is usually someone else's decision. An update or repair of an installation that already keeps the clock doesn't ask again.

In a virtual machine the host can also set the guest's clock (Hyper-V's time synchronization integration service, VMware Tools' time sync). nts-time doesn't detect this; turn the host's time sync off for the guest if you want nts-time to be the only source.

---

How it works
------------

```mermaid
sequenceDiagram
    autonumber
    participant T as nts-time.exe (SYSTEM task)
    participant KE as Server :4460 (NTS-KE)
    participant N as NTP server (host and port named by NTS-KE, else same host :123)
    T->>KE: TLS 1.3, ALPN "ntske/1", certificate checked by Windows
    KE-->>T: AEAD algorithm + 8 one-time cookies (+ optional NTP host/port)
    Note over T,KE: both sides derive the two AEAD keys from the TLS session, so no key crosses the wire
    loop 4 samples, 250 ms apart, one fresh cookie each
        T->>N: NTPv4 + unique ID + cookie, AES-SIV authenticated
        N-->>T: timestamps + a new cookie (unused: the run ends), authenticated with the server-to-client key
    end
    Note over T: keep lowest-delay sample per server, intersect all servers, step or slew
```

Each run is one shot: it queries every server, decides, corrects, and exits. The protocol work (NTS-KE, cookies, `AEAD_AES_SIV_CMAC`, packet parsing and response validation) comes from [`statime-ntp`][statime-ntp], the protocol library of [Statime][statime] (formerly ntpd-rs). It's pinned to an exact version because its API is internal. The application code in [`src/`](src) handles server selection, clock control and logging.

### The rules it won't bend

<dl>
  <dt>&#x1F512;&ensp;Authenticated or nothing</dt>
  <dd>A reply is dropped if its NTS authenticator doesn't decrypt, if our unique identifier and origin timestamp aren't echoed inside the authenticated part, if it's a kiss-o&rsquo;-death, if the server says it's unsynchronised, or if its root distance is over 1&nbsp;s. Malformed and oversized packets, ICMP errors, and unauthenticated NTS NAKs (which anyone who can see the request can forge) do not prevent a later valid reply from being accepted within the same fixed deadline. Cookies are never reused.</dd>
  <dt>&#x2696;&#xFE0F;&ensp;Independent agreement</dt>
  <dd>Each server's lowest-delay sample becomes an interval <var>offset</var>&nbsp;&plusmn;&nbsp;(<var>delay</var>/2&nbsp;+&nbsp;<var>root&nbsp;delay</var>/2&nbsp;+&nbsp;<var>root&nbsp;dispersion</var>&nbsp;+&nbsp;2&nbsp;ms). With the default <code>--min-agree 3</code>, the clock moves only if intervals from at least <b>3 distinct operators</b>, and a <b>majority</b> of the servers that responded, overlap. Selection considers the operator requirement while finding an overlap, then clamps the median correction to the intersection of every selected interval. Lowering <code>--min-agree</code> explicitly weakens the operator requirement.</dd>
  <dt>&#x1F4CF;&ensp;Bounded corrections</dt>
  <dd>By default, offsets over 1&nbsp;day are refused and offsets of 128&nbsp;ms or more are <dfn>stepped</dfn>. Smaller ones are <dfn>slewed</dfn> at 500&nbsp;ppm. Numeric settings must be finite, and the slew rate cannot exceed 500&nbsp;ppm. A slew that would take longer than five minutes, or whose rate cannot be represented, falls back to a step. Every slew is measured against the hardware performance counter. If it misses by more than half, the remainder is stepped and the run is flagged.</dd>
  <dt>&#x1F9F9;&ensp;No leftovers</dt>
  <dd>Every run starts by resetting the clock rate to nominal, so a run killed mid-slew can't leave the clock running fast or slow.</dd>
</dl>

### Default servers

| Host | Operator | Notes |
|:--|:--|:--|
| `time.cloudflare.com` | Cloudflare | anycast, usually nearest |
| `nts.netnod.se` | Netnod | Swedish national time, stratum&nbsp;1 |
| `ptbtime1.ptb.de` | PTB | German national metrology institute, stratum&nbsp;1 |
| `nts.time.nl` | SIDN Labs | Netherlands, stratum&nbsp;1 |
| `virginia.time.system76.com` | System76 | US East |
| `nts.meta.com` | Meta | anycast, stratum&nbsp;1 |
| `ntp1.wiktel.com` | Wikstrom Telephone Company | US, stratum&nbsp;1 |
| `time1.mbix.ca` | Manitoba Internet Exchange | Canada, stratum&nbsp;1 |
| `time.internetuniverse.org` | internetuniverse.org | this project's own server, stratum&nbsp;4 |

Sonic's `time.sonic.net` servers aren't included: they serve plain NTP only, with no NTS-KE on TCP&nbsp;4460. More NTS servers are listed at [jauderho/nts-servers](https://github.com/jauderho/nts-servers), which doesn't vouch for them, so check any you add.

Far-away servers add path asymmetry, typically a few milliseconds. The interval intersection accounts for that by widening each interval by half the round-trip delay. To use closer servers, pass `host=operator` pairs. Servers with the same operator count once toward the 3-operator rule:

```powershell
.\nts-time.exe install --servers "time.cloudflare.com=cloudflare,ohio.time.system76.com=system76,nts.netnod.se=netnod,ptbtime2.ptb.de=ptb"
```

Hostnames and operator names are case-insensitive. Empty entries, duplicate hostnames (including case/trailing-dot variants), and impossible operator quorums are rejected before network access or clock changes. Operator names must use letters, digits, `.`, `_`, `-`, or `:`. Assign operator groups accurately: the client cannot determine whether different DNS names belong to the same operator.

---

Reference
---------

<details>
<summary><b><code>nts-time.exe</code> flags</b></summary>

| Flag | Default | Meaning |
|:--|:--|:--|
| *(none)* | | Dry run: query, decide, print, change nothing |
| `--apply` | off | Actually correct the clock (needs SYSTEM or an elevated prompt) |
| `--servers host=op,...` | built-in list | Servers and their operator groups |
| `--samples N` | `4` | Requests per server, 1&ndash;8 |
| `--min-agree N` | `3` | Distinct operators that must agree |
| `--max-offset SECS` | `86400` | Refuse corrections larger than this |
| `--step-threshold SECS` | `0.128` | Step at or above this, slew below |
| `--max-slew-ppm PPM` | `500` | Finite slew rate, greater than 0 and at most 500; slews over five minutes fall back to a step |
| `--log FILE` | none | Append one JSON line per run (every sample, the selection, the action). Refuses to write through a symbolic link |
| `--slew-test` | | Diagnostic: runs 0, +500, &minus;500, 0&nbsp;ppm for 10&nbsp;s each and prints the drift actually measured. Needs admin, and moves the clock by &lt;&nbsp;5&nbsp;ms. The raw samples go to a new `slew-test-<unix time>.json` next to `nts-time.exe` |
| `--version` | | Print version |

Exit codes: <samp>0</samp> ok &middot; <samp>1</samp> error &middot; <samp>2</samp> servers didn't agree, clock untouched &middot; <samp>3</samp> offset over `--max-offset`, clock untouched &middot; <samp>4</samp> another nts-time run was changing the clock for a minute, this one did nothing &middot; <samp>5</samp> run went well but its line could not be added to `--log` &middot; <samp>64</samp> bad arguments.

Only one run changes the clock at a time: `--apply` and `--slew-test` hold `%ProgramData%\nts-time\clock.lock`, which only SYSTEM and Administrators can open, from before the measurement until the run is logged. That holds for a copy run by hand on a PC where nts-time was never installed too: it creates the data folder as setup would, and won't change the clock without the lock. Writing to a `--log` has its own lock, `<log>.lock` beside it, so runs that don't change the clock (dry runs, skipped runs) can't interleave their lines or lose one to the monthly rotation. In the data folder it is for SYSTEM and Administrators only, like `clock.lock`; beside a log anywhere else it takes that folder's permissions, so whoever can write the log can lock it.

`nts-time install` takes `--servers`, `--interval MINUTES` (1&ndash;1440, default 15) and `--replace-domain-time`, or `--keep-settings` instead of the first two to keep what the installed task runs with (what the status window's Update does); `nts-time uninstall` takes nothing. Both ask for administrator approval when they need it.

Use `--version` and `--slew-test` on their own. Combining a diagnostic option with other flags is rejected, so a command such as `--slew-test --version` cannot accidentally move the clock.

</details>

<details>
<summary><b>Reading the log</b></summary>

Every run is one line in `%ProgramData%\nts-time\runs.jsonl`, about 10&nbsp;KB with every sample from every server. On the first run of each month (UTC) the previous month's file is zipped to `runs-YYYY-MM.zip` beside it, about 5&nbsp;MB, which Explorer opens like a folder; a log that reaches 100&nbsp;MB first is zipped early. Once the archives together pass 1&nbsp;GB the oldest are deleted, which at 15-minute runs takes well over a decade. A `--log` of your own is rotated the same way, so its name can't itself end in `-YYYY-MM.jsonl`: that's how another log's archived months are named. Summary of the latest runs:

```powershell
Get-Content $env:ProgramData\nts-time\runs.jsonl -Tail 10 | ForEach-Object {
  $r = $_ | ConvertFrom-Json
  '{0:yyyy-MM-dd HH:mm:ss}  {1}' -f [DateTimeOffset]::FromUnixTimeSeconds([long]$r.started_unix).LocalDateTime, $r.action
}
```

A healthy steady state looks like small slews whose requested and measured amounts match:

<samp>slewed clock by -0.002381 s over 4.8 s at 500.0 ppm (measured -0.002381 s)</samp>

Cross-check against an independent server at any time (plain NTP, read-only):

```powershell
w32tm /stripchart /computer:time.nist.gov /dataonly /samples:3
```

</details>

<details>
<summary><b>Troubleshooting</b></summary>

<dl>
  <dt><samp>NTS-KE connect timed out</samp> for every server</dt>
  <dd>Outbound <b>TCP&nbsp;4460</b> (key exchange) or <b>UDP&nbsp;123</b> (NTP) is blocked by a firewall or network. Both are needed.</dd>
  <dt><samp>NTS-KE: &hellip; certificate &hellip;</samp></dt>
  <dd>TLS needs a roughly correct date to check certificates. If the clock is off by months, for example after a dead <abbr title="real-time clock">RTC</abbr> battery, set the date by hand once, then run again. This is deliberate: nts-time never trusts unauthenticated time to bootstrap.</dd>
  <dt><samp>not enough agreement</samp> (exit 2)</dt>
  <dd>Fewer than 3 operators answered, or they disagreed. The clock was not touched. Look at the per-server errors in the log.</dd>
  <dt><samp>Refusing installation item &hellip;</samp> or <samp>Refusing reparse point &hellip;</samp></dt>
  <dd>Something already at the path named in the message is owned or writable by an account other than SYSTEM, Administrators or TrustedInstaller, or is a link. Nothing was changed. Any user can create <code>%ProgramData%\nts-time</code> before the first install, so look at what is there, then delete it or fix its permissions and run the installer again.</dd>
  <dt><samp>Windows protected your PC</samp> when starting the download</dt>
  <dd>SmartScreen warns about programs it hasn't seen often, and releases aren't code-signed yet. Check the download against <code>SHA256SUMS.txt</code> or its attestation, then choose <b>More info</b> &rarr; <b>Run anyway</b>.</dd>
  <dt><samp>administrator approval was declined; nothing was changed</samp></dt>
  <dd>The UAC prompt was cancelled. Installing and uninstalling need administrator rights; the report-only run doesn't.</dd>
  <dt><samp>changing the clock needs an administrator prompt</samp> or <samp>SeSystemtimePrivilege not held</samp></dt>
  <dd><code>--apply</code> was run without admin rights. The scheduled task runs as SYSTEM, so this only happens when you run it by hand.</dd>
</dl>

</details>

<details>
<summary><b>A note on <code>SetSystemTimeAdjustmentPrecise</code></b></summary>

The first build of nts-time slewed in the wrong direction. Measured with `--slew-test` on Windows&nbsp;11 build 26200: raising the adjustment above `lpTimeIncrement` makes the clock run **slower**, and lowering it makes the clock run faster.

| Adjustment | Expected if &ldquo;added per tick&rdquo; | Measured over 10&nbsp;s |
|:--|:--|:--|
| `10000000` (nominal) | 0 | <samp>+0.000001 s</samp> |
| `10005000` | +5&nbsp;ms | <samp>&minus;0.005012 s</samp> |
| `9995000` | &minus;5&nbsp;ms | <samp>+0.005016 s</samp> |

That fits [Microsoft's description][precise] of the value as an &ldquo;adjusted clock update *frequency*&rdquo;: in effect, performance-counter ticks per second of system time. The same page also carries legacy &ldquo;added to the time-of-day clock at each clock update interrupt&rdquo; wording, and its sample labels a larger value &ldquo;+PPM&rdquo;. Don't go by those. Every slew is now measured and checked, so a future change in behaviour would be caught and stepped around.

</details>

---

Uninstall
---------

**Settings &rarr; Apps** (*Installed apps* on Windows&nbsp;11, *Apps &amp; features* on Windows&nbsp;10) &rarr; **nts-time** &rarr; **Uninstall**, or from a terminal:

```powershell
& "$env:ProgramFiles\nts-time\nts-time.exe" uninstall
```

This restores W32Time from your backup (or sets the Windows defaults if there's no backup and Windows time sync is still off), then removes the task, the program and the Settings &rarr; Apps entry, and resyncs. If a sync is running it waits for it to finish first. If W32Time can't be restored, nts-time is left in charge so the clock keeps syncing, and you can run the uninstall again. A running program can't delete itself, so when the uninstall is started from the installed copy it is renamed and removed at the next restart; installing again before then is fine. An installation made with the PowerShell scripts of 0.1.0 is uninstalled the same way. Logs in `%ProgramData%\nts-time` are kept, and so is anything else next to the program, such as `--slew-test` results; delete those folders yourself if you don't want them.

Limitations
-----------

- **One-shot, not a full daemon.** There's no long-term frequency estimate, so the clock drifts freely between runs and is pulled back every 15&nbsp;minutes. On the machine it was developed on, that kept the clock within a few milliseconds of NIST. That's ample for TLS, Kerberos, logs and 2FA, but this isn't the tool for sub-millisecond timing.
- **Windows 10/11, x64.** Developed and tested on Windows&nbsp;11 build 26200. Other builds should work, since the APIs exist from Windows&nbsp;10, but haven't been tried. Reports are welcome.
- **Client only.** It doesn't serve time to other machines.
- **Delay attacks are bounded, not prevented.** NTS authenticates what a server said, not how long the packet took. Someone on the network path can hold packets back and shift a measurement by up to half the round-trip delay. Replies that took over 2&nbsp;s are discarded, so the shift is under 1&nbsp;s, and it doesn't accumulate from one run to the next.
- Built on [`statime-ntp`][statime-ntp]'s internal API, pinned to `=0.1.0` (with `statime-base` `=0.2.0`). That release comes from a Statime workspace still versioned `2.0.0-alpha`; upgrading means re-checking that API.

License
-------

Free for anyone to use, modify and redistribute, under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. The bundled crates keep their own permissive licenses; see [THIRD-PARTY.md](THIRD-PARTY.md).

[^sts]: [Secure Time Seeding][sts] lets W32Time set the clock from timestamps in TLS handshakes. Those timestamps aren't authenticated time, and STS has been known to set clocks wildly wrong. Leaving it on would give the network an unauthenticated way to move the clock around NTS.

[ci-badge]: https://github.com/johnzfitch/nts-time/actions/workflows/ci.yml/badge.svg
[ci]: https://github.com/johnzfitch/nts-time/actions/workflows/ci.yml
[releases]: https://github.com/johnzfitch/nts-time/releases/latest
[release-badge]: https://img.shields.io/github/v/release/johnzfitch/nts-time?label=release
[license-badge]: https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue
[rfc8915]: https://www.rfc-editor.org/rfc/rfc8915
[statime]: https://github.com/trifectatechfoundation/statime
[statime-ntp]: https://crates.io/crates/statime-ntp
[sts]: https://learn.microsoft.com/en-us/windows-server/networking/windows-time-service/windows-time-service-tools-and-settings
[precise]: https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/nf-sysinfoapi-setsystemtimeadjustmentprecise
