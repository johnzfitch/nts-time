//! nts-time: one-shot Windows clock synchronisation over NTS (RFC 8915).
//!
//! Each run does an NTS key exchange (TLS 1.3, certificate checked against the
//! Windows certificate store) with every configured server, sends a few
//! NTS-authenticated NTPv4 requests to each, keeps the lowest-delay sample per
//! server, intersects the servers' error intervals, and only touches the clock
//! when enough independent operators agree. Without `--apply` it only reports.
//!
//! Protocol code (NTS-KE, cookies, AEAD_AES_SIV_CMAC, packet parsing and
//! response validation) comes from `ntp-proto`, the library behind ntpd-rs.

mod clock;
mod install;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ntp_proto::{KeyExchangeClient, NtsClientConfig};
use serde::Serialize;

mod cli;
mod nts;
mod output;
mod runlog;
mod select;

pub(crate) use cli::{Config, parse_args, usage};
pub(crate) use nts::{ServerResult, query_server};
pub(crate) use output::{open_output, printable, save_slew_test};
pub(crate) use select::{Selection, select};

#[derive(Serialize)]
struct Run {
    version: &'static str,
    started_unix: f64,
    apply: bool,
    servers: Vec<ServerResult>,
    selection: Selection,
    action: String,
    action_detail: Option<clock::ActionReport>,
    /// What went wrong closing off or zipping earlier months of the log (see `runlog`).
    #[serde(skip_serializing_if = "Option::is_none")]
    log_rotation: Option<String>,
}

fn main() {
    // Later LoadLibrary calls (by this program or its libraries) look in System32 only, never
    // in the directory the program was started from. Static imports: see build.rs.
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories(
            windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(
        args.first().map(String::as_str),
        Some("install" | "uninstall")
    ) {
        std::process::exit(install::command(&args));
    }
    // Double-clicked in Explorer: install, with the administrator prompt as the one
    // question, or show the installed copy's state in a window. Every other way of starting
    // it without arguments (a terminal, a script) prints the report as before.
    if args.is_empty() && install::os::wants_window() {
        std::process::exit(install::interactive());
    }
    #[cfg(feature = "fault-injection")]
    if args.len() == 2 && args[0] == "--window-preview" {
        std::process::exit(install::gui::preview(&args[1]));
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V") {
        println!("nts-time {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.as_slice() == ["--slew-test"] {
        match clock::slew_test(10.0, 500.0) {
            Ok(t) => {
                println!(
                    "time increment {} (100 ns units), initial adjustment {}, initially disabled {}",
                    t.time_increment_100ns, t.initial_adjustment_100ns, t.initially_disabled
                );
                for p in &t.phases {
                    println!(
                        "{:+7.1} ppm (adj {}): drift over phase {:+.6} s, inside phase {:+.6} s, expected {:+.6} s",
                        p.ppm,
                        p.adjustment_100ns,
                        p.drift_total,
                        p.drift_inner,
                        p.ppm * 1e-6 * 10.0
                    );
                }
                let json = serde_json::to_string(&t).expect("serialize slew test");
                let started = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                match save_slew_test(&json, started) {
                    Ok(path) => println!("raw samples: {}", path.display()),
                    Err(e) => {
                        // Never lose the measurement: fall back to the console.
                        eprintln!("warning: raw samples not saved ({e}); printing them instead");
                        println!("{json}");
                    }
                }
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    let cfg = parse_args(args).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        usage()
    });
    std::process::exit(run_and_report(&cfg));
}

/// One run: query every server, select, correct the clock if `--apply`, print the report,
/// append the JSON line to `--log`. Returns the process exit code.
fn run_and_report(cfg: &Config) -> i32 {
    match run_once(cfg, &mut |_, _| {}) {
        Ok((run, code)) => {
            for line in report_lines(&run) {
                println!("{line}");
            }
            code
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// The run itself, without printing: `progress(done, total)` is called after each server.
/// Appends the JSON line to `--log` and returns the run with its exit code.
fn run_once(cfg: &Config, progress: &mut dyn FnMut(usize, usize)) -> Result<(Run, i32), String> {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock before 1970; set the approximate date first")?
        .as_secs_f64();

    if cfg.apply {
        // Undo any slew a previous run left behind if it was killed mid-correction.
        clock::prepare()?;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let ke = KeyExchangeClient::new(&NtsClientConfig::default()).expect("NTS-KE client");
    let servers: Vec<ServerResult> = rt.block_on(async {
        let mut out = Vec::new();
        for (h, g) in &cfg.servers {
            out.push(query_server(&ke, h, g, cfg.samples).await);
            progress(out.len(), cfg.servers.len());
        }
        out
    });

    let selection = select(&servers, cfg.min_agree);
    let (action, detail, code) = match selection.offset {
        None => ("refused: no agreement".to_string(), None, 2),
        Some(o) if o.abs() > cfg.max_offset => (
            format!(
                "refused: offset {o:.6} s exceeds --max-offset {}",
                cfg.max_offset
            ),
            None,
            3,
        ),
        Some(o) if !cfg.apply => (format!("dry run: would correct {o:+.6} s"), None, 0),
        Some(o) => match clock::correct(o, cfg.step_threshold, cfg.max_slew_ppm) {
            Ok(rep) => (rep.summary(), Some(rep), 0),
            Err(e) => (format!("failed: {e}"), None, 1),
        },
    };

    // After the clock is set: closing off last month's log is never in the way of that.
    let log_rotation = cfg.log.as_ref().and_then(|path| {
        let now = UNIX_EPOCH + std::time::Duration::from_secs_f64(started);
        let problem = runlog::prepare(Path::new(path), now);
        if let Some(p) = &problem {
            eprintln!("warning: run log: {p}");
        }
        problem
    });

    let run = Run {
        version: env!("CARGO_PKG_VERSION"),
        started_unix: started,
        apply: cfg.apply,
        servers,
        selection,
        action,
        action_detail: detail,
        log_rotation,
    };

    let line = serde_json::to_string(&run).expect("serialize run");
    if let Some(path) = &cfg.log
        && let Err(e) = runlog::append(Path::new(path), &line)
    {
        eprintln!("warning: {e}");
    }
    Ok((run, code))
}

/// The technical report: one line per server, the selection, the action.
fn report_lines(run: &Run) -> Vec<String> {
    let mut lines: Vec<String> = run
        .servers
        .iter()
        .map(|s| match (&s.best, &s.error) {
            (Some(b), _) => format!(
                "{:<28} offset {:+.6} s  delay {:.6} s  stratum {}  ({} of {} samples ok)",
                s.host,
                b.offset,
                b.delay,
                b.stratum,
                s.samples.len(),
                s.samples.len() + s.sample_errors.len()
            ),
            (None, Some(e)) => format!("{:<28} FAILED: {}", s.host, printable(e)),
            (None, None) => format!("{:<28} FAILED", s.host),
        })
        .collect();
    lines.push(format!(
        "agreeing: {} -> {}",
        run.selection.truechimers.join(", "),
        run.selection.reason
    ));
    lines.push(run.action.clone());
    lines
}
