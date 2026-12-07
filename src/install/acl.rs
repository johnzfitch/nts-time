//! Path and permission checks for the installer (first written as a port of 0.1.0's
//! `install-security.ps1`).
//!
//! Everything the installer writes into is run by a SYSTEM task, so a directory or file that
//! another account could already write to (or that redirects through a junction or symbolic
//! link) must be refused before anything is installed there. The checks fail closed: an
//! access rule this code does not understand counts as a refusal.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FALSE, GENERIC_READ, GetLastError,
    HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
    GetSecurityDescriptorOwner, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileAttributesW,
    GetFileInformationByHandle, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    WRITE_OWNER,
};

/// SYSTEM, Administrators, and Windows TrustedInstaller. Program Files normally inherits a
/// full-control rule for TrustedInstaller, so existing items may carry it.
pub const TRUSTED_SIDS: &[&str] = &[
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// Owner Administrators; SYSTEM and Administrators full control; Users read and execute;
/// nothing inherited from the parent.
pub const PROTECTED_DIR_SDDL: &str =
    "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)";

/// Any of these in an allow rule for an untrusted principal makes an item untrusted:
/// FileSystemRights Write (0x116), Delete, DeleteSubdirectoriesAndFiles, ChangePermissions,
/// TakeOwnership, and GENERIC_ALL / GENERIC_WRITE. Values match .NET's FileSystemRights.
pub const WRITE_RIGHTS: u32 =
    0x116 | 0x1_0000 | 0x40 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;

/// Deepest directory nesting the tree walk accepts below an installation directory.
const MAX_DEPTH: usize = 8;

const ACCESS_ALLOWED: u8 = 0;
const ACCESS_DENIED: u8 = 1;
const ACCESS_DENIED_OBJECT: u8 = 6;
const ACCESS_ALLOWED_CALLBACK: u8 = 9;
const ACCESS_DENIED_CALLBACK: u8 = 10;
const ACCESS_DENIED_CALLBACK_OBJECT: u8 = 12;

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

fn win_error(what: &str, path: &Path, code: u32) -> String {
    format!(
        "{what} failed for {}: {}",
        path.display(),
        std::io::Error::from_raw_os_error(code as i32)
    )
}

/// One access control entry, as far as the trust decision needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    pub kind: u8,
    pub flags: u8,
    pub mask: u32,
    /// Present for the plain and callback allow/deny types, whose SID follows the mask.
    pub sid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityInfo {
    pub owner: String,
    /// `None` is a NULL DACL, which grants everyone everything.
    pub dacl: Option<Vec<Ace>>,
    pub dacl_protected: bool,
}

/// The trust decision for one existing item. Pure, so it can be tested on descriptors built
/// from SDDL without touching the file system.
pub fn evaluate(path: &Path, info: &SecurityInfo, trusted: &[String]) -> Result<(), String> {
    let is_trusted = |sid: &str| trusted.iter().any(|t| t == sid);
    let Some(dacl) = &info.dacl else {
        return Err(format!(
            "Refusing installation item with a null DACL: {}",
            path.display()
        ));
    };
    if !is_trusted(&info.owner) {
        return Err(format!(
            "Refusing installation item owned by an untrusted principal: {} ({})",
            path.display(),
            info.owner
        ));
    }
    // Changing a DACL cannot revoke an already-open writable handle. Refuse insecure
    // existing objects instead of trusting a permission repair to make their content safe.
    for ace in dacl {
        if ace.flags & INHERIT_ONLY_ACE as u8 != 0 {
            continue; // applies only to children, which are checked on their own
        }
        match ace.kind {
            ACCESS_DENIED
            | ACCESS_DENIED_OBJECT
            | ACCESS_DENIED_CALLBACK
            | ACCESS_DENIED_CALLBACK_OBJECT => continue,
            ACCESS_ALLOWED | ACCESS_ALLOWED_CALLBACK => {
                let sid = ace.sid.as_deref().unwrap_or("");
                if ace.mask & WRITE_RIGHTS != 0 && !is_trusted(sid) {
                    return Err(format!(
                        "Refusing installation item writable by an untrusted principal: {}",
                        path.display()
                    ));
                }
            }
            other => {
                return Err(format!(
                    "Refusing installation item with an unsupported access rule (type {other}): {}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Owner, DACL and protection flag from a security descriptor this process holds.
///
/// # Safety
/// `sd` must point at a valid security descriptor for the duration of the call.
unsafe fn describe(sd: PSECURITY_DESCRIPTOR) -> Result<SecurityInfo, String> {
    unsafe {
        let mut owner: PSID = std::ptr::null_mut();
        let mut defaulted = FALSE;
        if GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) == FALSE || owner.is_null() {
            return Err("security descriptor has no owner".into());
        }
        let mut present = FALSE;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == FALSE {
            return Err("cannot read the DACL".into());
        }
        let mut control = 0u16;
        let mut revision = 0u32;
        if GetSecurityDescriptorControl(sd, &mut control, &mut revision) == FALSE {
            return Err("cannot read the security descriptor control flags".into());
        }
        let dacl = if present == FALSE || dacl.is_null() {
            None
        } else {
            Some(read_acl(dacl)?)
        };
        Ok(SecurityInfo {
            owner: sid_string(owner)?,
            dacl,
            dacl_protected: control & SE_DACL_PROTECTED != 0,
        })
    }
}

/// # Safety
/// `acl` must point at a valid ACL.
unsafe fn read_acl(acl: *const ACL) -> Result<Vec<Ace>, String> {
    unsafe {
        let mut size: ACL_SIZE_INFORMATION = std::mem::zeroed();
        if GetAclInformation(
            acl,
            (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        ) == FALSE
        {
            return Err("cannot read the DACL size".into());
        }
        let mut aces = Vec::with_capacity(size.AceCount as usize);
        for i in 0..size.AceCount {
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            if GetAce(acl, i, &mut raw) == FALSE {
                return Err(format!("cannot read access rule {i}"));
            }
            let header = &*(raw as *const ACE_HEADER);
            // ACCESS_ALLOWED_ACE and its deny/callback siblings: header, mask, then the SID.
            let mask = *(raw as *const u8).add(4).cast::<u32>();
            let sid = match header.AceType {
                ACCESS_ALLOWED
                | ACCESS_DENIED
                | ACCESS_ALLOWED_CALLBACK
                | ACCESS_DENIED_CALLBACK => Some(sid_string((raw as *mut u8).add(8).cast())?),
                _ => None,
            };
            aces.push(Ace {
                kind: header.AceType,
                flags: header.AceFlags,
                mask,
                sid,
            });
        }
        Ok(aces)
    }
}

/// # Safety
/// `sid` must point at a valid SID.
unsafe fn sid_string(sid: PSID) -> Result<String, String> {
    unsafe {
        let mut text: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == FALSE {
            return Err("cannot convert a SID to text".into());
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(s)
    }
}

/// A security descriptor parsed from SDDL, freed on drop.
pub struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    pub fn from_sddl(sddl: &str) -> Result<Self, String> {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let text = wide(sddl);
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == FALSE {
            return Err(format!(
                "invalid security descriptor {sddl:?}: error {}",
                unsafe { GetLastError() }
            ));
        }
        Ok(Descriptor(sd))
    }

    #[cfg(test)]
    pub fn info(&self) -> Result<SecurityInfo, String> {
        unsafe { describe(self.0) }
    }

    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: FALSE,
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
impl Handle {
    fn into_file(self) -> std::fs::File {
        use std::os::windows::io::FromRawHandle;
        let h = self.0;
        std::mem::forget(self);
        unsafe { std::fs::File::from_raw_handle(h) }
    }
}

fn not_found(code: u32) -> bool {
    code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND
}

/// What an existing item is, read from one handle opened without following a reparse point.
struct Item {
    attributes: u32,
    size: u64,
    security: SecurityInfo,
}

fn open_item(path: &Path) -> Result<Option<Item>, String> {
    Ok(open_handle(
        path,
        READ_CONTROL,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )?
    .map(|(_, item)| item))
}

/// Opens an existing item without following a reparse point and reads what it is from that
/// handle. Leaving FILE_SHARE_DELETE out of `share` keeps it from being renamed, replaced or
/// deleted while the handle is open; leaving FILE_SHARE_WRITE out keeps it from being written.
fn open_handle(
    path: &Path,
    access: u32,
    share: FILE_SHARE_MODE,
) -> Result<Option<(Handle, Item)>, String> {
    let name = wide(path);
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access | READ_CONTROL,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() };
        if not_found(code) {
            return Ok(None);
        }
        return Err(win_error("open", path, code));
    }
    let handle = Handle(handle);
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == FALSE {
        return Err(win_error("GetFileInformationByHandle", path, unsafe {
            GetLastError()
        }));
    }
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let code = unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if code != 0 {
        return Err(win_error("GetSecurityInfo", path, code));
    }
    let security = unsafe { describe(sd) };
    unsafe { LocalFree(sd) };
    let item = Item {
        attributes: info.dwFileAttributes,
        size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        security: security.map_err(|e| format!("{}: {e}", path.display()))?,
    };
    Ok(Some((handle, item)))
}

/// The installer's view of the file system: the same checks with a configurable trust list,
/// so tests can trust the current user for directories they create under %TEMP%.
pub struct Checker {
    pub trusted: Vec<String>,
}

impl Default for Checker {
    fn default() -> Self {
        Checker {
            trusted: TRUSTED_SIDS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl Checker {
    /// Refuses a path if it or any existing ancestor is a reparse point (junction, symbolic
    /// link, mount point). Missing components are fine: they will be created later.
    pub fn assert_no_reparse_point(&self, path: &Path) -> Result<(), String> {
        let full = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for part in full.ancestors() {
            let name = wide(part);
            let attributes = unsafe { GetFileAttributesW(name.as_ptr()) };
            if attributes == INVALID_FILE_ATTRIBUTES {
                let code = unsafe { GetLastError() };
                if not_found(code) {
                    continue;
                }
                return Err(win_error("GetFileAttributes", part, code));
            }
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(format!(
                    "Refusing reparse point in installation path: {}",
                    part.display()
                ));
            }
        }
        Ok(())
    }

    /// One file or directory: no reparse point on the way, the expected kind, a trusted
    /// owner, and no untrusted principal allowed to write. A missing item passes.
    pub fn assert_trusted_item(&self, path: &Path, directory: bool) -> Result<(), String> {
        self.assert_no_reparse_point(path)?;
        let Some(item) = open_item(path)? else {
            return Ok(());
        };
        self.check(path, &item, directory)
    }

    /// The decision for an item already opened: not a reparse point, the expected kind, a
    /// trusted owner and no untrusted writer.
    fn check(&self, path: &Path, item: &Item, directory: bool) -> Result<(), String> {
        if item.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "Refusing reparse point in installation path: {}",
                path.display()
            ));
        }
        if (item.attributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory {
            return Err(format!(
                "Unexpected file/directory at installation path: {}",
                path.display()
            ));
        }
        evaluate(path, &item.security, &self.trusted)
    }

    /// A directory and everything already in it. Resetting the directory's DACL does not make
    /// a previously writable child trustworthy, whatever its name: a planted DLL beside a
    /// program that runs as SYSTEM matters as much as the program file itself.
    pub fn assert_trusted_tree(&self, path: &Path) -> Result<(), String> {
        self.tree(path, 0)
    }

    fn tree(&self, path: &Path, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "Refusing unexpectedly deep installation directory: {}",
                path.display()
            ));
        }
        self.assert_trusted_item(path, true)?;
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", path.display()))?;
            let child = entry.path();
            // From the directory listing, so a junction is seen as itself and never followed.
            let attributes = entry
                .metadata()
                .map_err(|e| format!("{}: {e}", child.display()))?
                .file_attributes();
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(format!(
                    "Refusing reparse point in installation path: {}",
                    child.display()
                ));
            }
            if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                self.tree(&child, depth + 1)?;
            } else {
                self.assert_trusted_item(&child, false)?;
            }
        }
        Ok(())
    }

    /// Creates the directory with the protected DACL, or replaces the DACL and owner of an
    /// existing one, then checks the whole tree again. An existing directory is checked and
    /// changed through one handle that keeps it from being renamed or replaced meanwhile, so
    /// the security that is replaced is the security that was checked.
    pub fn initialize_protected_directory(&self, path: &Path) -> Result<(), String> {
        self.assert_no_reparse_point(path)?;
        let descriptor = Descriptor::from_sddl(PROTECTED_DIR_SDDL)?;
        let name = wide(path);
        match open_handle(
            path,
            WRITE_DAC | WRITE_OWNER,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )? {
            None => {
                // Created with its final DACL in one step. Fails if another process created
                // the path after the check above: fail closed instead of adopting it.
                let attributes = descriptor.attributes();
                if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } == FALSE {
                    return Err(win_error("CreateDirectory", path, unsafe {
                        GetLastError()
                    }));
                }
            }
            Some((handle, item)) => {
                self.check(path, &item, true)?;
                let info = descriptor.0;
                let mut owner: PSID = std::ptr::null_mut();
                let mut dacl: *mut ACL = std::ptr::null_mut();
                let (mut defaulted, mut present) = (FALSE, FALSE);
                unsafe {
                    GetSecurityDescriptorOwner(info, &mut owner, &mut defaulted);
                    GetSecurityDescriptorDacl(info, &mut present, &mut dacl, &mut defaulted);
                }
                // Inheritable rules propagate to existing children, as with Set-Acl (all of
                // them were checked by the caller before this point).
                let code = unsafe {
                    SetSecurityInfo(
                        handle.0,
                        SE_FILE_OBJECT,
                        OWNER_SECURITY_INFORMATION
                            | DACL_SECURITY_INFORMATION
                            | PROTECTED_DACL_SECURITY_INFORMATION,
                        owner,
                        std::ptr::null_mut(),
                        dacl,
                        std::ptr::null(),
                    )
                };
                if code != 0 {
                    return Err(win_error("SetSecurityInfo", path, code));
                }
            }
        }
        // Contents too: until the DACL lands, a directory just created under %ProgramData%
        // inherits rules that let any user add files to it, and such a file keeps its owner.
        self.assert_trusted_tree(path)
    }
}

