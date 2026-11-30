//! `nts-time install` and `nts-time uninstall`: the program installs itself, so a release is
//! one .exe. This is a port of install.ps1 / uninstall.ps1 (kept as a fallback for now), with
//! the same checks, the same backup file and the same scheduled task, plus an entry in
//! Settings > Apps.
//!
//! Copy source: the copy is read from the file this process was started from, through a
//! handle that keeps it from being changed, renamed or deleted while it is read. A program
//! already running as the same user could still swap that file between the UAC prompt and
//! that open; such a program could as easily have replaced the download before it was started,
//! so this installer does not try to defend against it.
//!
//! DLL search: the linker sets DEPENDENTLOADFLAG=LOAD_LIBRARY_SEARCH_SYSTEM32 (build.rs) and
//! main() calls SetDefaultDllDirectories, so an elevated copy started from Downloads does not
//! load system DLLs planted beside it.

pub mod acl;
pub mod os;
pub mod task;
pub mod w32time;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use acl::{Checker, wide};

const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nts-time";
/// Windows 10 calls the list "Apps & features" and Windows 11 "Installed apps"; both are
/// under Settings > Apps.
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

pub struct InstallOptions {
    pub servers: Option<String>,
    pub interval_minutes: u32,
}

/// Arguments after `install`.
pub fn parse_install_args(args: &[String]) -> Result<InstallOptions, String> {
    let mut opts = InstallOptions {
        servers: None,
        interval_minutes: 15,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("missing value for {a}"));
        match a.as_str() {
            "--servers" => opts.servers = Some(val()?.clone()),
            "--interval" => {
                opts.interval_minutes = val()?
                    .parse()
                    .ok()
                    .filter(|m| (1..=1440).contains(m))
                    .ok_or("--interval must be a whole number of minutes from 1 to 1440")?
            }
            _ => return Err(format!("unknown install option: {a}")),
        }
    }
    if let Some(s) = &opts.servers {
        if !task_safe_servers(s) {
            return Err(
                "--servers may only contain letters, digits and . : = , _ - and spaces".into(),
            );
        }
        crate::parse_args(["--servers".to_string(), s.clone()])?;
    }
    Ok(opts)
}

/// The `--servers` value ends up inside the SYSTEM task's argument string: only the characters
/// nts-time itself accepts (the same pattern as install.ps1), so it cannot close the quotes or
/// add an argument.
fn task_safe_servers(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".:=,_ -".contains(&b))
}

/// Install and uninstall output. The window shows one plain line per step; everything,
/// including the technical detail, is also appended to %ProgramData%\nts-time\install.log
/// once that directory is known to be protected.
#[derive(Default)]
struct Log {
    file: Option<std::fs::File>,
    /// A step's label is on screen and its outcome not yet.
    open: bool,
    /// The open step's label, and the width of what is on screen for it now.
    label: String,
    shown: usize,
}

/// Progress text is redrawn in place only in a console window; redirected output (a CI log,
/// a file) gets each step once, without carriage returns.
fn redraw_allowed() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

impl Log {
    /// To the log file only.
    fn detail(&mut self, text: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{} {text}", utc_timestamp(SystemTime::now()));
        }
    }
    /// A step starts: "  Label... ", with its outcome to follow on the same line.
    fn begin(&mut self, label: &str) {
        self.begin_showing(label, label);
    }
    /// Like `begin`, but shows `running` (the label plus a hint or a counter) until the step
    /// ends; the finished line then has only the label and the outcome.
    fn begin_showing(&mut self, label: &str, running: &str) {
        self.close_line();
        self.open = true;
        self.label = label.to_string();
        self.shown = 0;
        self.detail(label);
        self.progress(running);
    }
    /// Replaces the open step's text, in a console window.
    fn progress(&mut self, running: &str) {
        let redraw = redraw_allowed();
        if self.shown > 0 && !redraw {
            return;
        }
        // Without redraws the hint could never be taken back, so only the label is printed.
        let text = format!("  {}... ", if redraw { running } else { &self.label });
        if self.shown == 0 {
            print!("{text}");
        } else {
            print!("\r{text:<width$}", width = self.shown);
        }
        let _ = std::io::stdout().flush();
        self.shown = self.shown.max(text.chars().count());
    }
    fn end(&mut self, outcome: &str) {
        if !self.open {
            println!("  {outcome}");
        } else if redraw_allowed() {
            let text = format!("  {}... ", self.label);
            print!("\r{:<width$}", "", width = self.shown);
            println!("\r{text}{outcome}");
        } else {
            println!("{outcome}");
        }
        self.open = false;
        self.detail(&format!("  -> {outcome}"));
    }
    fn close_line(&mut self) {
        if self.open {
            println!();
            self.open = false;
        }
    }
    /// A paragraph after the steps.
    fn say(&mut self, text: &str) {
        self.close_line();
        println!("{text}");
        self.detail(text);
    }
}

