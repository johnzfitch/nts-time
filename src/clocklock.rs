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
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    OPEN_ALWAYS,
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
    /// There is no data folder to hold the lock in (`acquire` only; see
    /// [`acquire_for_clock_change`]).
    NotInstalled,
    /// Another run held it for all of the wait.
    Busy,
}

pub(crate) fn acquire(dir: &Path, wait: Duration) -> Result<Acquired, String> {
    acquire_with(dir, wait, SDDL)
}

fn acquire_with(dir: &Path, wait: Duration, sddl: &str) -> Result<Acquired, String> {
    let path = dir.join(FILE_NAME);
    hold(&path, wait, sddl).map_err(|e| {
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

/// Opens `path` as a lock: created with `sddl` if it is not there, held open with no
/// sharing, and waited for up to `wait` while another process holds it. A missing folder is
/// `NotInstalled`; any other failure is the Windows error. Shared by the clock lock and the
/// run log's lock (`runlog::lock`).
pub(crate) fn hold(path: &Path, wait: Duration, sddl: &str) -> std::io::Result<Acquired> {
    let name = wide(path);
    let descriptor = Descriptor::from_sddl(sddl).map_err(std::io::Error::other)?;
    let attributes = descriptor.attributes();
    let deadline = Instant::now() + wait;
    loop {
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ,
                0,
                &attributes,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(Acquired::Held(ClockLock(handle)));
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
    let paths = crate::install::Paths::new()
        .map_err(|e| format!("cannot find nts-time's data folder for {FILE_NAME}: {e}"))?;
    let dir = &paths.data_dir;
    if !dir.exists() {
        // Unelevated, creating it would leave a folder owned by the user, which setup then
        // refuses; changing the clock needs elevation anyway.
        if !crate::install::os::is_elevated() {
            return Err(NEEDS_ADMIN.into());
        }
        crate::install::acl::Checker::default()
            .initialize_protected_directory(dir)
            .map_err(|e| format!("cannot create {} for {FILE_NAME}: {e}", dir.display()))?;
    }
    match acquire(dir, wait)? {
        Acquired::NotInstalled => Err(format!(
            "{} disappeared before {FILE_NAME} could be created in it",
            dir.display()
        )),
        held_or_busy => Ok(held_or_busy),
    }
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
