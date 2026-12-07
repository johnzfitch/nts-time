//! One writer to the clock at a time. The scheduled task cannot start a second copy of
//! itself, but `nts-time --apply` or `--slew-test` from a prompt could otherwise measure or
//! slew while the task is in the middle of its own slew, and `clock::prepare` would cancel
//! that slew outright.
//!
//! The lock is a file in nts-time's data folder held open with no sharing. Not a named
//! mutex: any account can create one in the `Global\` namespace first and keep it. The data
//! folder is writable by SYSTEM and Administrators only, and the file is created readable by
//! them only, so a standard account can neither create it nor hold a handle that would block
//! the exclusive open.

use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
    ERROR_SHARING_VIOLATION, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, GetFileInformationByHandle, OPEN_ALWAYS,
};

use crate::install::acl::{Descriptor, wide};

pub(crate) const FILE_NAME: &str = "clock.lock";

/// SYSTEM and Administrators only, not inherited from the folder. The owner is whoever
/// creates it: SYSTEM or an elevated administrator.
const SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// How long a run waits for another to finish changing the clock. A slew lasts at most five
/// minutes; past this the run is skipped and the next scheduled one tries again.
pub(crate) const WAIT: Duration = Duration::from_secs(60);

/// Held while this process may change the clock; released on drop.
pub(crate) struct ClockLock(HANDLE);

impl Drop for ClockLock {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) enum Acquired {
    // Never read: held for its Drop.
    Held(#[allow(dead_code)] ClockLock),
    /// There is no data folder to hold the lock in (`acquire` and [`acquire_if_installed`];
    /// [`acquire_for_clock_change`] makes it instead).
    NotInstalled,
    /// Another run held it for all of the wait.
    Busy,
}

pub(crate) fn acquire(dir: &Path, wait: Duration) -> Result<Acquired, String> {
    acquire_with(dir, wait, SDDL)
}

fn acquire_with(dir: &Path, wait: Duration, sddl: &str) -> Result<Acquired, String> {
    let path = dir.join(FILE_NAME);
    hold(&path, wait, Some(sddl)).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            format!(
                "{NEEDS_ADMIN} ({} is for administrators only)",
                path.display()
            )
        } else {
            format!("{}: {e}", path.display())
        }
    })
}

/// Opens `path` as a lock: created with `sddl` if it is not there (`None`: inheriting its
/// folder's permissions), held open with no sharing, and waited for up to `wait` while another process holds it. A missing folder is
/// `NotInstalled`; any other failure is the Windows error. Shared by the clock lock and the
/// run log's lock (`runlog::lock`).
pub(crate) fn hold(path: &Path, wait: Duration, sddl: Option<&str>) -> std::io::Result<Acquired> {
    let name = wide(path);
    let descriptor = sddl
        .map(Descriptor::from_sddl)
        .transpose()
        .map_err(std::io::Error::other)?;
    let attributes = descriptor.as_ref().map(Descriptor::attributes);
    let attributes = attributes
        .as_ref()
        .map_or(std::ptr::null(), |a| a as *const _);
    let deadline = Instant::now() + wait;
    loop {
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ,
                0,
                attributes,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let held = ClockLock(handle);
            // Opened without following a link, so a link planted as the lock file would be
            // held in its place: refuse it instead, as every other file nts-time opens does.
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe { GetFileInformationByHandle(held.0, &mut info) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to use a link (reparse point) as a lock",
                ));
            }
            return Ok(Acquired::Held(held));
        }
        match unsafe { GetLastError() } {
            ERROR_PATH_NOT_FOUND | ERROR_FILE_NOT_FOUND => return Ok(Acquired::NotInstalled),
            ERROR_SHARING_VIOLATION if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            ERROR_SHARING_VIOLATION => return Ok(Acquired::Busy),
            e => return Err(std::io::Error::from_raw_os_error(e as i32)),
        }
    }
}

/// The lock in nts-time's data folder, for a run that is about to change the clock: held,
/// or `Busy`, never `NotInstalled`. A copy run by hand on a PC where nts-time was never
/// installed must still keep out of the way of another such copy, so a missing data folder
/// is created first, exactly as setup creates it (and as it stays after an uninstall).
/// Without a lock the run does not go ahead.
pub(crate) fn acquire_for_clock_change(wait: Duration) -> Result<Acquired, String> {
    acquire_in_data_folder(wait, true)
}

