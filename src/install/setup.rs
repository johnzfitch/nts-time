//! `nts-time install`: the steps, in order, and what each failure puts back.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use super::acl::{self, Checker, wide};
use super::gui;
use super::log::Log;
use super::text::{
    check_failure, check_summary, compact_timestamp, corrected, describe_run, last_line, run_after,
    sentence, utc_task_boundary, utc_timestamp,
};
use super::{
    INTERVAL_VALUE, InstallOptions, Paths, REPOSITORY, UNINSTALL_HINT, UNINSTALL_KEY, fail_point,
    os, task, w32time,
};

pub(super) fn install(opts: &InstallOptions, window: Option<gui::Sink>) -> Result<(), String> {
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
            log.say(
                "nts-time is installed and keeps this PC's clock in step with the time servers.",
            );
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

/// The status window's Update: the options with the servers and interval the installed
/// task runs with, so an update does not put back the defaults. Those are checked as if
/// given on the command line; ones that are not fit stop setup. `None` when there is no
/// task to keep them from (a first install): then the options stay as they are.
fn kept_settings(opts: &InstallOptions) -> Result<Option<InstallOptions>, String> {
    let Some((servers, interval_minutes)) = task::installed_settings()? else {
        return Ok(None);
    };
    if let Some(s) = &servers {
        super::check_servers(s).map_err(|e| format!("the installed task's servers: {e}"))?;
    }
    Ok(Some(InstallOptions {
        servers,
        interval_minutes,
        ..opts.clone()
    }))
}

pub(super) fn install_inner(opts: &InstallOptions, log: &mut Log) -> Result<(), String> {
    let kept = if opts.keep_settings {
        kept_settings(opts)?
    } else {
        None
    };
    let from_task = kept.is_some();
    let opts = kept.as_ref().unwrap_or(opts);
    let p = Paths::new()?;
    let checker = Checker::default();
    let source =
        std::env::current_exe().map_err(|e| format!("cannot locate the executable: {e}"))?;
    let mut dry_args = vec![];
    if let Some(s) = &opts.servers {
        dry_args = vec!["--servers".to_string(), s.clone()];
    }
    let cfg = crate::parse_args(dry_args.clone())?;

    // Before anything else, the folders and the network included: a clock someone else is in
    // charge of is left alone.
    let (own, policy) = w32time::time_source()?;
    if let Err(e) =
        w32time::may_take_over(own.as_deref(), policy.as_deref(), opts.replace_domain_time)
    {
        log.begin("Checking what sets this PC's clock");
        log.fail("someone else manages it");
        return Err(e);
    }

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
    if from_task {
        log.detail(&format!(
            "keeping the installed settings: servers {}, every {} min",
            opts.servers.as_deref().unwrap_or("(the defaults)"),
            opts.interval_minutes
        ));
    }
    log.detail(&format!(
        "W32Time Type={} (Group Policy: {})",
        own.as_deref().unwrap_or("(none)"),
        policy.as_deref().unwrap_or("none")
    ));
    install_steps(opts, &p, &checker, &source, &cfg, log)
}

pub(super) fn install_steps(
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
pub(super) fn prepare_files(
    p: &Paths,
    checker: &Checker,
    source: &Path,
    log: &mut Log,
) -> Result<(), String> {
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
pub(super) fn read_backup(
    checker: &Checker,
    p: &Paths,
) -> Result<Option<w32time::Restore>, String> {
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
pub(super) fn save_backup(p: &Paths) -> Result<(), String> {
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
pub(super) fn register_task(opts: &InstallOptions, p: &Paths, log: &mut Log) -> Result<(), String> {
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
    // For the status window, which cannot read the task: it says a run is overdue by it.
    w32time::Key::open(UNINSTALL_KEY, true)?.set_dword(INTERVAL_VALUE, opts.interval_minutes)?;
    log.end("done");
    Ok(())
}

/// Turns off W32Time's sync and turns on the task that replaces it.
pub(super) fn switch_to_nts_time(log: &mut Log) -> Result<(), String> {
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
pub(super) fn first_sync(p: &Paths, checker: &Checker, log: &mut Log) -> Result<(), String> {
    log.begin_showing(
        "Running the first sync",
        "Running the first sync (this can take a few minutes)",
    );
    // Only what this run appends counts: earlier lines may be there from an earlier install,
    // and one from a run that set the clock back even "starts" after now. So the record is
    // the first line after the log's last line now (see `run_after`).
    let before = last_line(&p.log);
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
            let mut record = run_after(&p.log, before.as_deref());
            for _ in 0..10 {
                if record.is_some() || matches!(result, 0..=5) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
                record = run_after(&p.log, before.as_deref());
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
                // nts-time ran (its own exit codes, 0 to 5) but recorded nothing, or the scheduler
                // has not reported yet: not proof that the task cannot run.
                None if matches!(result, 0..=5) || task::is_scheduler_status(result) => {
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
pub(super) fn put_windows_sync_back(p: &Paths, checker: &Checker, log: &mut Log) -> String {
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
pub(super) fn quiesce_task(log: &mut Log) -> Result<bool, String> {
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

pub(super) fn wait_for_current_run(log: &mut Log) -> Result<(), String> {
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
    // The stopped run may have left a slew going: undo it, but only holding the clock lock,
    // as every run does (see `crate::clocklock`), or this could cancel the slew of a copy
    // run by hand meanwhile. Without a data folder there is no lock to take, and no run that
    // could hold one (each makes the folder first): reset then, without making the folder,
    // which an uninstall would otherwise leave behind.
    use crate::clocklock::{Acquired, WAIT, acquire_if_installed};
    match acquire_if_installed(WAIT) {
        Ok(Acquired::Busy) => log.warn(
            "stopped it; another nts-time run is changing the clock, so the clock rate is left to it",
        ),
        Ok(held) => {
            let reset = crate::clock::prepare();
            drop(held);
            match reset {
                Ok(()) => log.end("stopped it and reset the clock rate"),
                Err(e) => log.warn(&format!("stopped it; could not reset the clock rate ({e})")),
            }
        }
        Err(e) => log.warn(&format!("stopped it; could not reset the clock rate ({e})")),
    }
    Ok(())
}

/// Copies this program into place through a new file and a rename, so a failed copy never
/// leaves a half-written program for the SYSTEM task to run. The bytes come from the running
/// image itself (see `os::open_running_image`), never from whatever now has its name.
/// Reinstalling from the installed copy itself (to change options) keeps the file as it is.
pub(super) fn copy_program(source: &Path, target: &Path) -> Result<(), String> {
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

pub(super) fn write_uninstall_entry(p: &Paths, size: u64) -> Result<(), String> {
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
