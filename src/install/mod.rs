//! `nts-time install` and `nts-time uninstall`: the program installs itself, so a release is
//! one .exe. It began as a port of the PowerShell install.ps1 / uninstall.ps1 of 0.1.0, with
//! the same checks, the same backup file and the same scheduled task, plus an entry in
//! Settings > Apps.
//!
//! Copy source: the copy is read from the running image's own file, not from whatever has the
//! name it was started under: a program running as the same user could otherwise move the
//! approved download aside and put another file in its place for the SYSTEM task to run. See
//! `os::open_running_image`.
//!
//! DLL search: the linker sets DEPENDENTLOADFLAG=LOAD_LIBRARY_SEARCH_SYSTEM32 (build.rs) and
//! main() calls SetDefaultDllDirectories, so an elevated copy started from Downloads does not
//! load system DLLs planted beside it.

pub mod acl;
pub mod gui;
pub mod os;
pub mod task;
pub mod w32time;

mod log;
mod remove;
mod setup;
mod text;

use std::path::PathBuf;

use gui::Mark;
use remove::uninstall;
use setup::install;
use text::{age, ago, corrected, describe_run, last_run, servers_summary};

/// Passed to the elevated copy by the copy that asked for approval: show the window, not
/// console text. Not for people to type.
pub const WINDOW_FLAG: &str = "--window";

const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nts-time";
/// Windows 10 calls the list "Apps & features" and Windows 11 "Installed apps"; both are
/// under Settings > Apps.
/// Beside the Settings > Apps entry, where a standard account can read it (the task it
/// describes cannot be): minutes between scheduled runs. Before 0.3.1 it was not saved.
const INTERVAL_VALUE: &str = "IntervalMinutes";
const UNINSTALL_HINT: &str =
    "To uninstall: find nts-time in Settings > Apps, then choose Uninstall.";
const REPOSITORY: &str = "https://github.com/johnzfitch/nts-time";

/// Every location the installer reads or writes.
pub struct Paths {
    pub bin_dir: PathBuf,
    pub data_dir: PathBuf,
    pub exe: PathBuf,
    pub log: PathBuf,
    pub backup: PathBuf,
    pub install_log: PathBuf,
}

impl Paths {
    pub fn new() -> Result<Paths, String> {
        let bin_dir = os::program_files()?.join("nts-time");
        let data_dir = os::program_data()?.join("nts-time");
        Ok(Paths {
            exe: bin_dir.join("nts-time.exe"),
            log: data_dir.join("runs.jsonl"),
            backup: data_dir.join("w32time-backup.json"),
            install_log: data_dir.join("install.log"),
            bin_dir,
            data_dir,
        })
    }
}

#[derive(Clone)]
pub struct InstallOptions {
    pub servers: Option<String>,
    pub interval_minutes: u32,
    /// Keep the servers and interval the installed task runs with (the status window's
    /// Update; see `setup::kept_settings`).
    pub keep_settings: bool,
    /// Take over from Windows domain time (see `w32time::may_take_over`).
    pub replace_domain_time: bool,
}

/// Arguments after `install`.
pub fn parse_install_args(args: &[String]) -> Result<InstallOptions, String> {
    let mut opts = InstallOptions {
        servers: None,
        interval_minutes: 15,
        keep_settings: false,
        replace_domain_time: false,
    };
    let mut chosen = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("missing value for {a}"));
        match a.as_str() {
            "--servers" => {
                opts.servers = Some(val()?.clone());
                chosen = true;
            }
            "--keep-settings" => opts.keep_settings = true,
            "--replace-domain-time" => opts.replace_domain_time = true,
            "--interval" => {
                opts.interval_minutes = val()?
                    .parse()
                    .ok()
                    .filter(|m| (1..=1440).contains(m))
                    .ok_or("--interval must be a whole number of minutes from 1 to 1440")?;
                chosen = true;
            }
            _ => return Err(format!("unknown install option: {a}")),
        }
    }
    if opts.keep_settings && chosen {
        return Err("--keep-settings keeps the installed --servers and --interval: give it alone, or give those".into());
    }
    if let Some(s) = &opts.servers {
        check_servers(s)?;
    }
    Ok(opts)
}