impl Checker {
    /// Reads a small file the installer acts on (the W32Time backup) through one handle, so
    /// the file that is checked is the file that is read: while it is open nobody can write,
    /// rename or replace it. Its directory is checked and held the same way first, so the
    /// path cannot be redirected in between. A missing directory or file is `None`.
    pub fn read_trusted_file(
        &self,
        path: &Path,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        use std::io::Read;
        self.assert_no_reparse_point(path)?;
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
        let Some((_dir, dir_item)) = open_handle(parent, 0, FILE_SHARE_READ | FILE_SHARE_WRITE)?
        else {
            return Ok(None);
        };
        self.check(parent, &dir_item, true)?;
        let Some((file, item)) = open_handle(path, GENERIC_READ, FILE_SHARE_READ)? else {
            return Ok(None);
        };
        self.check(path, &item, false)?;
        if item.size > max_bytes {
            return Err(format!("Refusing oversized file: {}", path.display()));
        }
        let mut bytes = vec![];
        file.into_file()
            .take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if bytes.len() as u64 > max_bytes {
            return Err(format!("Refusing oversized file: {}", path.display()));
        }
        Ok(Some(bytes))
    }
}

/// Security of an existing item (`None`: there is none), read without following a link.
pub fn security_of(path: &Path) -> Result<Option<SecurityInfo>, String> {
    Ok(open_item(path)?.map(|i| i.security))
}