/// `nts-time install ...` and `nts-time uninstall`: elevates when needed and returns the
/// process exit code.
pub fn command(args: &[String]) -> i32 {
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
    if !os::is_elevated() {
        // Started from Settings > Apps (a window of its own): hand over to the elevated window
        // and close. Started from a terminal: wait, so the terminal gets the exit code.
        let own_window = os::owns_interactive_console();
        println!("Windows will ask for administrator approval; {verb} continues in a new window.");
        if !own_window {
            println!("This terminal waits until that window closes.");
        }
        return match os::relaunch_elevated(args, !own_window) {
            Ok(None) | Ok(Some(0)) => {
                if !own_window {
                    println!("{verb} finished.");
                }
                0
            }
            Ok(Some(code)) => {
                eprintln!(
                    "{verb} failed (exit code {code}); details are in the window it opened and in %ProgramData%\\nts-time\\install.log"
                );
                code
            }
            Err(e) if own_window => {
                let not = if verb == "install" {
                    "installed"
                } else {
                    "uninstalled"
                };
                println!();
                println!("Not {not}: {e}.");
                os::pause_if_own_console();
                1
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    os::disable_quick_edit();
    let result = match opts {
        Some(o) => install(&o),
        None => uninstall(),
    };
    os::pause_if_own_console();
    if result.is_ok() { 0 } else { 1 }
}

/// Double-clicked in Explorer: say what installing does and offer it. The check against the
/// time servers happens once, in the setup window, before anything is changed.
pub fn interactive() -> i32 {
    os::disable_quick_edit();
    let version = env!("CARGO_PKG_VERSION");
    let paths = Paths::new().ok();
    let installed =
        paths.as_ref().is_some_and(|p| p.exe.exists()) || task::exists().unwrap_or(false);
    let result = if installed {
        // The installed version, not this file's: the user may have double-clicked a newer
        // download.
        let installed_version = w32time::Key::open(UNINSTALL_KEY, false)
            .and_then(|k| k.get_string("DisplayVersion"))
            .ok()
            .flatten();
        let name = match &installed_version {
            Some(v) => format!("nts-time {v}"),
            None => "nts-time".to_string(),
        };
        // A setup that stopped part-way (and turned Windows time sync back on) leaves the
        // program without an enabled task: say so rather than claim it keeps the clock.
        // A standard account cannot read the SYSTEM task (Access is denied), so the signal is
        // W32Time's Type, which anyone can read: NoSync exactly while nts-time is the time
        // source. An elevated reader also sees a missing or disabled task.
        let w32time_off = w32time::Key::open(w32time::PARAMETERS, false)
            .and_then(|k| k.get_string("Type"))
            .map(|t| t.as_deref() == Some("NoSync"))
            .unwrap_or(true);
        let task_off = matches!(task::state(), Ok(None) | Ok(Some(task::DISABLED)));
        let syncing = w32time_off && !task_off;
        if syncing {
            println!("{name} is installed and keeps this PC's clock accurate.");
            match paths.as_ref().and_then(|p| last_run(&p.log)) {
                Some(run) => println!("Last sync {}: {}.", ago(&run), describe_run(&run)),
                None => {
                    println!("No sync has been recorded yet; the first runs within 15 minutes.")
                }
            }
        } else {
            println!("{name} is only partly installed and is not keeping the clock in sync.");
            println!(
                "Its setup did not finish. Run setup again, or uninstall it from Settings > Apps."
            );
        }
        if installed_version.as_deref().is_some_and(|v| v != version) {
            let me = std::env::current_exe()
                .map(|p| os::quote_arg(&p.to_string_lossy()))
                .unwrap_or_else(|_| "nts-time.exe".into());
            println!();
            println!("This file is version {version}. To switch to it, run in a terminal:");
            println!("  {me} install");
        }
        println!();
        println!("{UNINSTALL_HINT}");
        0
    } else {
        println!("nts-time {version}");
        println!("Keeps this PC's clock accurate using authenticated time servers (NTS).");
        println!();
        println!("Installing will:");
        println!(
            "  - check the time servers first, and stop before touching Windows' time settings if they don't agree"
        );
        println!("  - copy nts-time to Program Files and run it at startup and every 15 minutes");
        println!(
            "  - turn off Windows time sync (your settings are backed up and put back if you uninstall)"
        );
        println!("  - add nts-time to Settings > Apps, where you can uninstall it");
        println!();
        if !os::confirm("Install nts-time now?") {
            println!("Nothing was installed.");
            0
        } else if os::is_elevated() {
            println!();
            let opts = InstallOptions {
                servers: None,
                interval_minutes: 15,
            };
            if install(&opts).is_ok() { 0 } else { 1 }
        } else {
            println!(
                "Windows will ask for administrator approval; setup continues in a new window."
            );
            match os::relaunch_elevated(&["install".to_string()], false) {
                // The setup window takes over from here; this one closes.
                Ok(_) => return 0,
                Err(e) => {
                    println!();
                    println!("Not installed: {e}.");
                    1
                }
            }
        }
    };
    os::pause_if_own_console();
    result
}

fn install(opts: &InstallOptions) -> Result<(), String> {
    println!("nts-time {} setup", env!("CARGO_PKG_VERSION"));
    println!();
    let mut log = Log::default();
    let result = install_inner(opts, &mut log);
    if log.open {
        log.end("failed");
    }
    println!();
    match &result {
        Ok(()) => {
            log.say("nts-time is installed and will keep this PC's clock accurate.");
            log.say(UNINSTALL_HINT);
        }
        Err(e) => {
            log.say(&format!("Setup stopped: {e}"));
        }
    }
    if log.file.is_some()
        && let Ok(p) = Paths::new()
    {
        println!("Details: {}", p.install_log.display());
    }
    result
}

fn install_inner(opts: &InstallOptions, log: &mut Log) -> Result<(), String> {
    let p = Paths::new()?;
    let checker = Checker::default();
    let source =
        std::env::current_exe().map_err(|e| format!("cannot locate the executable: {e}"))?;
    let mut dry_args = vec![];
    if let Some(s) = &opts.servers {
        dry_args = vec!["--servers".to_string(), s.clone()];
    }
    let cfg = crate::parse_args(dry_args.clone())?;

    // Validate existing contents before changing parent ACLs: propagation must not hide
    // previously writable files (or writable handles opened before installation). Every
    // existing file is checked, not just the ones written below: a planted DLL beside the
    // program would be loaded by the SYSTEM task.
    checker.assert_trusted_tree(&p.bin_dir)?;
    checker.assert_trusted_tree(&p.data_dir)?;
    checker.initialize_protected_directory(&p.bin_dir)?;
    checker.initialize_protected_directory(&p.data_dir)?;
    log.file = Some(
        crate::open_output(&p.install_log, false)
            .map_err(|e| format!("{}: {e}", p.install_log.display()))?,
    );
    log.detail(&format!(
        "nts-time {} install from {}",
        env!("CARGO_PKG_VERSION"),
        source.display()
    ));
    install_steps(opts, &p, &source, &cfg, log)
}

fn install_steps(
    opts: &InstallOptions,
    p: &Paths,
    source: &Path,
    cfg: &crate::Config,
    log: &mut Log,
) -> Result<(), String> {
    // Check the servers are reachable and agree before changing anything else.
    let total = cfg.servers.len();
    log.begin_showing(
        "Checking time servers",
        &format!("Checking time servers (0 of {total})"),
    );
    let (run, code) = {
        let log = &mut *log;
        crate::run_once(cfg, &mut |done, total| {
            log.progress(&format!("Checking time servers ({done} of {total})"));
        })?
    };
    for line in crate::report_lines(&run) {
        log.detail(&line);
    }
    if code != 0 {
        log.end("failed");
        return Err(format!(
            "{}. Windows' time settings were not changed.",
            check_failure(&run, code, cfg.max_offset)
        ));
    }
    log.end(&check_summary(&run));

    // A reinstall: the scheduled run must neither start nor be cut off while the program is
    // replaced. Registering the task below turns it back on; if a step before that fails, the
    // previous install's task is turned back on instead, so it keeps the clock in sync.
    let had_task = task::exists()?;
    quiesce_task(log)?;
    if let Err(e) = install_files(source, p, log) {
        if log.open {
            log.end("failed");
        }
        if had_task && let Err(e) = task::set_enabled(task::FOLDER, task::NAME, true) {
            log.detail(&format!("could not re-enable the previous task: {e}"));
        }
        return Err(e);
    }

    // From here a failure must not leave the PC with no time sync at all.
    if let Err(e) = switch_to_nts_time(opts, p, log) {
        if log.open {
            log.end("failed");
        }
        let put_back = put_windows_sync_back(p, log);
        return Err(format!("{e}. {put_back}"));
    }

    // First real run now, and show its result. Everything is in place already, so a problem
    // here is reported, not treated as a failed setup: the task runs again on schedule.
    log.begin_showing(
        "Running the first sync",
        "Running the first sync (this can take a few minutes)",
    );
    let first_started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let result = match task::run_and_wait(Duration::from_secs(6 * 60)) {
        Ok(r) => r,
        Err(e) => {
            log.detail(&format!("first run: {e}"));
            log.end("could not start it now; it runs at the next scheduled time");
            return Ok(());
        }
    };
    log.detail(&format!("first run: LastTaskResult={result}"));
    // Only this run's line: an older one may be there from an earlier install.
    let run = last_run(&p.log).filter(|v| v["started_unix"].as_f64() >= Some(first_started - 5.0));
    if let Some(v) = &run {
        log.detail(&format!("action: {}", v["action"].as_str().unwrap_or("")));
        log.detail(&format!(
            "selection: {}",
            v["selection"]["reason"].as_str().unwrap_or("")
        ));
    }
    match run {
        Some(v) => log.end(&describe_run(&v)),
        None => log.end(&format!(
            "finished with result {result}; it runs again at the next scheduled time"
        )),
    }
    Ok(())
}

/// Copies the program, backs up W32Time once and adds the Settings > Apps entry.
fn install_files(source: &Path, p: &Paths, log: &mut Log) -> Result<(), String> {
    log.begin("Copying nts-time to Program Files");
    copy_program(source, &p.exe)?;
    let size = std::fs::metadata(&p.exe).map(|m| m.len()).unwrap_or(0);
    log.detail(&format!("installed {} ({} bytes)", p.exe.display(), size));
    log.end("done");

    // Save the original W32Time settings once, so a reinstall never overwrites the real originals.
    log.begin("Backing up Windows time settings");
    if p.backup.exists() {
        log.detail(&format!("keeping existing backup {}", p.backup.display()));
        log.end("already backed up");
    } else {
        let backup = w32time::capture(utc_timestamp(SystemTime::now()))?;
        let json = serde_json::to_string_pretty(&backup).expect("serialize backup");
        let mut f = crate::open_output(&p.backup, true)
            .map_err(|e| format!("{}: {e}", p.backup.display()))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("{}: {e}", p.backup.display()))?;
        log.detail(&format!("saved W32Time settings to {}", p.backup.display()));
        log.end("done");
    }

    // Before Windows time sync is turned off, so that from here on there is always an entry to
    // uninstall from, and the backup it restores from already exists.
    log.begin("Adding nts-time to Settings > Apps");
    write_uninstall_entry(p, size)?;
    log.end("done");
    Ok(())
}

/// Turns off W32Time's sync and registers the task that replaces it.
fn switch_to_nts_time(opts: &InstallOptions, p: &Paths, log: &mut Log) -> Result<(), String> {
    log.begin("Turning off Windows time sync");
    w32time::disable_windows_sync()?;
    log.detail(
        "W32Time: Type=NoSync, Secure Time Seeding off, Time Synchronization tasks disabled",
    );
    log.end("done");

    let mut arguments = format!("--apply --log {}", os::quote_arg(&p.log.to_string_lossy()));
    if let Some(s) = &opts.servers {
        arguments.push_str(&format!(" --servers \"{s}\""));
    }
    let every = match opts.interval_minutes {
        1 => "every minute".to_string(),
        m => format!("every {m} minutes"),
    };
    log.begin(&format!(
        "Scheduling nts-time to run at startup and {every}"
    ));
    let start = utc_task_boundary(SystemTime::now() + Duration::from_secs(60));
    task::register(&task::definition(
        &p.exe.to_string_lossy(),
        &arguments,
        opts.interval_minutes,
        &start,
    ))?;
    // A reinstall disabled the existing task; do not rely on re-registering to enable it.
    task::set_enabled(task::FOLDER, task::NAME, true)?;
    log.detail(&format!(
        "registered task {}\\{} (every {} min and at boot)",
        task::FOLDER,
        task::NAME,
        opts.interval_minutes
    ));
    log.end("done");
    Ok(())
}

/// After a failed switch: restores W32Time from the backup, as uninstall would. Returns a
/// sentence for the user saying whether that worked.
fn put_windows_sync_back(p: &Paths, log: &mut Log) -> String {
    log.begin("Turning Windows time sync back on");
    let restored = std::fs::read_to_string(&p.backup)
        .map_err(|e| format!("{}: {e}", p.backup.display()))
        .and_then(|text| w32time::validate(&text))
        .and_then(|backup| w32time::restore(Some(&backup)));
    match restored {
        Ok(summary) => {
            log.detail(&summary);
            match w32time::restart_and_resync() {
                Ok(transcript) => log.detail(&transcript),
                Err(e) => log.detail(&format!("W32Time restart: {e}")),
            }
            log.end("done");
            "Windows time sync was turned back on with your original settings; uninstall nts-time from Settings > Apps to remove the rest".into()
        }
        Err(e) => {
            log.end(&format!("failed ({e})"));
            "Windows time sync could not be turned back on; uninstall nts-time from Settings > Apps to restore it".into()
        }
    }
}

/// Before the program is replaced or removed: no new scheduled run may start, and one that is
/// running is allowed to finish. A run that is slewing holds the clock rate off nominal until
/// it ends (at most five minutes), so it is stopped only as a last resort.
fn quiesce_task(log: &mut Log) -> Result<(), String> {
    if !task::exists()? {
        return Ok(());
    }
    task::set_enabled(task::FOLDER, task::NAME, false)?;
    if task::state()? != Some(task::RUNNING) {
        return Ok(());
    }
    log.begin_showing(
        "Waiting for the current sync to finish",
        "Waiting for the current sync to finish (at most a few minutes)",
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(6 * 60);
    while task::state()? == Some(task::RUNNING) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(2));
    }
    if task::state()? == Some(task::RUNNING) {
        task::stop()?;
        log.end("stopped it");
    } else {
        log.end("done");
    }
    Ok(())
}

// ---------------------------------------------------------------- plain-language results

/// 0.0059 -> "5.9 ms", 3.2 -> "3.2 s", 7200 -> "2.0 h".
fn amount(seconds: f64) -> String {
    let a = seconds.abs();
    if a < 1.0 {
        format!("{:.1} ms", a * 1e3)
    } else if a < 120.0 {
        format!("{a:.1} s")
    } else if a < 7_200.0 {
        format!("{:.0} min", a / 60.0)
    } else if a < 172_800.0 {
        format!("{:.1} h", a / 3_600.0)
    } else {
        format!("{:.1} days", a / 86_400.0)
    }
}

/// `offset` is the correction the servers ask for: negative means the clock is ahead.
fn clock_error(offset: f64) -> String {
    if offset.abs() < ACCURATE {
        return "this PC's clock is already accurate (within 0.1 ms)".into();
    }
    let direction = if offset < 0.0 { "ahead" } else { "behind" };
    format!("this PC's clock is {} {direction}", amount(offset))
}

/// Below this a correction is reported as "already accurate" rather than as "0.0 ms".
const ACCURATE: f64 = 0.000_1;

fn check_summary(run: &crate::Run) -> String {
    let responded = run.servers.iter().filter(|s| s.best.is_some()).count();
    let silent = run.servers.len() - responded;
    let agree = run.selection.truechimers.len();
    // Servers that did not answer are not disagreeing; say which is which.
    let who = if silent == 0 {
        format!("{agree} of {responded} agree")
    } else {
        format!("{agree} of {responded} that answered agree ({silent} did not answer)")
    };
    match run.selection.offset {
        Some(o) => format!("{who}; {}", clock_error(o)),
        None => who,
    }
}

fn check_failure(run: &crate::Run, code: i32, max_offset: f64) -> String {
    let responded = run.servers.iter().filter(|s| s.best.is_some()).count();
    match (code, run.selection.offset) {
        (3, Some(o)) => format!(
            "the time servers agree that {}, more than the {} nts-time corrects on its own; set the date and time by hand first",
            clock_error(o),
            amount(max_offset)
        ),
        (2, _) if responded == 0 => {
            "no time server answered; check the internet connection (nts-time needs TCP port 4460 and UDP port 123)".to_string()
        }
        (2, _) => format!(
            "the time servers did not agree well enough ({})",
            run.selection.reason
        ),
        _ => run.action.clone(),
    }
}

/// One line of runs.jsonl in words, such as "clock corrected by 6.9 ms, gradually over 14 s".
fn describe_run(v: &serde_json::Value) -> String {
    let detail = &v["action_detail"];
    let requested = detail["requested"].as_f64().unwrap_or(0.0);
    let action = v["action"].as_str().unwrap_or("");
    match detail["kind"].as_str() {
        Some("step") => format!("clock corrected by {} (set directly)", amount(requested)),
        Some("slew-failed-then-step") => format!(
            "clock corrected by {} (set directly after the gradual correction misbehaved)",
            amount(requested)
        ),
        Some(_) if requested.abs() < ACCURATE => {
            "clock was already accurate (within 0.1 ms)".into()
        }
        Some(_) => format!(
            "clock corrected by {}, gradually over {:.0} s",
            amount(requested),
            detail["slew_seconds"].as_f64().unwrap_or(0.0)
        ),
        None if action.starts_with("refused: no agreement") => {
            "not corrected, the time servers did not agree; it tries again at the next run".into()
        }
        None if action.starts_with("refused: offset") => {
            "not corrected, the clock is off by more than nts-time corrects on its own".into()
        }
        None => crate::printable(action),
    }
}

/// "3 minutes ago" for a runs.jsonl line.
fn ago(v: &serde_json::Value) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let secs = (now - v["started_unix"].as_f64().unwrap_or(now)).max(0.0) as u64;
    let (n, unit) = match secs {
        0..60 => return "just now".into(),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// Copies this program into place through a new file and a rename, so a failed copy never
/// leaves a half-written program for the SYSTEM task to run. Reinstalling from the installed
/// copy itself (to change options) keeps the file as it is.
fn copy_program(source: &Path, target: &Path) -> Result<(), String> {
    if os::same_path(source, target) {
        return Ok(());
    }
    // Others may read the file meanwhile, but not change, rename or delete it.
    let bytes = {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(source)
            .map_err(|e| format!("{}: {e}", source.display()))?;
        let mut bytes = vec![];
        f.read_to_end(&mut bytes)
            .map_err(|e| format!("{}: {e}", source.display()))?;
        bytes
    };
    let staged = acl::sibling(target, ".new");
    // A leftover from an interrupted install passed the tree check, so it can go.
    if staged.exists() {
        std::fs::remove_file(&staged).map_err(|e| format!("{}: {e}", staged.display()))?;
    }
    {
        let mut f =
            crate::open_output(&staged, true).map_err(|e| format!("{}: {e}", staged.display()))?;
        f.write_all(&bytes)
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("{}: {e}", staged.display()))?;
    }
    let (from, to) = (wide(&staged), wide(target));
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == FALSE
    {
        let e = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(&staged);
        return Err(format!("cannot replace {}: {e}", target.display()));
    }
    Ok(())
}

fn write_uninstall_entry(p: &Paths, size: u64) -> Result<(), String> {
    let key = w32time::Key::create(UNINSTALL_KEY)?;
    let exe = p.exe.to_string_lossy();
    key.set_string("DisplayName", "nts-time")?;
    key.set_string("DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    key.set_string("Publisher", "nts-time contributors")?;
    key.set_string("DisplayIcon", &format!("{exe},0"))?;
    key.set_string("InstallLocation", &p.bin_dir.to_string_lossy())?;
    key.set_string("UninstallString", &format!("\"{exe}\" uninstall"))?;
    key.set_string("QuietUninstallString", &format!("\"{exe}\" uninstall"))?;
    key.set_string("URLInfoAbout", REPOSITORY)?;
    key.set_string("HelpLink", REPOSITORY)?;
    key.set_dword("NoModify", 1)?;
    key.set_dword("NoRepair", 1)?;
    key.set_dword("EstimatedSize", size.div_ceil(1024) as u32)?;
    Ok(())
}

/// The newest line of runs.jsonl.
fn last_run(log: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(log).ok()?;
    serde_json::from_str(text.lines().last()?).ok()
}

fn uninstall() -> Result<(), String> {
    println!("nts-time {} uninstall", env!("CARGO_PKG_VERSION"));
    println!();
    let mut log = Log::default();
    let result = uninstall_steps(&mut log);
    if log.open {
        log.end("failed");
    }
    println!();
    match &result {
        Ok(()) => {
            log.say("nts-time is uninstalled. Windows keeps the clock in sync again.");
            if let Ok(p) = Paths::new()
                && p.data_dir.is_dir()
            {
                log.say(&format!(
                    "Its logs are kept in {}; delete that folder if you don't want them.",
                    p.data_dir.display()
                ));
            }
        }
        Err(e) => log.say(&format!(
            "Uninstall stopped: {e}\nRun it again from Settings > Apps once the problem is fixed."
        )),
    }
    result
}

fn uninstall_steps(log: &mut Log) -> Result<(), String> {
    let p = Paths::new()?;
    let checker = Checker::default();

    // Check everything this reads or deletes before it changes anything. Any user can create
    // %ProgramData%\nts-time on a machine where nts-time was never installed, and the backup
    // in it decides which time server and service settings are written back below.
    checker.assert_trusted_item(&p.bin_dir, true)?;
    checker.assert_trusted_item(&p.exe, false)?;
    checker.assert_trusted_item(&p.data_dir, true)?;
    checker.assert_trusted_item(&p.backup, false)?;
    let restore = if p.backup.exists() {
        let len = std::fs::metadata(&p.backup)
            .map_err(|e| format!("{}: {e}", p.backup.display()))?
            .len();
        if len > w32time::MAX_BACKUP_BYTES {
            return Err(format!("Refusing oversized backup: {}", p.backup.display()));
        }
        let text = std::fs::read_to_string(&p.backup)
            .map_err(|e| format!("{}: {e}", p.backup.display()))?;
        Some(w32time::validate(&text)?)
    } else {
        None
    };
    // Logging is optional here: an untrusted install.log is skipped, never written through.
    if p.data_dir.is_dir() && checker.assert_trusted_item(&p.install_log, false).is_ok() {
        log.file = crate::open_output(&p.install_log, false).ok();
        log.detail(&format!("nts-time {} uninstall", env!("CARGO_PKG_VERSION")));
    }

    if task::exists()? {
        quiesce_task(log)?;
        log.begin("Removing the scheduled task");
        task::delete()?;
        log.detail("removed task \\nts-time\\Sync");
        log.end("done");
    }

    // W32Time first: if restoring fails, the program and its Settings > Apps entry are still
    // there, so the uninstall can simply be run again.
    log.begin("Restoring Windows time settings");
    let summary = w32time::restore(restore.as_ref())?;
    if restore.is_some() {
        let stamp = compact_timestamp(SystemTime::now());
        let renamed = p
            .data_dir
            .join(format!("w32time-backup.restored-{stamp}.json"));
        std::fs::rename(&p.backup, &renamed).map_err(|e| format!("{}: {e}", p.backup.display()))?;
        log.detail(&summary);
        log.end("done");
    } else {
        log.detail(&summary);
        log.end("no saved settings found, so Windows' defaults were set");
    }

    log.begin("Removing nts-time from Settings > Apps");
    match w32time::Key::delete_tree(UNINSTALL_KEY) {
        Ok(()) => log.end("done"),
        Err(e) => log.end(&format!("could not ({e})")),
    }

    // The settings are back; a service that will not start now (for example because the
    // backup says it was disabled) is reported, not treated as a failed uninstall.
    log.begin("Restarting Windows Time and syncing the clock");
    match w32time::restart_and_resync() {
        Ok(transcript) => {
            log.detail(&transcript);
            log.end("done")
        }
        Err(e) => log.end(&format!("not done ({e}); the settings are restored")),
    }

    // The program last, and only the program, never the directory tree: anything else in
    // there (such as --slew-test results) is not ours to delete. A file that cannot be removed
    // is reported; time sync has already been handed back to Windows.
    log.begin("Removing the program");
    match remove_program(&p, log) {
        Ok(outcome) => log.end(&outcome),
        Err(e) => log.end(&format!(
            "could not ({e}); delete {} by hand",
            p.bin_dir.display()
        )),
    }
    Ok(())
}

/// Removes nts-time.exe and, when nothing else is in it, its directory. Returns the outcome.
fn remove_program(p: &Paths, log: &mut Log) -> Result<String, String> {
    let running_installed_copy = std::env::current_exe()
        .map(|me| os::same_path(&me, &p.exe))
        .unwrap_or(false);
    let mut pending = None;
    if p.exe.exists() {
        if running_installed_copy {
            // A running program cannot delete itself, but it can be renamed. The renamed file
            // goes at the next reboot; a reinstall before then writes a fresh nts-time.exe,
            // which that reboot leaves alone.
            let doomed = acl::sibling(&p.exe, &format!(".uninstalled-{}", std::process::id()));
            std::fs::rename(&p.exe, &doomed).map_err(|e| format!("{}: {e}", p.exe.display()))?;
            let name = wide(&doomed);
            if unsafe { MoveFileExW(name.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) }
                == FALSE
            {
                return Err(format!(
                    "cannot schedule {} for deletion: {}",
                    doomed.display(),
                    std::io::Error::last_os_error()
                ));
            }
            pending = Some(doomed);
        } else {
            std::fs::remove_file(&p.exe).map_err(|e| format!("{}: {e}", p.exe.display()))?;
        }
        log.detail(&format!("removed {}", p.exe.display()));
    }
    if !p.bin_dir.exists() {
        return Ok("done".into());
    }
    let others: Vec<_> = std::fs::read_dir(&p.bin_dir)
        .map_err(|e| format!("{}: {e}", p.bin_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|path| pending.as_deref() != Some(path.as_path()))
        .collect();
    if !others.is_empty() {
        Ok(format!(
            "done; kept {} because it holds other files",
            p.bin_dir.display()
        ))
    } else if pending.is_some() {
        // Removed at reboot only if it is empty then, so a reinstall in between is safe.
        let name = wide(&p.bin_dir);
        unsafe { MoveFileExW(name.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
        log.detail(&format!("{} goes at the next restart", p.bin_dir.display()));
        Ok("done (the last file goes at the next restart)".into())
    } else {
        std::fs::remove_dir(&p.bin_dir).map_err(|e| format!("{}: {e}", p.bin_dir.display()))?;
        Ok("done".into())
    }
}

// ---------------------------------------------------------------- time formatting

fn civil(t: SystemTime) -> (i64, u32, u32, u32, u32, u32, u32) {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
        d.subsec_nanos(),
    )
}

/// ISO 8601 UTC with 100 ns digits, like PowerShell's (Get-Date).ToString('o').
pub fn utc_timestamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, ns) = civil(t);
    format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{:07}Z",
        ns / 100
    )
}

/// Task Scheduler's StartBoundary, in UTC.
fn utc_task_boundary(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, _) = civil(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn compact_timestamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, _) = civil(t);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn timestamps_match_known_dates() {
        let t = UNIX_EPOCH + Duration::from_secs(1_764_410_460) + Duration::from_nanos(123_456_789);
        assert_eq!(utc_timestamp(t), "2025-11-29T10:01:00.1234567Z");
        assert_eq!(utc_task_boundary(t), "2025-11-29T10:01:00Z");
        assert_eq!(compact_timestamp(t), "20251129-100100");
        assert_eq!(
            utc_task_boundary(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z"
        );
    }

    #[test]
    fn results_are_described_in_plain_words() {
        assert_eq!(amount(-0.005_89), "5.9 ms");
        assert_eq!(amount(3.24), "3.2 s");
        assert_eq!(amount(600.0), "10 min");
        assert_eq!(amount(86_400.0), "24.0 h");
        assert_eq!(clock_error(-0.0059), "this PC's clock is 5.9 ms ahead");
        assert_eq!(clock_error(2.5), "this PC's clock is 2.5 s behind");
        assert_eq!(
            clock_error(0.000_04),
            "this PC's clock is already accurate (within 0.1 ms)"
        );
        let tiny = serde_json::json!({
            "action": "slewed clock by +0.000040 s",
            "action_detail": {"kind": "slew", "requested": 0.000_04, "slew_seconds": 0.1}
        });
        assert_eq!(
            describe_run(&tiny),
            "clock was already accurate (within 0.1 ms)"
        );

        let slew = serde_json::json!({
            "action": "slewed clock by -0.006941 s over 13.9 s at 500.0 ppm (measured -0.006938 s)",
            "action_detail": {"kind": "slew", "requested": -0.006941, "slew_seconds": 13.9}
        });
        assert_eq!(
            describe_run(&slew),
            "clock corrected by 6.9 ms, gradually over 14 s"
        );
        let step = serde_json::json!({
            "action": "stepped clock by +3.000000 s",
            "action_detail": {"kind": "step", "requested": 3.0}
        });
        assert_eq!(
            describe_run(&step),
            "clock corrected by 3.0 s (set directly)"
        );
        let refused = serde_json::json!({"action": "refused: no agreement", "action_detail": null});
        assert!(
            describe_run(&refused).starts_with("not corrected, the time servers did not agree")
        );

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now - 5.0})),
            "just now"
        );
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now - 61.0})),
            "1 minute ago"
        );
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now - 7_300.0})),
            "2 hours ago"
        );
    }

    #[test]
    fn servers_that_did_not_answer_are_not_counted_as_disagreeing() {
        let server = |host: &str, answered: bool| crate::ServerResult {
            host: host.into(),
            group: host.into(),
            ke_ms: None,
            ntp_server: None,
            samples: vec![],
            sample_errors: vec![],
            best: answered.then(|| crate::Sample {
                t1_unix_ns: 0,
                t2_rel: 0.0,
                t3_rel: 0.0,
                t4_rel: 0.0,
                offset: -0.0059,
                delay: 0.01,
                stratum: 1,
                root_delay: 0.0,
                root_dispersion: 0.0,
            }),
            error: (!answered).then(|| "NTS-KE connect timed out".into()),
        };
        let run = |servers: Vec<crate::ServerResult>| {
            let selection = crate::select(&servers, 3);
            crate::Run {
                version: "test",
                started_unix: 0.0,
                apply: false,
                servers,
                selection,
                action: String::new(),
                action_detail: None,
            }
        };
        let all = run(["a", "b", "c", "d"].map(|h| server(h, true)).into());
        assert_eq!(
            check_summary(&all),
            "4 of 4 agree; this PC's clock is 5.9 ms ahead"
        );
        let two_silent = run(vec![
            server("a", true),
            server("b", true),
            server("c", true),
            server("d", false),
            server("e", false),
        ]);
        assert_eq!(
            check_summary(&two_silent),
            "3 of 3 that answered agree (2 did not answer); this PC's clock is 5.9 ms ahead"
        );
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
        // The same lists as tests/install-security.Tests.ps1 uses for install.ps1 -Servers.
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
