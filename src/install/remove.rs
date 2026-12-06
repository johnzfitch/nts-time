//! `nts-time uninstall`: Windows' own time sync first, nts-time last.

use std::time::SystemTime;

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};

use super::acl::{self, Checker, wide};
use super::gui;
use super::log::Log;
use super::setup::{quiesce_task, read_backup};
use super::text::{compact_timestamp, sentence};
use super::{Paths, UNINSTALL_KEY, os, task, w32time};

pub(super) fn uninstall(window: Option<gui::Sink>) -> Result<bool, String> {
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
        Ok(None) => log.say("nts-time is not installed on this PC; nothing was changed."),
        Ok(Some(windows_time)) => {
            log.say(uninstalled(*windows_time));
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
    result.map(|done| done.is_some())
}

/// How Windows Time came back at the end of an uninstall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WindowsTime {
    /// Running, and it synced the clock.
    Syncs,
    /// Running, but `w32tm` could not make it sync just now (offline, say).
    Started,
    /// Not running.
    NotStarted,
}

/// The last word of an uninstall that went through, by how Windows Time came back.
fn uninstalled(windows_time: WindowsTime) -> &'static str {
    match windows_time {
        WindowsTime::Syncs => "nts-time is uninstalled. Windows keeps the clock in sync again.",
        WindowsTime::Started => {
            "nts-time is uninstalled and Windows Time is running again with its own settings, but it has not synced the clock yet (see above). Once the problem is fixed, run w32tm /resync as an administrator."
        }
        WindowsTime::NotStarted => {
            "nts-time is uninstalled and Windows' time settings are back, but Windows Time did not start, so nothing keeps the clock in sync yet. Start the Windows Time service, or restart the PC."
        }
    }
}

/// `None` when there was nothing to uninstall; otherwise how Windows Time came back.
pub(super) fn uninstall_steps(log: &mut Log) -> Result<Option<WindowsTime>, String> {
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
        return Ok(None);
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
    let windows_time = match w32time::restart() {
        Err(e) => {
            log.warn(&format!("did not start ({e}); the settings are restored"));
            WindowsTime::NotStarted
        }
        Ok(()) => match w32time::resync() {
            Ok(transcript) => {
                log.detail(&transcript);
                log.end("done");
                WindowsTime::Syncs
            }
            Err(e) => {
                log.warn(&format!("started, but did not sync ({e})"));
                WindowsTime::Started
            }
        },
    };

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
    Ok(Some(windows_time))
}

/// After Windows' time settings could not be written back: if nts-time was the time source,
/// puts it back in charge (W32Time's sync off again, the task on), since the restore may
/// have stopped part-way. Returns a sentence for the user.
pub(super) fn keep_nts_time(was_in_charge: bool, log: &mut Log) -> String {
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
pub(super) fn remove_program(p: &Paths, log: &mut Log) -> Result<String, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_word_says_whether_windows_syncs_the_clock_again() {
        assert!(uninstalled(WindowsTime::Syncs).contains("Windows keeps the clock in sync again"));
        // Codex's case: W32Time did not restart, so it must not say Windows syncs again.
        let not_started = uninstalled(WindowsTime::NotStarted);
        assert!(!not_started.contains("keeps the clock in sync again"));
        assert!(not_started.contains("did not start"));
        // Started, but w32tm /resync failed (offline): it did start, so not that either.
        let started = uninstalled(WindowsTime::Started);
        assert!(!started.contains("keeps the clock in sync again"));
        assert!(!started.contains("did not start"));
        assert!(started.contains("running again"));
    }
}
