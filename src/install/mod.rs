//! `nts-time install` and `nts-time uninstall`: the program installs itself, so a release is
//! one .exe. This is a port of install.ps1 / uninstall.ps1 (kept as a fallback for now), with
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

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use acl::{Checker, wide};
use gui::{Event, Mark};

/// Passed to the elevated copy by the copy that asked for approval: show the window, not
/// console text. Not for people to type.
pub const WINDOW_FLAG: &str = "--window";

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

/// Install and uninstall output. The console or the window shows one plain line per step;
/// everything, including the technical detail, is also appended to
/// %ProgramData%\nts-time\install.log once that directory is known to be protected.
#[derive(Default)]
struct Log {
    file: Option<std::fs::File>,
    /// The window, when there is one: each step also goes there.
    window: Option<gui::Sink>,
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
        if let Some(w) = &self.window {
            w.send(Event::Begin(label.to_string()));
        }
        self.progress(running);
    }
    /// Replaces the open step's text, in a console window.
    fn progress(&mut self, running: &str) {
        if let Some(w) = &self.window {
            w.send(Event::Progress(running.to_string()));
        }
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
    /// The open step finished as intended.
    fn end(&mut self, outcome: &str) {
        self.finish(Mark::Done, outcome);
    }
    /// The open step finished, but not fully; setup or uninstall goes on.
    fn warn(&mut self, outcome: &str) {
        self.finish(Mark::Warning, outcome);
    }
    /// The open step failed.
    fn fail(&mut self, outcome: &str) {
        self.finish(Mark::Failed, outcome);
    }
    fn finish(&mut self, mark: Mark, outcome: &str) {
        if let Some(w) = &self.window
            && self.open
        {
            w.send(Event::End(mark, outcome.to_string()));
        }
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
        self.say_in_window(text, text);
    }
    /// Like `say`, but the window gets `window_text`: its title already says what `text`
    /// starts with ("Setup stopped", say).
    fn say_in_window(&mut self, text: &str, window_text: &str) {
        self.close_line();
        println!("{text}");
        self.detail(text);
        if let Some(w) = &self.window {
            w.send(Event::Say(window_text.to_string()));
        }
    }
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
            return in_window(Some(InstallOptions {
                servers: None,
                interval_minutes: 15,
            }));
        }
        return match os::relaunch_elevated(&["install".into(), WINDOW_FLAG.into()], false) {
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
    let mut rows = vec![];
    match paths.as_ref().and_then(|p| last_run(&p.log)) {
        Some(run) => {
            rows.push(gui::Row {
                image: if corrected(&run) {
                    gui::IMG_STATUS_SUCCESS
                } else {
                    gui::IMG_STATUS_WARNING
                },
                label: "Last sync".into(),
                value: format!("{}: {}", ago(&run), describe_run(&run)),
            });
            if let Some(servers) = servers_summary(&run) {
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
            value: "none recorded yet; the first runs within 15 minutes".into(),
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
            title: "nts-time is keeping this PC's clock accurate".into(),
            subtitle: "It checks the time with authenticated time servers (NTS) at startup and on a schedule. It can also be uninstalled from Settings > Apps.".into(),
            rows,
            actions,
        },
        paths.map(|p| p.install_log),
        None,
    )
}

/// An error message as a sentence on its own: capital first letter, full stop.
fn sentence(e: &str) -> String {
    let mut chars = e.trim().chars();
    let mut s: String = match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

/// "8 of 8 agree", from a run record.
fn servers_summary(v: &serde_json::Value) -> Option<String> {
    let servers = v["servers"].as_array()?;
    let responded = servers.iter().filter(|s| !s["best"].is_null()).count();
    let agree = v["selection"]["truechimers"].as_array().map_or(0, Vec::len);
    if responded == 0 {
        return Some("none answered".into());
    }
    let silent = servers.len() - responded;
    Some(if silent == 0 {
        format!("{agree} of {responded} agree")
    } else {
        format!("{agree} of {responded} that answered agree ({silent} did not answer)")
    })
}

fn install(opts: &InstallOptions, window: Option<gui::Sink>) -> Result<(), String> {
    println!("nts-time {} setup", env!("CARGO_PKG_VERSION"));
    println!();
    let mut log = Log {
        window,
        ..Log::default()
    };
    let result = install_inner(opts, &mut log);
    if log.open {
        log.fail("failed");
    }
    println!();
    match &result {
        Ok(()) => {
            log.say("nts-time is installed and will keep this PC's clock accurate.");
            log.say(UNINSTALL_HINT);
        }
        Err(e) => {
            log.say_in_window(&format!("Setup stopped: {e}"), &sentence(e));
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
    install_steps(opts, &p, &checker, &source, &cfg, log)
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

fn install_steps(
    opts: &InstallOptions,
    p: &Paths,
    checker: &Checker,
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
        log.fail("failed");
        return Err(format!(
            "{}. Windows' time settings were not changed.",
            check_failure(&run, code, cfg.max_offset)
        ));
    }
    log.end(&check_summary(&run));

    // A reinstall: the scheduled run must neither start nor be cut off while the program is
    // replaced. Up to the registration of the new task (which is registered turned off),
    // Windows' time settings are not touched, and a failure turns the previous
    // installation's task back on if it was on, so it goes on keeping the clock.
    let was_on = quiesce_task(log)?;
    let prepared =
        prepare_files(p, checker, source, log).and_then(|()| register_task(opts, p, log));
    if let Err(e) = prepared {
        if log.open {
            log.fail("failed");
        }
        if was_on && let Err(e) = task::set_enabled(task::FOLDER, task::NAME, true) {
            log.detail(&format!("could not turn the previous task back on: {e}"));
        }
        return Err(e);
    }

    // From here a failure must not leave the PC with no time sync at all.
    if let Err(e) = switch_to_nts_time(log) {
        if log.open {
            log.fail("failed");
        }
        let put_back = put_windows_sync_back(p, checker, log);
        return Err(format!("{e}. {put_back}"));
    }
    first_sync(p, checker, log)
}

/// Backs up W32Time once, copies the program and adds the Settings > Apps entry.
fn prepare_files(p: &Paths, checker: &Checker, source: &Path, log: &mut Log) -> Result<(), String> {
    // The original W32Time settings first: they are what any later failure, and uninstall,
    // put back. Saved once, so a reinstall never overwrites the real originals; an existing
    // copy must be one uninstall can use.
    log.begin("Backing up Windows time settings");
    match read_backup(checker, p) {
        Ok(Some(_)) => {
            log.detail(&format!("keeping existing backup {}", p.backup.display()));
            log.end("already backed up");
        }
        Ok(None) => {
            save_backup(p)?;
            log.detail(&format!("saved W32Time settings to {}", p.backup.display()));
            log.end("done");
        }
        // Windows time sync is still on, so the settings in force are still the originals:
        // the unusable copy (left by an interrupted setup, say) is set aside and they are
        // saved again.
        Err(e) if !w32time::sync_is_off()? => {
            let aside = p.data_dir.join(format!(
                "w32time-backup.damaged-{}.json",
                compact_timestamp(SystemTime::now())
            ));
            std::fs::rename(&p.backup, &aside)
                .map_err(|e| format!("{}: {e}", p.backup.display()))?;
            log.detail(&format!(
                "unusable backup ({e}) moved to {}",
                aside.display()
            ));
            save_backup(p)?;
            log.end("done (an unusable earlier copy was set aside)");
        }
        Err(e) => {
            return Err(format!(
                "the saved copy of Windows' time settings cannot be used ({e}). To go back to Windows' own time sync, rename {} and uninstall nts-time from Settings > Apps: Windows' default time settings are then set",
                p.backup.display()
            ));
        }
    }

    log.begin("Copying nts-time to Program Files");
    copy_program(source, &p.exe)?;
    let size = std::fs::metadata(&p.exe).map(|m| m.len()).unwrap_or(0);
    log.detail(&format!("installed {} ({} bytes)", p.exe.display(), size));
    log.end("done");

    // Before Windows time sync is turned off, so that from here on there is always an entry to
    // uninstall from.
    log.begin("Adding nts-time to Settings > Apps");
    write_uninstall_entry(p, size)?;
    log.end("done");
    Ok(())
}

/// The W32Time backup, read once through the handle it was checked on, and validated. `None`
/// when there is none.
fn read_backup(checker: &Checker, p: &Paths) -> Result<Option<w32time::Restore>, String> {
    let Some(bytes) = checker.read_trusted_file(&p.backup, w32time::MAX_BACKUP_BYTES)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{} is not UTF-8 text", p.backup.display()))?;
    w32time::validate(&text).map(Some)
}

/// Captures the current W32Time settings and publishes them as the backup only when complete
/// and acceptable to uninstall: written to a new file, checked, flushed, then renamed into
/// place, never over an existing backup.
fn save_backup(p: &Paths) -> Result<(), String> {
    let backup = w32time::capture(utc_timestamp(SystemTime::now()))?;
    let json = serde_json::to_string_pretty(&backup).expect("serialize backup");
    if json.len() as u64 > w32time::MAX_BACKUP_BYTES {
        return Err("Windows' time settings are too large to back up; nothing was changed".into());
    }
    w32time::validate(&json).map_err(|e| {
        format!("Windows' time settings hold a value nts-time could not put back later ({e}); nothing was changed")
    })?;
    let staged = acl::sibling(&p.backup, ".new");
    // A leftover from an interrupted install passed the tree check, so it can go.
    if staged.exists() {
        std::fs::remove_file(&staged).map_err(|e| format!("{}: {e}", staged.display()))?;
    }
    {
        let mut f =
            crate::open_output(&staged, true).map_err(|e| format!("{}: {e}", staged.display()))?;
        f.write_all(json.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("{}: {e}", staged.display()))?;
    }
    let (from, to) = (wide(&staged), wide(&p.backup));
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == FALSE {
        let e = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(&staged);
        return Err(format!("cannot save {}: {e}", p.backup.display()));
    }
    Ok(())
}

/// Registers the task that replaces W32Time's sync, turned off: it is turned on only once
/// Windows time sync is off.
fn register_task(opts: &InstallOptions, p: &Paths, log: &mut Log) -> Result<(), String> {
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
    fail_point("register")?;
    let start = utc_task_boundary(SystemTime::now() + Duration::from_secs(60));
    task::register(&task::definition(
        &p.exe.to_string_lossy(),
        &arguments,
        opts.interval_minutes,
        &start,
        false,
    ))?;
    log.detail(&format!(
        "registered task {}\\{} (every {} min and at boot), not yet enabled",
        task::FOLDER,
        task::NAME,
        opts.interval_minutes
    ));
    log.end("done");
    Ok(())
}

/// Turns off W32Time's sync and turns on the task that replaces it.
fn switch_to_nts_time(log: &mut Log) -> Result<(), String> {
    log.begin("Turning off Windows time sync");
    w32time::disable_windows_sync()?;
    log.detail(
        "W32Time: Type=NoSync, Secure Time Seeding off, Time Synchronization tasks disabled",
    );
    fail_point("enable")?;
    task::set_enabled(task::FOLDER, task::NAME, true)?;
    log.detail("enabled task \\nts-time\\Sync");
    log.end("done");
    Ok(())
}

/// The first real run, now, and its result. A run that ends with a safety refusal (the
/// servers did not agree, say) or is still going is reported and setup succeeds: the task
/// runs again on schedule. A task that could not run nts-time at all would leave the PC
/// with no time sync, so setup turns Windows time sync back on and fails.
fn first_sync(p: &Paths, checker: &Checker, log: &mut Log) -> Result<(), String> {
    log.begin_showing(
        "Running the first sync",
        "Running the first sync (this can take a few minutes)",
    );
    // Only what this run appends counts: earlier lines may be there from an earlier install.
    let offset = std::fs::metadata(&p.log).map_or(0, |m| m.len());
    let outcome = match fail_point("first-run") {
        // Stands in for a task whose program cannot be started (file not found).
        Err(_) => Ok(task::RunOutcome::Finished(0x8007_0002_u32 as i32)),
        Ok(()) => task::run_and_wait(Duration::from_secs(6 * 60)),
    };
    let failure = match outcome {
        Err(e) => e,
        Ok(task::RunOutcome::StillRunning) => {
            log.detail("first run: still running after 6 minutes");
            log.warn("not finished yet; it goes on in the background and records its result");
            return Ok(());
        }
        Ok(task::RunOutcome::Finished(result)) => {
            log.detail(&format!("first run: LastTaskResult=0x{result:08X}"));
            let mut record = run_since(&p.log, offset);
            for _ in 0..10 {
                if record.is_some() || matches!(result, 0..=3) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
                record = run_since(&p.log, offset);
            }
            match record {
                Some(v) => {
                    log.detail(&format!("action: {}", v["action"].as_str().unwrap_or("")));
                    log.detail(&format!(
                        "selection: {}",
                        v["selection"]["reason"].as_str().unwrap_or("")
                    ));
                    if corrected(&v) {
                        log.end(&describe_run(&v));
                    } else {
                        log.warn(&describe_run(&v));
                    }
                    return Ok(());
                }
                // nts-time ran (its own exit codes) but recorded nothing, or the scheduler
                // has not reported yet: not proof that the task cannot run.
                None if matches!(result, 0..=3) || task::is_scheduler_status(result) => {
                    log.warn("finished without recording a result; it runs again at the next scheduled time");
                    return Ok(());
                }
                None => {
                    format!("the scheduled task could not run nts-time (result 0x{result:08X})")
                }
            }
        }
    };
    log.detail(&format!("first run: {failure}"));
    log.fail("failed");
    let put_back = put_windows_sync_back(p, checker, log);
    Err(format!("{failure}. {put_back}"))
}

/// After a failure once the switch has begun: turns nts-time's task off and restores W32Time
/// from the backup, as uninstall would. Returns a sentence for the user saying whether that
/// worked.
fn put_windows_sync_back(p: &Paths, checker: &Checker, log: &mut Log) -> String {
    log.begin("Turning Windows time sync back on");
    if let Err(e) = task::set_enabled(task::FOLDER, task::NAME, false) {
        log.detail(&format!("could not turn the task off: {e}"));
    }
    let restored = read_backup(checker, p)
        .and_then(|b| b.ok_or_else(|| format!("{} is missing", p.backup.display())))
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
            log.fail(&format!("failed ({e})"));
            "Windows time sync could not be turned back on; uninstall nts-time from Settings > Apps to restore it".into()
        }
    }
}

/// Before the program is replaced or removed: no new scheduled run may start, and one that is
/// running is allowed to finish. A run that is slewing holds the clock rate off nominal until
/// it ends (at most five minutes), so it is stopped only as a last resort, and the rate is
/// then put back here, since the stopped run could not do it.
///
/// Returns whether the task existed and was on; it is off now. If waiting fails, a task that
/// was on is turned back on, so the PC is not left without a time source.
fn quiesce_task(log: &mut Log) -> Result<bool, String> {
    let was_on = match task::state()? {
        None => return Ok(false),
        Some(state) => state != task::DISABLED,
    };
    task::set_enabled(task::FOLDER, task::NAME, false)?;
    let waited = wait_for_current_run(log);
    if let Err(e) = &waited {
        if log.open {
            log.fail("failed");
        }
        if was_on && let Err(e2) = task::set_enabled(task::FOLDER, task::NAME, true) {
            log.detail(&format!("could not turn the task back on after {e}: {e2}"));
        }
    }
    waited.map(|()| was_on)
}

fn wait_for_current_run(log: &mut Log) -> Result<(), String> {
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
    if task::state()? != Some(task::RUNNING) {
        log.end("done");
        return Ok(());
    }
    task::stop()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while task::state()? == Some(task::RUNNING) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(1));
    }
    if task::state()? == Some(task::RUNNING) {
        return Err("the running sync did not stop; try again in a few minutes".into());
    }
    match crate::clock::prepare() {
        Ok(()) => log.end("stopped it and reset the clock rate"),
        Err(e) => log.warn(&format!("stopped it; could not reset the clock rate ({e})")),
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
/// Whether the run set the clock (or found it accurate), rather than refusing to.
fn corrected(v: &serde_json::Value) -> bool {
    v["action_detail"]["kind"].is_string()
}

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
/// leaves a half-written program for the SYSTEM task to run. The bytes come from the running
/// image itself (see `os::open_running_image`), never from whatever now has its name.
/// Reinstalling from the installed copy itself (to change options) keeps the file as it is.
fn copy_program(source: &Path, target: &Path) -> Result<(), String> {
    if os::same_path(source, target) {
        return Ok(());
    }
    let bytes = {
        use std::io::Read;
        let mut f = os::open_running_image()?;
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
    // No unattended form: uninstall can need an elevation prompt and waits for Enter in a
    // window of its own, which a deployment tool would wait on for ever. An earlier version
    // advertised one.
    key.delete_value("QuietUninstallString")?;
    key.set_string("URLInfoAbout", REPOSITORY)?;
    key.set_string("HelpLink", REPOSITORY)?;
    key.set_dword("NoModify", 1)?;
    key.set_dword("NoRepair", 1)?;
    key.set_dword("EstimatedSize", size.div_ceil(1024) as u32)?;
    Ok(())
}

/// runs.jsonl gets a line per run and is never trimmed: read only this much of it.
const LOG_WINDOW: u64 = 64 * 1024;

/// Complete lines of `log` from byte `from` on, at most `LOG_WINDOW` bytes of them.
fn log_lines(log: &Path, from: u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(log) else {
        return vec![];
    };
    let mut bytes = vec![];
    if f.seek(SeekFrom::Start(from)).is_err() || f.take(LOG_WINDOW).read_to_end(&mut bytes).is_err()
    {
        return vec![];
    }
    let text = String::from_utf8_lossy(&bytes);
    // A line still being written has no newline yet.
    let complete = text.rfind('\n').map_or("", |end| &text[..end]);
    complete.lines().map(str::to_string).collect()
}

/// The newest line of runs.jsonl.
fn last_run(log: &Path) -> Option<serde_json::Value> {
    let len = std::fs::metadata(log).ok()?.len();
    log_lines(log, len.saturating_sub(LOG_WINDOW))
        .iter()
        .rev()
        .find_map(|l| serde_json::from_str(l).ok())
}

/// The first line runs.jsonl got after it was `offset` bytes long.
fn run_since(log: &Path, offset: u64) -> Option<serde_json::Value> {
    log_lines(log, offset)
        .iter()
        .find_map(|l| serde_json::from_str(l).ok())
}

fn uninstall(window: Option<gui::Sink>) -> Result<bool, String> {
    println!("nts-time {} uninstall", env!("CARGO_PKG_VERSION"));
    println!();
    let mut log = Log {
        window,
        ..Log::default()
    };
    let result = uninstall_steps(&mut log);
    if log.open {
        log.fail("failed");
    }
    println!();
    match &result {
        Ok(false) => log.say("nts-time is not installed on this PC; nothing was changed."),
        Ok(true) => {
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
        Err(e) => {
            let again = "Run it again from Settings > Apps once the problem is fixed.";
            log.say_in_window(
                &format!("Uninstall stopped: {e}\n{again}"),
                &format!("{} {again}", sentence(e)),
            );
        }
    }
    result
}

/// Returns false when there was nothing to uninstall.
fn uninstall_steps(log: &mut Log) -> Result<bool, String> {
    let p = Paths::new()?;
    let checker = Checker::default();

    // Check everything this reads or deletes before it changes anything. Any user can create
    // %ProgramData%\nts-time on a machine where nts-time was never installed, and the backup
    // in it decides which time server and service settings are written back below; it is
    // checked and read through one handle.
    checker.assert_trusted_item(&p.bin_dir, true)?;
    checker.assert_trusted_item(&p.exe, false)?;
    checker.assert_trusted_item(&p.data_dir, true)?;
    let backup = read_backup(&checker, &p)?;
    let had_task = task::exists()?;
    let had_entry = w32time::Key::open(UNINSTALL_KEY, false).is_ok();
    // An uninstall that already finished, run again (from the download, say), or one on a PC
    // where nts-time never ran: nothing of nts-time is left to undo.
    if backup.is_none() && !had_task && !had_entry && !p.exe.exists() {
        return Ok(false);
    }
    // Logging is optional here: an untrusted install.log is skipped, never written through.
    if p.data_dir.is_dir() && checker.assert_trusted_item(&p.install_log, false).is_ok() {
        log.file = crate::open_output(&p.install_log, false).ok();
        log.detail(&format!("nts-time {} uninstall", env!("CARGO_PKG_VERSION")));
    }

    // Without a backup, Windows' defaults are written only while Windows time sync is off.
    // Otherwise it is on already (an earlier uninstall got that far, or setup put it back),
    // and its settings are the user's own.
    let w32time_off = w32time::sync_is_off()?;
    let defaults_needed = backup.is_none() && w32time_off;
    // nts-time was the time source: its task on and Windows time sync off.
    let was_in_charge = quiesce_task(log)? && w32time_off;
    // Windows' time settings before nts-time's task goes: if they cannot be written back,
    // nts-time is turned on again, so the PC keeps a time source and uninstall can simply
    // be run again.
    log.begin("Restoring Windows time settings");
    if backup.is_none() && !defaults_needed {
        log.end("not needed; Windows time sync is already on");
    } else {
        match w32time::restore(backup.as_ref()) {
            Ok(summary) => {
                log.detail(&summary);
                if backup.is_some() {
                    let stamp = compact_timestamp(SystemTime::now());
                    let renamed = p
                        .data_dir
                        .join(format!("w32time-backup.restored-{stamp}.json"));
                    std::fs::rename(&p.backup, &renamed)
                        .map_err(|e| format!("{}: {e}", p.backup.display()))?;
                    log.end("done");
                } else {
                    log.end("no saved settings found, so Windows' defaults were set");
                }
            }
            Err(e) => {
                log.fail("failed");
                return Err(format!("{e}. {}", keep_nts_time(was_in_charge, log)));
            }
        }
    }

    if had_task {
        log.begin("Removing the scheduled task");
        task::delete()?;
        log.detail("removed task \\nts-time\\Sync");
        log.end("done");
    }

    log.begin("Removing nts-time from Settings > Apps");
    match w32time::Key::delete_tree(UNINSTALL_KEY) {
        Ok(()) => log.end("done"),
        Err(e) => log.warn(&format!("could not ({e})")),
    }

    // The settings are back; a service that will not start now (for example because the
    // backup says it was disabled) is reported, not treated as a failed uninstall.
    log.begin("Restarting Windows Time and syncing the clock");
    match w32time::restart_and_resync() {
        Ok(transcript) => {
            log.detail(&transcript);
            log.end("done")
        }
        Err(e) => log.warn(&format!("not done ({e}); the settings are restored")),
    }

    // The program last, and only the program, never the directory tree: anything else in
    // there (such as --slew-test results) is not ours to delete. A file that cannot be removed
    // is reported; time sync has already been handed back to Windows.
    log.begin("Removing the program");
    match remove_program(&p, log) {
        Ok(outcome) => log.end(&outcome),
        Err(e) => log.warn(&format!(
            "could not ({e}); delete {} by hand",
            p.bin_dir.display()
        )),
    }
    Ok(true)
}

/// After Windows' time settings could not be written back: if nts-time was the time source,
/// puts it back in charge (W32Time's sync off again, the task on), since the restore may
/// have stopped part-way. Returns a sentence for the user.
fn keep_nts_time(was_in_charge: bool, log: &mut Log) -> String {
    if !was_in_charge {
        return "Windows' time settings may be only partly restored".into();
    }
    match w32time::disable_windows_sync()
        .and_then(|()| task::set_enabled(task::FOLDER, task::NAME, true))
    {
        Ok(()) => "nts-time was left installed and keeps the clock in sync".into(),
        Err(e) => {
            log.detail(&format!("could not turn nts-time back on: {e}"));
            format!(
                "nts-time could not be turned back on either ({e}), so this PC may have no time sync"
            )
        }
    }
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
    fn window_text_reads_as_sentences() {
        assert_eq!(
            sentence("the scheduled task could not run nts-time"),
            "The scheduled task could not run nts-time."
        );
        assert_eq!(sentence("Done."), "Done.");
        assert_eq!(sentence(""), "");
        let run = |answered: &[bool], agree: usize| {
            serde_json::json!({
                "servers": answered.iter().map(|&a| serde_json::json!({
                    "best": if a { serde_json::json!({"offset": 0.0}) } else { serde_json::Value::Null }
                })).collect::<Vec<_>>(),
                "selection": { "truechimers": vec!["x"; agree] },
            })
        };
        assert_eq!(
            servers_summary(&run(&[true; 8], 8)).unwrap(),
            "8 of 8 agree"
        );
        assert_eq!(
            servers_summary(&run(&[true, true, true, false], 3)).unwrap(),
            "3 of 3 that answered agree (1 did not answer)"
        );
        assert_eq!(
            servers_summary(&run(&[false, false], 0)).unwrap(),
            "none answered"
        );
    }

    #[test]
    fn only_the_runs_log_lines_that_matter_are_read() {
        let path =
            std::env::temp_dir().join(format!("nts-time-runs-test-{}.jsonl", std::process::id()));
        let line = |n: u32| format!("{{\"n\":{n},\"pad\":\"{}\"}}\n", "x".repeat(200));
        let mut text = String::new();
        for n in 0..1000 {
            text.push_str(&line(n));
        }
        std::fs::write(&path, &text).unwrap();
        assert_eq!(last_run(&path).unwrap()["n"], 999);
        // What a new run appends, not an older line.
        let offset = text.len() as u64;
        assert!(run_since(&path, offset).is_none());
        let mut more = text.clone();
        more.push_str(&line(1000));
        // A line still being written does not count yet.
        more.push_str("{\"n\":10");
        std::fs::write(&path, &more).unwrap();
        assert_eq!(run_since(&path, offset).unwrap()["n"], 1000);
        assert_eq!(last_run(&path).unwrap()["n"], 1000);
        let _ = std::fs::remove_file(&path);
        assert!(last_run(&path).is_none());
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