/// A path's file name with an extra suffix, in the same directory.
pub fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn production() -> Vec<String> {
        Checker::default().trusted
    }

    fn info(sddl: &str) -> SecurityInfo {
        Descriptor::from_sddl(sddl).unwrap().info().unwrap()
    }

    fn check(sddl: &str) -> Result<(), String> {
        evaluate(Path::new(r"C:\nts-time-test"), &info(sddl), &production())
    }

    #[test]
    fn protected_descriptor_is_what_the_installer_promises() {
        let i = info(PROTECTED_DIR_SDDL);
        assert!(
            i.dacl_protected,
            "DACL must not inherit writable parent rules"
        );
        assert_eq!(i.owner, "S-1-5-32-544", "owner must be Administrators");
        let dacl = i.dacl.unwrap();
        assert_eq!(dacl.len(), 3, "exactly SYSTEM, Administrators and Users");
        for ace in &dacl {
            match ace.sid.as_deref() {
                Some("S-1-5-32-545") => {
                    assert_eq!(ace.mask & 0x116, 0, "Users may not write");
                    assert_eq!(ace.mask & 0x4_0000, 0, "Users may not change the DACL");
                    assert_eq!(ace.mask & WRITE_RIGHTS, 0);
                }
                Some("S-1-5-18" | "S-1-5-32-544") => {}
                other => panic!("unexpected principal {other:?}"),
            }
        }
        check(PROTECTED_DIR_SDDL).unwrap();
    }

    #[test]
    fn write_rights_match_dotnet_file_system_rights() {
        // Printed from [Security.AccessControl.FileSystemRights] in Windows PowerShell 5.1.
        let (write, delete, delete_children, change, take) =
            (0x116, 0x10000, 0x40, 0x40000, 0x80000);
        assert_eq!(
            WRITE_RIGHTS,
            write | delete | delete_children | change | take | 0x1000_0000 | 0x4000_0000
        );
    }

    #[test]
    fn untrusted_owner_is_refused() {
        let e = check("O:BUD:P(A;;FA;;;SY)").unwrap_err();
        assert!(e.contains("owned by an untrusted principal"), "{e}");
        assert!(e.contains("S-1-5-32-545"), "{e}");
    }

    #[test]
    fn trusted_owners_are_accepted() {
        for owner in [
            "SY",
            "BA",
            "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
        ] {
            check(&format!("O:{owner}D:P(A;;FA;;;SY)(A;;FRFX;;;BU)")).unwrap();
        }
    }

    #[test]
    fn any_write_right_for_an_untrusted_principal_is_refused() {
        for rights in [
            "FA", "FW", "GW", "GA", "SD", "WD", "WO", "0x40", "0x2", "0x4", "0x10", "0x100",
        ] {
            let e = check(&format!("O:BAD:P(A;;FA;;;SY)(A;;{rights};;;BU)")).unwrap_err();
            assert!(
                e.contains("writable by an untrusted principal"),
                "{rights}: {e}"
            );
        }
        for sid in ["WD", "AU", "S-1-5-21-1-2-3-1001"] {
            let e = check(&format!("O:BAD:P(A;;FA;;;{sid})")).unwrap_err();
            assert!(e.contains("writable"), "{sid}: {e}");
        }
    }

    #[test]
    fn read_execute_deny_and_inherit_only_rules_are_not_write_access() {
        check("O:BAD:P(A;;FRFX;;;WD)(A;;GRGX;;;BU)").unwrap();
        check("O:BAD:P(D;;FA;;;WD)").unwrap();
        // Applies only to children; each child is checked on its own.
        check("O:BAD:P(A;OICIIO;FA;;;CO)(A;OICIIO;FA;;;BU)").unwrap();
    }

    #[test]
    fn callback_allow_rules_count_and_unknown_rule_types_fail_closed() {
        let e = check("O:BAD:P(XA;;FA;;;WD;(Member_of {SID(BA)}))").unwrap_err();
        assert!(e.contains("writable"), "{e}");
        let e = check("O:BAD:P(OA;;CC;bf967aba-0de6-11d0-a285-00aa003049e2;;WD)").unwrap_err();
        assert!(e.contains("unsupported access rule"), "{e}");
    }

    #[test]
    fn null_dacl_is_refused() {
        let e = check("O:BAD:NO_ACCESS_CONTROL").unwrap_err();
        assert!(e.contains("null DACL"), "{e}");
    }

    #[test]
    fn sibling_names_stay_in_the_same_directory() {
        assert_eq!(
            sibling(Path::new(r"C:\a\nts-time.exe"), ".new"),
            PathBuf::from(r"C:\a\nts-time.exe.new")
        );
    }
}