/// A `--servers` value fit for the task's arguments and for nts-time itself.
pub(super) fn check_servers(s: &str) -> Result<(), String> {
    if !task_safe_servers(s) {
        return Err("--servers may only contain letters, digits and . : = , _ - and spaces".into());
    }
    crate::parse_args(["--servers".to_string(), s.to_string()]).map(|_| ())
}

/// The `--servers` value ends up inside the SYSTEM task's argument string: only the characters
/// nts-time itself accepts (the same pattern 0.1.0's install.ps1 used), so it cannot close the quotes or
/// add an argument.
fn task_safe_servers(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".:=,_ -".contains(&b))
}

/// `nts-time install ...` and `nts-time uninstall`: elevates when needed and returns the
/// process exit code. From a terminal the steps are printed there (or, once approval was
/// needed, shown in a window while the terminal waits for the result); from Settings > Apps or
/// Explorer there is no terminal, and the steps are shown in a window.
pub fn command(args: &[String]) -> i32 {
    let flagged = args.iter().any(|a| a == WINDOW_FLAG);
    let args: Vec<String> = args.iter().filter(|a| *a != WINDOW_FLAG).cloned().collect();
    let (verb, rest) = (args[0].as_str(), &args[1..]);
    let parsed = match verb {
        "install" => parse_install_args(rest).map(Some),
        _ if rest.is_empty() => Ok(None),
        _ => Err(format!(
            "uninstall takes no options (got {})",
            rest.join(" ")
        )),
    };
    let opts = match parsed {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return 64;
        }
    };
    // Called first and always: on Windows before 11 24H2 it also hides the console Windows
    // gave this process, which the flag alone would leave beside the window.
    let window = os::wants_window() || flagged;
    if !os::is_elevated() {
        // The elevated copy has no console of its own: it shows the steps in a window.
        let mut elevated = args.clone();
        elevated.push(WINDOW_FLAG.to_string());
        if window {
            // Settings > Apps: nothing to report to; the elevated window takes over.
            return match os::relaunch_elevated(&elevated, false) {
                Ok(_) => 0,
                Err(e) => {
                    let what = if verb == "install" {
                        "Setup"
                    } else {
                        "Uninstall"
                    };
                    gui::message(&format!("{what} did not run: {e}."), true);
                    1
                }
            };
        }
        println!("Windows will ask for administrator approval; {verb} continues in a new window.");
        println!("This terminal waits until that window closes.");
        return match os::relaunch_elevated(&elevated, true) {
            Ok(None) | Ok(Some(0)) => {
                println!("{verb} finished.");
                0
            }
            Ok(Some(code)) => {
                eprintln!(
                    "{verb} failed (exit code {code}); details are in the window it opened and in %ProgramData%\\nts-time\\install.log"
                );
                code
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    if window {
        return in_window(opts);
    }
    let result = match opts {
        Some(o) => install(&o, None).map(|()| true),
        None => uninstall(None),
    };
    if result.is_ok() { 0 } else { 1 }
}

/// Runs setup (`Some`) or uninstall (`None`) with the steps shown in a window.
fn in_window(opts: Option<InstallOptions>) -> i32 {
    let page = match &opts {
        Some(_) => gui::Page::Steps {
            title: format!("Installing nts-time {}", env!("CARGO_PKG_VERSION")),
            subtitle: "The time servers are checked first; nothing is changed unless they agree."
                .into(),
        },
        None => gui::Page::Steps {
            title: "Uninstalling nts-time".into(),
            subtitle: "Windows' own time settings are put back first.".into(),
        },
    };
    let log = Paths::new().ok().map(|p| p.install_log);
    gui::run(
        page,
        log,
        Some(Box::new(move |sink: gui::Sink| {
            let (mark, headline) = match opts {
                Some(o) => match install(&o, Some(sink)) {
                    Ok(()) => (Mark::Done, "nts-time is installed"),
                    Err(_) => (Mark::Failed, "Setup stopped"),
                },
                None => match uninstall(Some(sink)) {
                    Ok(true) => (Mark::Done, "nts-time is uninstalled"),
                    Ok(false) => (Mark::Done, "nts-time is not installed"),
                    Err(_) => (Mark::Failed, "Uninstall stopped"),
                },
            };
            (mark, headline.to_string())
        })),
    )
}

/// Double-clicked in Explorer: when not installed (or only partly), setup starts at once, and
/// the Windows administrator prompt is the one question; when installed, a window shows how
/// the installed copy is doing. The check against the time servers happens once, in the
/// setup window, before anything is changed.
pub fn interactive() -> i32 {
    let version = env!("CARGO_PKG_VERSION");
    let paths = Paths::new().ok();
    let exe_present = paths.as_ref().is_some_and(|p| p.exe.exists());
    let entry = w32time::Key::open(UNINSTALL_KEY, false).ok();
    // A standard account cannot read the SYSTEM task (Access is denied); an elevated one
    // also sees a missing or disabled task.
    let task_state = task::state();
    // Keeping the clock takes the program, its task and Windows time sync turned off.
    // W32Time's Type is the signal a standard account can read: NoSync exactly while
    // nts-time is the time source. A setup that stopped part-way turns it back on, and
    // running setup again repairs it.
    let task_off = matches!(task_state, Ok(None) | Ok(Some(task::DISABLED)));
    let syncing = exe_present && w32time::sync_is_off().unwrap_or(true) && !task_off;
    if !syncing {
        if os::is_elevated() {
            // A repair keeps what a task left from before was set up with.
            return in_window(Some(InstallOptions {
                servers: None,
                interval_minutes: 15,
                keep_settings: true,
                replace_domain_time: false,
            }));
        }
        let args = [
            "install".into(),
            WINDOW_FLAG.into(),
            "--keep-settings".into(),
        ];
        return match os::relaunch_elevated(&args, false) {
            Ok(_) => 0,
            Err(e) => {
                gui::message(&format!("Setup did not run: {e}."), true);
                1
            }
        };
    }

    // The installed version, not this file's: the user may have double-clicked a newer
    // download.
    let installed_version = entry
        .as_ref()
        .and_then(|k| k.get_string("DisplayVersion").ok().flatten());
    // Installs before IntervalMinutes was recorded: from the task itself, if this window may
    // read it. Otherwise unknown, and never taken as 15: a task that runs hourly would look
    // overdue.
    // A recorded value out of range counts as none, so the task is asked then too.
    let interval = entry
        .as_ref()
        .and_then(|k| k.get_dword(INTERVAL_VALUE).ok().flatten())
        .filter(|m| (1..=1440).contains(m))
        .or_else(|| task::installed_settings().ok().flatten().map(|(_, m)| m));
    let last = paths.as_ref().and_then(|p| last_run(&p.log));
    let health = Health::of(last.as_ref(), interval.unwrap_or(1440));
    let every = interval.map_or_else(
        || "on the schedule chosen at install".to_string(),
        |m| format!("every {}", minutes(m)),
    );
    let mut rows = vec![];
    match &last {
        Some(run) => {
            rows.push(gui::Row {
                image: if health == Health::Keeping {
                    gui::IMG_STATUS_SUCCESS
                } else {
                    gui::IMG_STATUS_WARNING
                },
                label: "Last sync".into(),
                value: format!("{}: {}", ago(run), describe_run(run)),
            });
            if let Some(servers) = servers_summary(run) {
                rows.push(gui::Row {
                    image: gui::IMG_NTS_SERVERS,
                    label: "Time servers".into(),
                    value: servers,
                });
            }
        }
        None => rows.push(gui::Row {
            image: gui::IMG_STATUS_INFO,
            label: "Last sync".into(),
            value: match interval {
                Some(m) => format!("none recorded yet; the first runs within {}", minutes(m)),
                None => "none recorded yet".into(),
            },
        }),
    }
    rows.push(gui::Row {
        image: gui::IMG_APP_LOGO,
        label: "Installed version".into(),
        value: installed_version
            .clone()
            .unwrap_or_else(|| "unknown".into()),
    });
    let mut actions = vec![];
    if installed_version.as_deref().is_some_and(|v| v != version) {
        rows.push(gui::Row {
            image: gui::IMG_STATUS_INFO,
            label: "This file".into(),
            value: format!("version {version}: Update installs it"),
        });
        actions.push(gui::Action::Update);
    }
    actions.push(gui::Action::Uninstall);
    gui::run(
        gui::Page::Status {
            title: health.headline().into(),
            subtitle: format!(
                "It checks the time with authenticated time servers (NTS) at startup and {every}.{} It can also be uninstalled from Settings > Apps.",
                match (health, interval) {
                    (Health::Overdue, Some(_)) => {
                        " It has not run for longer than that: this PC may have been off or asleep, or the scheduled task is not running."
                    }
                    // `Health::of` allowed for the longest interval, a day.
                    (Health::Overdue, None) => {
                        " It has not run for over two days: this PC may have been off or asleep, or the scheduled task is not running."
                    }
                    _ => "",
                }
            ),
            rows,
            actions,
        },
        // The run log the rows come from, its archives and the setup log: runs.jsonl alone
        // is tens of megabytes of JSON by the end of a month, too much for Notepad.
        paths.map(|p| p.data_dir),
        None,
    )
}

/// "1 minute", "15 minutes".
fn minutes(m: u32) -> String {
    if m == 1 {
        "1 minute".into()
    } else {
        format!("{m} minutes")
    }
}

/// What the status window's headline says, from the last run in the log. Only what that run
/// shows: a run too long ago, or one that did not correct the clock, does not make it say
/// the clock is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    /// No run recorded yet.
    Waiting,
    /// The last run is older than two intervals (and five minutes for a slow run), or when it
    /// ran is unknown.
    Overdue,
    /// The last run left the clock as it was: no agreement, too far off, or a failure.
    NotCorrected,
    Keeping,
}

impl Health {
    fn of(last: Option<&serde_json::Value>, interval_minutes: u32) -> Health {
        let Some(run) = last else {
            return Health::Waiting;
        };
        let due = f64::from(2 * interval_minutes * 60 + 300);
        if age(run).is_none_or(|a| a > due) {
            Health::Overdue
        } else if !corrected(run) {
            Health::NotCorrected
        } else {
            Health::Keeping
        }
    }

    fn headline(self) -> &'static str {
        match self {
            Health::Waiting => "nts-time is installed; its first check has not run yet",
            Health::Overdue => "nts-time has not checked the clock recently",
            Health::NotCorrected => "nts-time's last check did not correct the clock",
            Health::Keeping => "nts-time is keeping this PC's clock in step with the time servers",
        }
    }
}

