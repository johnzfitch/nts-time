//! nts-time: one-shot Windows clock synchronisation over NTS (RFC 8915).
//!
//! Each run does an NTS key exchange (TLS 1.3, certificate checked against the
//! Windows certificate store) with every configured server, sends a few
//! NTS-authenticated NTPv4 requests to each, keeps the lowest-delay sample per
//! server, intersects the servers' error intervals, and only touches the clock
//! when enough independent operators agree. Without `--apply` it only reports.
//!
//! Protocol code (NTS-KE, cookies, AEAD_AES_SIV_CMAC, packet parsing and
//! response validation) comes from `statime-ntp`, the protocol library of Statime
//! (formerly ntpd-rs).

mod clock;
mod clocklock;
mod install;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use statime_ntp::{KeyExchangeClient, NtsClientConfig};

mod cli;
mod nts;
mod output;
mod runlog;
mod select;

pub(crate) use cli::{Config, parse_args, usage};
pub(crate) use nts::{ServerResult, connect_server, sample_server};
pub(crate) use output::{open_output, printable, save_slew_test};
pub(crate) use select::{Selection, select};

#[derive(Serialize)]
struct Run {
    version: &'static str,
    started_unix: f64,
    /// When the run was done, by the clock as it left it: after any correction, so how long
    /// ago it ran can be told even when it moved the clock a long way.
    finished_unix: f64,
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
        let _lock = match clocklock::acquire_for_clock_change(clocklock::WAIT) {
            Ok(clocklock::Acquired::Busy) => {
                eprintln!("error: {BUSY}; try again when it has finished");
                std::process::exit(EXIT_BUSY);
            }
            Ok(held) => held,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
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

/// The run itself, without printing: `progress(done, total)` is called as each server finishes.
/// Appends the JSON line to `--log` and returns the run with its exit code.
fn run_once(cfg: &Config, progress: &mut dyn FnMut(usize, usize)) -> Result<(Run, i32), String> {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock before 1970; set the approximate date first")?
        .as_secs_f64();

    // Held until the run is logged: from before `prepare`, which would cancel another run's
    // slew, through the measurement, which another run's slew would spoil. (The log has its
    // own lock, `runlog::lock`, taken after this one: always in that order.)
    // A run stopped here still leaves its line, with the reason: nobody sees a SYSTEM
    // task's console (see `log_run`).
    let _lock = if cfg.apply {
        match clocklock::acquire_for_clock_change(clocklock::WAIT) {
            Ok(clocklock::Acquired::Busy) => {
                eprintln!("warning: {BUSY}; this run was skipped");
                return Ok(not_run(cfg, started, format!("skipped: {BUSY}"), EXIT_BUSY));
            }
            Ok(held) => Some(held),
            Err(e) => {
                eprintln!("error: {e}");
                return Ok(not_run(cfg, started, format!("failed: {e}"), 1));
            }
        }
    } else {
        None
    };

    if cfg.apply {
        // Undo any slew a previous run left behind if it was killed mid-correction.
        if let Err(e) = clock::prepare() {
            eprintln!("error: {e}");
            return Ok(not_run(cfg, started, format!("failed: {e}"), 1));
        }
    }

    let rt = nts::own_runtime();
    let ke = KeyExchangeClient::new(&NtsClientConfig::default()).expect("NTS-KE client");
    // All servers at once: a run takes as long as the slowest server, not the sum of them,
    // so servers that are down cost one timeout between them instead of one each. In two
    // phases, every key exchange (each on a thread of its own) before any timing, because
    // key exchange can block its thread (see `nts::connect_server`).
    let ke = &ke;
    let connections = cfg
        .servers
        .iter()
        .map(|(h, g)| move || nts::on_own_runtime(connect_server(ke, h, g, cfg.samples)));
    let servers: Vec<ServerResult> = nts::in_two_phases(
        &rt,
        connections,
        |(result, session)| sample_server(result, session),
        progress,
    );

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
        Some(o) => match clock::correct(o, cfg.step_threshold, cfg.max_slew_ppm, cfg.max_offset) {
            Ok(rep) => (rep.summary(), Some(rep), 0),
            // What the clock went through before it stopped stays on record, in the detail
            // (and in the report, see `report_lines`).
            Err(f) => (format!("failed: {}", f.reason), f.done, 1),
        },
    };

    // After the clock is set: closing off last month's log is never in the way of that.
    // Held from rotation until this run's line is in (see `runlog::lock`).
    let log_lock = cfg
        .log
        .as_ref()
        .map(|path| runlog::lock(Path::new(path), runlog::LOCK_WAIT));
    let log_rotation = match (&cfg.log, &log_lock) {
        (Some(path), Some(Ok(_))) => {
            let now = UNIX_EPOCH + std::time::Duration::from_secs_f64(started);
            let problem = runlog::prepare(Path::new(path), now);
            if let Some(p) = &problem {
                eprintln!("warning: run log: {p}");
            }
            problem
        }
        // log_run reports it, when the line cannot be written either.
        _ => None,
    };

    let run = Run {
        version: env!("CARGO_PKG_VERSION"),
        started_unix: started,
        finished_unix: unix_now(),
        apply: cfg.apply,
        servers,
        selection,
        action,
        action_detail: detail,
        log_rotation,
    };

    let code = log_run(cfg, &run, code, log_lock);
    Ok((run, code))
}

/// Appends the run's line to `--log`. A run whose line is lost ends with its own exit code,
/// even when it otherwise went well, so Task Scheduler shows the task as failing: nobody
/// sees a SYSTEM task's console. `lock` is the log's lock, taken here if the caller has
/// not already (`None`); the line is written only while it is held.
fn log_run(
    cfg: &Config,
    run: &Run,
    code: i32,
    lock: Option<Result<runlog::LogLock, String>>,
) -> i32 {
    let Some(path) = &cfg.log else {
        return code;
    };
    let path = Path::new(path);
    let line = serde_json::to_string(run).expect("serialize run");
    let written = lock
        .unwrap_or_else(|| runlog::lock(path, runlog::LOCK_WAIT))
        .and_then(|_held| runlog::append(path, &line));
    match written {
        Ok(()) => code,
        Err(e) => {
            eprintln!("warning: {e}");
            if code == 0 { EXIT_NOT_LOGGED } else { code }
        }
    }
}

const BUSY: &str = "another nts-time run is changing the clock";
/// Another run held the clock for all of `clocklock::WAIT`: this one did nothing.
pub(crate) const EXIT_BUSY: i32 = 4;
/// The run went well but its line could not be added to `--log`.
pub(crate) const EXIT_NOT_LOGGED: i32 = 5;

/// Now, in seconds since 1970 (0 for a clock before then).
fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The record of a run that stopped before asking any server (another held the clock, or
/// the clock lock could not be had): `action` says why. No servers, so no selection either:
/// its reason says the run did not get that far, not that servers disagreed.
fn not_run(cfg: &Config, started: f64, action: String, code: i32) -> (Run, i32) {
    let run = Run {
        version: env!("CARGO_PKG_VERSION"),
        started_unix: started,
        finished_unix: unix_now(),
        apply: cfg.apply,
        servers: vec![],
        selection: Selection::not_run(),
        action,
        action_detail: None,
        log_rotation: None,
    };
    let code = log_run(cfg, &run, code, None);
    (run, code)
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
    // A correction that stopped part of the way: what it did to the clock first.
    if let Some(d) = run
        .action_detail
        .as_ref()
        .filter(|d| d.kind == "slew-then-stopped")
    {
        lines.push(d.summary());
    }
    lines
}