/// From 0.1.0's install-security.Filesystem.Tests.ps1: the same checks against real NTFS
/// objects in a throwaway directory under %TEMP%. No installation, service, task or clock
/// changes. The part that needs a trusted owner runs only when elevated (as on CI).
#[cfg(test)]
mod fs_tests {
    use super::*;
    use crate::install::os;

    fn icacls(args: &[&str]) {
        let code = os::run_system_tool("icacls.exe", args).unwrap();
        assert_eq!(code, 0, "icacls {args:?}");
    }

    fn grant_everyone_write(path: &Path) {
        icacls(&[path.to_str().unwrap(), "/grant", "*S-1-1-0:(W)", "/q"]);
    }

    fn revoke_everyone(path: &Path) {
        icacls(&[path.to_str().unwrap(), "/remove", "*S-1-1-0", "/q"]);
    }

    fn junction(link: &Path, target: &Path) {
        let code = os::run_system_tool(
            "cmd.exe",
            &[
                "/c",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                target.to_str().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(code, 0, "mklink /J {}", link.display());
    }

    /// Removes the work directory; junctions first and without recursion, so cleanup can
    /// never reach through one.
    struct Work {
        root: PathBuf,
        junctions: Vec<PathBuf>,
    }

    impl Drop for Work {
        fn drop(&mut self) {
            for j in &self.junctions {
                let _ = std::fs::remove_dir(j);
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn expect_err<T: std::fmt::Debug>(result: Result<T, String>, needle: &str) {
        let e = result.expect_err(&format!("expected an error containing {needle:?}"));
        assert!(e.contains(needle), "expected {needle:?} in: {e}");
    }

    #[test]
    fn real_file_system_checks() {
        let me = os::current_user_sid().unwrap();
        let elevated = os::is_elevated();
        let root = std::env::temp_dir().join(format!(
            "nts-time-fs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut work = Work {
            root: root.clone(),
            junctions: vec![],
        };
        // %TEMP% can carry inherited rules for other accounts (sandbox users, for example),
        // so start from a known DACL: SYSTEM, Administrators and the current user.
        icacls(&[
            root.to_str().unwrap(),
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            &format!("*{me}:(OI)(CI)F"),
            "/q",
        ]);
        let tree = root.join("tree");
        let sub = tree.join("sub");
        let file = tree.join("nts-time.exe");
        let nested = sub.join("planted.dll");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&file, "x").unwrap();
        std::fs::write(&nested, "x").unwrap();

        // With the production trust list, a directory under a user profile is refused: the
        // user owns it, or (when elevated) has an inherited full-control rule on it.
        let production = Checker::default();
        expect_err(production.assert_trusted_tree(&tree), "untrusted principal");
        expect_err(
            production.assert_trusted_item(&file, false),
            "untrusted principal",
        );

        // Trust the current user for the rest of the unelevated checks, so the walk itself is
        // what gets exercised.
        let mut with_me = Checker::default();
        with_me.trusted.push(me.clone());
        with_me.assert_trusted_tree(&tree).unwrap();
        with_me
            .assert_trusted_tree(&root.join("does-not-exist"))
            .unwrap();
        with_me
            .assert_trusted_item(&root.join("no-such-dir").join("no-such-file"), false)
            .unwrap();

        // A writable file is refused wherever it sits in the tree, not only under known names.
        grant_everyone_write(&nested);
        expect_err(
            with_me.assert_trusted_tree(&tree),
            &format!("writable by an untrusted principal: {}", nested.display()),
        );
        revoke_everyone(&nested);
        grant_everyone_write(&sub);
        expect_err(
            with_me.assert_trusted_tree(&tree),
            &format!("writable by an untrusted principal: {}", sub.display()),
        );
        revoke_everyone(&sub);
        with_me.assert_trusted_tree(&tree).unwrap();

        // A file the installer acts on is read through the handle it was checked on.
        assert_eq!(
            with_me.read_trusted_file(&file, 16).unwrap().as_deref(),
            Some(&b"x"[..])
        );
        assert!(
            with_me
                .read_trusted_file(&tree.join("missing.json"), 16)
                .unwrap()
                .is_none()
        );
        assert!(
            with_me
                .read_trusted_file(&root.join("no-such-dir").join("backup.json"), 16)
                .unwrap()
                .is_none()
        );
        std::fs::write(&nested, "0123456789").unwrap();
        expect_err(with_me.read_trusted_file(&nested, 4), "oversized");
        expect_err(
            with_me.read_trusted_file(&sub, 16),
            "Unexpected file/directory",
        );
        expect_err(
            production.read_trusted_file(&file, 16),
            "untrusted principal",
        );
        grant_everyone_write(&nested);
        expect_err(
            with_me.read_trusted_file(&nested, 16),
            "writable by an untrusted principal",
        );
        revoke_everyone(&nested);
        grant_everyone_write(&sub);
        expect_err(
            with_me.read_trusted_file(&nested, 16),
            &format!("writable by an untrusted principal: {}", sub.display()),
        );
        revoke_everyone(&sub);

        // Wrong kind of object.
        expect_err(
            with_me.assert_trusted_item(&file, true),
            "Unexpected file/directory",
        );
        expect_err(
            with_me.assert_trusted_item(&sub, false),
            "Unexpected file/directory",
        );
        expect_err(
            with_me.assert_trusted_tree(&file),
            "Unexpected file/directory",
        );

        // Junctions need no privilege to create. One inside the tree must be refused without
        // being followed, and so must any path that passes through one.
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        let inner = sub.join("link");
        junction(&inner, &outside);
        work.junctions.push(inner.clone());
        expect_err(
            with_me.assert_trusted_tree(&tree),
            &format!("reparse point in installation path: {}", inner.display()),
        );
        expect_err(
            with_me.assert_trusted_item(&inner.join("secret.txt"), false),
            "reparse point",
        );
        expect_err(
            with_me.assert_trusted_item(&inner.join("not-created-yet.json"), false),
            "reparse point",
        );
        expect_err(
            with_me.initialize_protected_directory(&inner.join("new-dir")),
            "reparse point",
        );
        assert!(
            !outside.join("new-dir").exists(),
            "nothing may be created through a junction"
        );
        std::fs::remove_dir(&inner).unwrap();
        work.junctions.clear();
        let whole = root.join("whole-dir-link");
        junction(&whole, &outside);
        work.junctions.push(whole.clone());
        expect_err(with_me.assert_trusted_tree(&whole), "reparse point");
        expect_err(
            with_me.read_trusted_file(&whole.join("secret.txt"), 16),
            "reparse point",
        );
        std::fs::remove_dir(&whole).unwrap();
        work.junctions.clear();

        if !elevated {
            eprintln!(
                "SKIPPED: creating and reading back a protected directory needs elevation (runs on CI)"
            );
            return;
        }
        // The real thing: create, protect, read back.
        let protected = root.join("protected");
        production
            .initialize_protected_directory(&protected)
            .unwrap();
        let info = security_of(&protected).unwrap().unwrap();
        assert!(info.dacl_protected, "installed directory must not inherit");
        assert_eq!(info.owner, "S-1-5-32-544", "owner must be Administrators");
        let dacl = info.dacl.unwrap();
        assert_eq!(dacl.len(), 3, "expected three rules: {dacl:?}");
        for ace in &dacl {
            match ace.sid.as_deref() {
                // ReadAndExecute | Synchronize
                Some("S-1-5-32-545") => {
                    assert_eq!(ace.mask & !(0x200A9 | 0x10_0000), 0, "{dacl:?}")
                }
                Some("S-1-5-18" | "S-1-5-32-544") => {}
                other => panic!("unexpected principal {other:?}: {dacl:?}"),
            }
        }
        // Files created inside inherit the protection, and the tree then passes as installed.
        let child = protected.join("runs.jsonl");
        std::fs::write(&child, "{}").unwrap();
        production.assert_trusted_tree(&protected).unwrap();
        // Running it again over an existing protected directory is the reinstall path.
        production
            .initialize_protected_directory(&protected)
            .unwrap();
        grant_everyone_write(&child);
        expect_err(
            production.assert_trusted_tree(&protected),
            "writable by an untrusted principal",
        );
        revoke_everyone(&child);
        // Protecting the directory checks its contents again afterwards: a file another
        // account owns keeps that owner whatever DACL the directory gets.
        let planted = protected.join("planted.dll");
        std::fs::write(&planted, "x").unwrap();
        icacls(&[
            planted.to_str().unwrap(),
            "/setowner",
            &format!("*{me}"),
            "/q",
        ]);
        expect_err(
            production.initialize_protected_directory(&protected),
            &format!("owned by an untrusted principal: {}", planted.display()),
        );
        std::fs::remove_file(&planted).unwrap();
        production
            .initialize_protected_directory(&protected)
            .unwrap();
        // An existing directory that is set through its handle passes the new rules on to what
        // is already in it, as Set-Acl does.
        let existing = root.join("existing");
        std::fs::create_dir(&existing).unwrap();
        icacls(&[
            existing.to_str().unwrap(),
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            "/q",
        ]);
        let old_child = existing.join("runs.jsonl");
        std::fs::write(&old_child, "{}").unwrap();
        production
            .initialize_protected_directory(&existing)
            .unwrap();
        let child = security_of(&old_child).unwrap().unwrap();
        assert!(
            child
                .dacl
                .unwrap()
                .iter()
                .any(|a| a.sid.as_deref() == Some("S-1-5-32-545") && a.flags & 0x10 != 0),
            "an existing child must inherit the Users rule"
        );
        // A directory that was open to users before is refused, not repaired.
        let loose = root.join("loose");
        std::fs::create_dir(&loose).unwrap();
        grant_everyone_write(&loose);
        expect_err(
            production.initialize_protected_directory(&loose),
            "untrusted principal",
        );
        assert!(
            !security_of(&loose).unwrap().unwrap().dacl_protected,
            "a refused directory must be left as it was"
        );
    }
}