/// As [`acquire_for_clock_change`], for setup and uninstall: a missing data folder is left
/// missing (`NotInstalled`), never made only to hold a lock in. No run of nts-time can be
/// changing the clock then, as every one makes the folder first.
pub(crate) fn acquire_if_installed(wait: Duration) -> Result<Acquired, String> {
    acquire_in_data_folder(wait, false)
}

fn acquire_in_data_folder(wait: Duration, create: bool) -> Result<Acquired, String> {
    // Changing the clock needs elevation, and so does everything below: unelevated, creating
    // the folder would leave one owned by the user, which setup then refuses, and an
    // installed lock file is for administrators only, so even checking it would end in a
    // bare "Access is denied". Said first, as what it is.
    if !crate::install::os::is_elevated() {
        return Err(NEEDS_ADMIN.into());
    }
    let paths = crate::install::Paths::new()
        .map_err(|e| format!("cannot find nts-time's data folder for {FILE_NAME}: {e}"))?;
    let dir = &paths.data_dir;
    let checker = crate::install::acl::Checker::default();
    // Missing means nothing at all there: a link (a junction to nowhere, say) is something,
    // and is checked, and refused, below.
    let missing = matches!(
        std::fs::symlink_metadata(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if missing {
        if !create {
            return Ok(Acquired::NotInstalled);
        }
        // Another copy starting at the same moment may create it first: then it is checked
        // below like any folder that was already there.
        if let Err(e) = checker.initialize_protected_directory(dir)
            && !dir.is_dir()
        {
            return Err(format!(
                "cannot create {} for {FILE_NAME}: {e}",
                dir.display()
            ));
        }
    }
    acquire_trusted(dir, wait, &checker)
}

/// `acquire` in a folder that must be trusted first, and its lock file too (see below).
fn acquire_trusted(
    dir: &Path,
    wait: Duration,
    checker: &crate::install::acl::Checker,
) -> Result<Acquired, String> {
    // Never adopt a folder or a lock file someone else could have made. Before nts-time is
    // installed any user can create %ProgramData%\nts-time, as a folder of their own or a
    // junction to somewhere else, and plant a lock file in it to hold open or swap. Setup
    // refuses those, and so does this: no link on the way, owned by SYSTEM or
    // Administrators, writable by nobody else. (Checking reads the security only, which a
    // run holding the lock does not prevent.)
    // And a lock file that others may open at all is not one either: holding it open, even
    // for reading only, would keep every run out. Checked by path before opening it, so such
    // a file is reported as what it is, never as a run that is always busy.
    let lock = dir.join(FILE_NAME);
    checker
        .assert_trusted_item(dir, true)
        .and_then(|()| checker.assert_trusted_item(&lock, false))
        .and_then(|()| match crate::install::acl::security_of(&lock)? {
            Some(info) => only_trusted_may_open(&info, &checker.trusted),
            None => Ok(()),
        })
        .map_err(|e| format!("not using {}: {e}", lock.display()))?;
    match acquire(dir, wait)? {
        Acquired::NotInstalled => Err(format!(
            "{} disappeared before {FILE_NAME} could be created in it",
            dir.display()
        )),
        held_or_busy => Ok(held_or_busy),
    }
}

/// Whether a lock file's DACL lets only trusted accounts open it, in any way. Allow entries
/// for anyone else, or of kinds whose account cannot be read, or no DACL at all, are refused;
/// deny entries narrow access and are fine.
fn only_trusted_may_open(
    info: &crate::install::acl::SecurityInfo,
    trusted: &[String],
) -> Result<(), String> {
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    let Some(dacl) = &info.dacl else {
        return Err("it has no access list, so anyone may open it".into());
    };
    for ace in dacl {
        if ace.kind == ACCESS_DENIED_ACE_TYPE {
            continue;
        }
        match &ace.sid {
            Some(sid) if trusted.iter().any(|t| t == sid) => {}
            Some(sid) => return Err(format!("{sid} may open it; delete it so it is made again")),
            None => return Err("it has an access entry nts-time cannot check".into()),
        }
    }
    Ok(())
}

const NEEDS_ADMIN: &str = "changing the clock needs an administrator prompt";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_is_for_system_and_administrators_only() {
        // The owner is left to whoever creates it; one is needed to read the rest back.
        let info = Descriptor::from_sddl(&format!("O:SY{SDDL}"))
            .unwrap()
            .info()
            .unwrap();
        assert!(info.dacl_protected);
        let sids: Vec<String> = info
            .dacl
            .unwrap()
            .into_iter()
            .filter_map(|a| a.sid)
            .collect();
        assert_eq!(sids, ["S-1-5-18", "S-1-5-32-544"]);
    }

    #[test]
    fn a_folder_or_lock_file_someone_else_made_is_not_used() {
        // A temp folder: owned by this user, or writable by it when the test runs elevated,
        // as one a standard user made before nts-time was installed would be.
        let dir = std::env::temp_dir().join(format!("nts-time-untrusted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let checker = crate::install::acl::Checker::default();
        let error = acquire_trusted(&dir, Duration::ZERO, &checker)
            .err()
            .expect("used a folder another user could have made");
        assert!(
            error.contains("not using ") && error.contains("clock.lock"),
            "{error}"
        );
        assert!(!dir.join(FILE_NAME).exists(), "created a lock in it anyway");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lock_file_others_may_open_at_all_is_refused() {
        let trusted = crate::install::acl::Checker::default().trusted;
        let check = |sddl: &str| {
            let info = Descriptor::from_sddl(sddl).unwrap().info().unwrap();
            only_trusted_may_open(&info, &trusted)
        };
        assert!(check(&format!("O:SY{SDDL}")).is_ok());
        // Codex's case: Users may read it, so any of them could hold it open.
        let error = check("O:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)").unwrap_err();
        assert!(error.contains("S-1-5-32-545"), "{error}");
        assert!(check("O:SYD:P(A;;FA;;;SY)(A;;GR;;;WD)").is_err());
        assert!(check("O:SYD:P(A;;FA;;;SY)(A;;FA;;;OW)").is_err());
        assert!(check("O:SYD:P(D;;FA;;;BU)(A;;FA;;;SY)").is_ok());
        assert!(check("O:SY").is_err(), "a NULL DACL lets anyone open it");
    }

    #[test]
    fn a_link_planted_as_the_lock_file_is_refused() {
        let dir = std::env::temp_dir().join(format!("nts-time-lock-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("elsewhere");
        std::fs::write(&target, b"").unwrap();
        let link = dir.join(FILE_NAME);
        // Symbolic links need elevation or Developer Mode; CI has both.
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            eprintln!("skipped: cannot create a symbolic link here");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        const SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)";
        let error = hold(&link, Duration::ZERO, Some(SDDL))
            .err()
            .expect("held a link as the lock");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_one_holder_at_a_time() {
        // Tests may run unelevated: the owner gets access too, or the second open would be
        // refused for access rather than for sharing.
        const SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)";
        let acquire = |dir: &Path, wait| acquire_with(dir, wait, SDDL);
        let dir = std::env::temp_dir().join(format!("nts-time-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = acquire(&dir, Duration::ZERO).unwrap();
        assert!(matches!(first, Acquired::Held(_)));
        // A second holder waits, then gives up.
        let started = Instant::now();
        assert!(matches!(
            acquire(&dir, Duration::from_millis(600)).unwrap(),
            Acquired::Busy
        ));
        assert!(started.elapsed() >= Duration::from_millis(500));
        // While it is held, setup's checks of the data folder can still read its security
        // (they open with READ_CONTROL only, which sharing does not govern): an update or
        // uninstall during a scheduled run is not stopped by it. Created with exactly the
        // descriptor asked for, nothing inherited from the folder.
        let info = crate::install::acl::security_of(&dir.join(FILE_NAME))
            .unwrap()
            .unwrap();
        assert!(info.dacl_protected);
        assert_eq!(info.dacl.unwrap().len(), 3);
        drop(first);
        let again = acquire(&dir, Duration::ZERO).unwrap();
        assert!(matches!(again, Acquired::Held(_)));
        drop(again);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(matches!(
            acquire(&dir, Duration::ZERO).unwrap(),
            Acquired::NotInstalled
        ));
    }
}