/// Test builds only (`cargo build --features fault-injection`): fails the step named in
/// NTS_TIME_FAIL_AT, so CI can check what a failure at that point leaves behind. A release
/// build has no such hook.
pub fn fail_point(name: &str) -> Result<(), String> {
    #[cfg(feature = "fault-injection")]
    if std::env::var("NTS_TIME_FAIL_AT").is_ok_and(|v| v == name) {
        return Err(format!("injected failure at {name}"));
    }
    let _ = name;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_headline_says_only_what_the_last_run_shows() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let run = |ago: f64, corrected: bool| {
            serde_json::json!({
                "started_unix": now - ago,
                "action_detail": if corrected { serde_json::json!({"kind": "slew"}) } else { serde_json::Value::Null },
            })
        };
        assert_eq!(Health::of(None, 15), Health::Waiting);
        assert_eq!(Health::of(Some(&run(600.0, true)), 15), Health::Keeping);
        assert_eq!(
            Health::of(Some(&run(600.0, false)), 15),
            Health::NotCorrected
        );
        // Two intervals and five minutes: a run missed, then one slow to finish.
        assert_eq!(Health::of(Some(&run(2_000.0, true)), 15), Health::Keeping);
        assert_eq!(Health::of(Some(&run(2_200.0, true)), 15), Health::Overdue);
        assert_eq!(Health::of(Some(&run(2_200.0, true)), 60), Health::Keeping);
        // Overdue says more than "did not correct": the next run may already have fixed it.
        assert_eq!(Health::of(Some(&run(86_400.0, false)), 15), Health::Overdue);
        // When it ran is unknown: not "keeping".
        assert_eq!(Health::of(Some(&run(-3_600.0, true)), 15), Health::Overdue);
        assert_eq!(
            Health::of(
                Some(&serde_json::json!({"action_detail": {"kind": "slew"}})),
                15
            ),
            Health::Overdue
        );
        // Right after a run that stepped the clock forward an hour: kept, not overdue.
        let stepped = serde_json::json!({
            "started_unix": now - 3_610.0,
            "finished_unix": now - 5.0,
            "action_detail": {"kind": "step"},
        });
        assert_eq!(Health::of(Some(&stepped), 15), Health::Keeping);
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn install_options_are_validated_before_anything_runs() {
        let o = parse_install_args(&args(&[
            "--servers",
            "a.example=one,b.example=two,c.example=three",
            "--interval",
            "30",
        ]))
        .unwrap();
        assert_eq!(o.interval_minutes, 30);
        assert_eq!(parse_install_args(&[]).unwrap().interval_minutes, 15);
        let keep = parse_install_args(&args(&["--keep-settings"])).unwrap();
        assert!(keep.keep_settings && keep.servers.is_none());
        assert!(parse_install_args(&args(&["--keep-settings", "--interval", "30"])).is_err());
        assert!(
            parse_install_args(&args(&[
                "--servers",
                "a.example=one,b.example=two,c.example=three",
                "--keep-settings"
            ]))
            .is_err()
        );
        for bad in [
            vec!["--interval", "0"],
            vec!["--interval", "1441"],
            vec!["--interval", "x"],
            vec!["--servers"],
            vec!["--apply"],
            // Would close the quotes in the task's argument string.
            vec!["--servers", "a=x\" --log c:\\x"],
            vec!["--servers", "a=x;b"],
            // Valid characters, but not a valid server list.
            vec!["--servers", "a=x,a=y"],
        ] {
            assert!(parse_install_args(&args(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn servers_pattern_matches_install_ps1() {
        // The same lists 0.1.0's PowerShell tests used for install.ps1 -Servers.
        for ok in [
            "",
            "time.cloudflare.com=cloudflare,nts.netnod.se=netnod",
            "A.Example.=ONE, b=Two,::1=THREE",
            "a_b-c.d:1=x",
        ] {
            assert!(
                task_safe_servers(ok),
                "valid --servers value rejected: {ok}"
            );
        }
        for bad in [
            "a=x\" --min-agree 1 --servers \"a=x",
            "a=x' b",
            "a=x;calc",
            "a=x`n",
            "a=x\nb=y",
            "a=$(calc)",
            "a=x|y",
            "a=x&y",
            "a=x\\\"",
        ] {
            assert!(
                !task_safe_servers(bad),
                "unsafe --servers value accepted: {bad}"
            );
        }
    }

    #[test]
    fn task_arguments_quote_the_log_path() {
        let a = format!(
            "--apply --log {}",
            os::quote_arg(r"C:\ProgramData\nts-time\runs.jsonl")
        );
        assert_eq!(a, r"--apply --log C:\ProgramData\nts-time\runs.jsonl");
        let a = format!(
            "--apply --log {}",
            os::quote_arg(r"C:\Program Data\nts-time\runs.jsonl")
        );
        assert_eq!(a, r#"--apply --log "C:\Program Data\nts-time\runs.jsonl""#);
    }
}
