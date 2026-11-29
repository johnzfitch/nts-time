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

/// Install and uninstall output: printed, and appended to %ProgramData%\nts-time\install.log
/// once that directory is known to be protected.
struct Log {
    file: Option<std::fs::File>,
}

impl Log {
    fn line(&mut self, text: &str) {
        println!("{text}");
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{} {text}", utc_timestamp(SystemTime::now()));
        }
    }
    fn warn(&mut self, text: &str) {
        self.line(&format!("warning: {text}"));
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
        println!("{verb} needs administrator rights; asking Windows for approval...");
        return match os::relaunch_elevated(args) {
            Ok(code) => {
                if code == 0 {
                    println!("{verb} finished.");
                } else {
                    eprintln!(
                        "{verb} failed (exit code {code}); details are in the window it opened and in %ProgramData%\\nts-time\\install.log"
                    );
                }
                code
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    let result = match opts {
        Some(o) => install(&o),
        None => uninstall(),
    };
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    os::pause_if_own_console();
    code
}

/// Double-clicked in Explorer: show what a run would do, then offer to install.
pub fn interactive() -> i32 {
    println!(
        "nts-time {}: checking the time against NTS servers (changes nothing)...",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    let cfg = crate::parse_args(Vec::<String>::new()).expect("default configuration is valid");
    let code = crate::run_and_report(&cfg);
    println!();
    let installed =
        Paths::new().map(|p| p.exe.exists()).unwrap_or(false) || task::exists().unwrap_or(false);
    let result = if installed {
        println!("nts-time is installed and keeps the clock in sync every few minutes.");
        println!("To remove it: Settings > Apps > Installed apps > nts-time > Uninstall.");
        0
    } else if code != 0 {
        println!(
            "The servers did not give a usable answer (exit code {code}), so installing is not offered now."
        );
        code
    } else {
        println!("Installing replaces Windows' own (unauthenticated) time sync with nts-time:");
        println!(
            "  - copies nts-time.exe to Program Files and runs it as SYSTEM at boot and every 15 minutes"
        );
        println!(
            "  - turns off W32Time's NTP sync and Secure Time Seeding (saved, and restored on uninstall)"
        );
        println!("  - adds nts-time to Settings > Apps, where it can be uninstalled");
        if os::confirm("Install nts-time now?") {
            let args = vec!["install".to_string()];
            if os::is_elevated() {
                match install(&InstallOptions {
                    servers: None,
                    interval_minutes: 15,
                }) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("error: {e}");
                        1
                    }
                }
            } else {
                match os::relaunch_elevated(&args) {
                    Ok(0) => {
                        println!("Installed.");
                        0
                    }
                    Ok(c) => {
                        eprintln!(
                            "Install failed (exit code {c}); see %ProgramData%\\nts-time\\install.log"
                        );
                        c
                    }
                    Err(e) => {
                        eprintln!("error: {e}");
                        1
                    }
                }
            }
        } else {
            println!("Nothing was installed.");
            0
        }
    };
    os::pause_if_own_console();
    result
}

fn install(opts: &InstallOptions) -> Result<(), String> {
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
    let mut log = Log {
        file: Some(
            crate::open_output(&p.install_log, false)
                .map_err(|e| format!("{}: {e}", p.install_log.display()))?,
        ),
    };
    log.line(&format!(
        "nts-time {} install from {}",
        env!("CARGO_PKG_VERSION"),
        source.display()
    ));
    let result = install_steps(opts, &p, &source, &cfg, &mut log);
    if let Err(e) = &result {
        log.line(&format!("error: {e}"));
    }
    result
}

fn install_steps(
    opts: &InstallOptions,
    p: &Paths,
    source: &Path,
    cfg: &crate::Config,
    log: &mut Log,
) -> Result<(), String> {
    // Check the servers are reachable and agree before changing anything else.
    log.line("checking NTS servers (no clock change)...");
    let code = crate::run_and_report(cfg);
    if code != 0 {
        return Err(format!(
            "nts-time dry run failed with exit code {code}; Windows time settings were not changed"
        ));
    }

    if task::state()? == Some(task::RUNNING) {
        task::stop()?;
    }
    copy_program(source, &p.exe)?;
    let size = std::fs::metadata(&p.exe).map(|m| m.len()).unwrap_or(0);
    log.line(&format!("installed {} ({} bytes)", p.exe.display(), size));

    // Save the original W32Time settings once, so a reinstall never overwrites the real originals.
    if p.backup.exists() {
        log.line(&format!("keeping existing backup {}", p.backup.display()));
    } else {
        let backup = w32time::capture(utc_timestamp(SystemTime::now()))?;
        let json = serde_json::to_string_pretty(&backup).expect("serialize backup");
        let mut f = crate::open_output(&p.backup, true)
            .map_err(|e| format!("{}: {e}", p.backup.display()))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("{}: {e}", p.backup.display()))?;
        log.line(&format!("saved W32Time settings to {}", p.backup.display()));
    }

    w32time::disable_windows_sync()?;
    log.line("W32Time: Type=NoSync, Secure Time Seeding off, Time Synchronization tasks disabled");

    let mut arguments = format!("--apply --log {}", os::quote_arg(&p.log.to_string_lossy()));
    if let Some(s) = &opts.servers {
        arguments.push_str(&format!(" --servers \"{s}\""));
    }
    let start = utc_task_boundary(SystemTime::now() + Duration::from_secs(60));
    task::register(&task::definition(
        &p.exe.to_string_lossy(),
        &arguments,
        opts.interval_minutes,
        &start,
    ))?;
    log.line(&format!(
        "registered task {}\\{} (every {} min and at boot)",
        task::FOLDER,
        task::NAME,
        opts.interval_minutes
    ));

    write_uninstall_entry(p, size)?;
    log.line("added nts-time to Settings > Apps");

    // First real run now, and show its result.
    let result = task::run_and_wait(Duration::from_secs(6 * 60))?;
    log.line(&format!("first run: LastTaskResult={result}"));
    if let Some((action, reason)) = last_run(&p.log) {
        log.line(&format!("action: {action}"));
        log.line(&format!("selection: {reason}"));
    }
    Ok(())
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

/// Action and selection reason of the newest line in runs.jsonl.
fn last_run(log: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(log).ok()?;
    let v: serde_json::Value = serde_json::from_str(text.lines().last()?).ok()?;
    Some((
        v["action"].as_str()?.to_string(),
        v["selection"]["reason"].as_str()?.to_string(),
    ))
}

fn uninstall() -> Result<(), String> {
    let p = Paths::new()?;
    let checker = Checker::default();
    let mut log = Log { file: None };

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

    if task::exists()? {
        // A run that is slewing holds the clock rate off nominal until it finishes (at most
        // five minutes), so let it finish instead of killing it; stop it only as a last resort.
        let deadline = std::time::Instant::now() + Duration::from_secs(6 * 60);
        while task::state()? == Some(task::RUNNING) && std::time::Instant::now() < deadline {
            log.line("waiting for the running sync to finish...");
            std::thread::sleep(Duration::from_secs(5));
        }
        if task::state()? == Some(task::RUNNING) {
            task::stop()?;
        }
        task::delete()?;
        log.line("removed task \\nts-time\\Sync");
    }

    // W32Time first: if restoring fails, the program and its Settings > Apps entry are still
    // there, so the uninstall can simply be run again.
    let summary = w32time::restore(restore.as_ref())?;
    if restore.is_some() {
        let stamp = compact_timestamp(SystemTime::now());
        let renamed = p
            .data_dir
            .join(format!("w32time-backup.restored-{stamp}.json"));
        std::fs::rename(&p.backup, &renamed).map_err(|e| format!("{}: {e}", p.backup.display()))?;
    }
    log.line(&summary);
    if let Err(e) = w32time::Key::delete_tree(UNINSTALL_KEY) {
        log.warn(&e);
    }
    // The settings are back; a service that will not start now (for example because the
    // backup says it was disabled) is reported, not treated as a failed uninstall.
    match w32time::restart_and_resync() {
        Ok(()) => log.line("W32Time restarted and resynchronised"),
        Err(e) => log.warn(&format!("W32Time settings restored, but {e}")),
    }

    // The program last, and only the program, never the directory tree: anything else in
    // there (such as --slew-test results) is not ours to delete. A file that cannot be removed
    // is reported; time sync has already been handed back to Windows.
    if let Err(e) = remove_program(&p, &mut log) {
        log.warn(&format!(
            "could not remove the program from {} ({e}); delete it by hand",
            p.bin_dir.display()
        ));
    }
    Ok(())
}

fn remove_program(p: &Paths, log: &mut Log) -> Result<(), String> {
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
        log.line(&format!("removed {}", p.exe.display()));
    }
    if !p.bin_dir.exists() {
        return Ok(());
    }
    let others: Vec<_> = std::fs::read_dir(&p.bin_dir)
        .map_err(|e| format!("{}: {e}", p.bin_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|path| pending.as_deref() != Some(path.as_path()))
        .collect();
    if !others.is_empty() {
        log.line(&format!(
            "kept {} because it still holds other files",
            p.bin_dir.display()
        ));
    } else if pending.is_some() {
        // Removed at reboot only if it is empty then, so a reinstall in between is safe.
        let name = wide(&p.bin_dir);
        unsafe { MoveFileExW(name.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
        log.line(&format!("{} goes at the next restart", p.bin_dir.display()));
    } else {
        std::fs::remove_dir(&p.bin_dir).map_err(|e| format!("{}: {e}", p.bin_dir.display()))?;
    }
    Ok(())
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
