//! Small Windows helpers for the installer: elevation, well-known folders, the console.

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, FALSE, GetLastError, HANDLE};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Console::{
    FreeConsole, GetConsoleMode, GetConsoleProcessList, GetConsoleWindow, GetStdHandle,
    STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL, ShowWindow};
use windows_sys::core::GUID;

use super::acl::wide;

/// ERROR_CANCELLED: the user declined the UAC prompt.
const ERROR_CANCELLED: u32 = 1223;

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn process_token() -> Result<Token, String> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == FALSE {
        return Err(format!(
            "OpenProcessToken failed (Win32 error {})",
            unsafe { GetLastError() }
        ));
    }
    Ok(Token(token))
}

/// Whether this process runs with a full administrator token (not a UAC-filtered one).
pub fn is_elevated() -> bool {
    let Ok(token) = process_token() else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != FALSE && elevation.TokenIsElevated != 0
}

/// The SID of the account this process runs as, in S-1-5-... form (tests trust it).
#[cfg(test)]
pub fn current_user_sid() -> Result<String, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{TOKEN_USER, TokenUser};
    let token = process_token()?;
    let mut len = 0u32;
    unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) }
        == FALSE
    {
        return Err("GetTokenInformation(TokenUser) failed".into());
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut text: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == FALSE {
        return Err("ConvertSidToStringSid failed".into());
    }
    let s = unsafe { from_wide_ptr(text) };
    unsafe { LocalFree(text.cast()) };
    Ok(s)
}

unsafe fn from_wide_ptr(p: *const u16) -> String {
    unsafe {
        let len = (0..).take_while(|&i| *p.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

fn known_folder(id: &GUID) -> Result<PathBuf, String> {
    let mut p: *mut u16 = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) };
    let result = if hr == 0 {
        Ok(PathBuf::from(unsafe { from_wide_ptr(p) }))
    } else {
        Err(format!("SHGetKnownFolderPath failed (HRESULT {hr:#010x})"))
    };
    unsafe { CoTaskMemFree(p.cast()) };
    result
}

/// %ProgramFiles% and %ProgramData%, from the shell rather than the environment: an elevated
/// process must not take its installation directory from variables the user controls.
pub fn program_files() -> Result<PathBuf, String> {
    known_folder(&FOLDERID_ProgramFiles)
}

pub fn program_data() -> Result<PathBuf, String> {
    known_folder(&FOLDERID_ProgramData)
}

/// C:\Windows\System32 (or wherever Windows is), for running system tools by full path.
pub fn system_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    PathBuf::from(String::from_utf16_lossy(&buf[..n]))
}

/// Whether this process was started for someone to look at a window rather than from a
/// terminal or a script: from Explorer, Settings > Apps or a UAC prompt.
///
/// The manifest asks Windows (11 24H2 and later) not to give such a start a console, so
/// there is none and nothing was handed over in its place: no standard handles. A terminal
/// shares its console; a script or CI job passes pipes or files. Older Windows still makes
/// a console window just for this process, which is hidden and let go of here.
pub fn wants_window() -> bool {
    let mut ids = [0u32; 2];
    let count = unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) };
    match count {
        0 => [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .iter()
            .all(|&n| unsafe { GetStdHandle(n) }.is_null()),
        1 => {
            let mut mode = 0u32;
            let window = unsafe { GetConsoleWindow() };
            // A console with no window (CREATE_NO_WINDOW) belongs to a script.
            if window.is_null()
                || unsafe { GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mut mode) } == FALSE
            {
                return false;
            }
            unsafe {
                ShowWindow(window, SW_HIDE);
                FreeConsole();
            }
            true
        }
        _ => false,
    }
}

/// Quotes one argument for CommandLineToArgvW / the MSVC runtime.
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// Runs this program again with the same arguments through a UAC prompt; with `wait`, waits
/// for it and returns its exit code. The elevated copy gets its own console window, so it
/// pauses before closing.
pub fn relaunch_elevated(args: &[String], wait: bool) -> Result<Option<i32>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate the executable: {e}"))?;
    let params = args
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let (verb, file, params) = (wide("runas"), wide(&exe), wide(&params));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = SW_SHOWNORMAL;
    if unsafe { ShellExecuteExW(&mut info) } == FALSE {
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED {
            return Err("administrator approval was declined; nothing was changed".into());
        }
        return Err(format!(
            "could not start the elevated installer: {}",
            std::io::Error::from_raw_os_error(code as i32)
        ));
    }
    if info.hProcess.is_null() {
        return Err("the elevated installer started without a process handle".into());
    }
    let mut code = 1u32;
    unsafe {
        if wait {
            WaitForSingleObject(info.hProcess, INFINITE);
            GetExitCodeProcess(info.hProcess, &mut code);
        }
        CloseHandle(info.hProcess);
    }
    Ok(wait.then_some(code as i32))
}

/// Runs a program from the system directory by full path and returns its exit code.
#[cfg(test)]
pub fn run_system_tool(name: &str, args: &[&str]) -> Result<i32, String> {
    let path = system_dir().join(name);
    let status = std::process::Command::new(&path)
        .args(args)
        .status()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Like `run_system_tool`, but returns what the program printed instead of letting it into
/// the window, where it would break up the step lines.
pub fn capture_system_tool(name: &str, args: &[&str]) -> Result<(i32, String), String> {
    let path = system_dir().join(name);
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new(&path)
        .args(args)
        .stdin(std::process::Stdio::null())
        // CREATE_NO_WINDOW: started from the setup window, which has no console, a console
        // program would otherwise flash one of its own.
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((out.status.code().unwrap_or(1), text.trim().to_string()))
}

/// Case-insensitive comparison of two absolute paths, as NTFS compares names.
/// The NT name (\Device\HarddiskVolumeN\...) of the file this process's image was mapped
/// from. Unlike `current_exe`, which keeps the name the program was started under, this
/// follows a rename of that file.
fn image_file_name() -> Result<String, String> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
    let base = unsafe { GetModuleHandleW(std::ptr::null()) };
    let mut buf = vec![0u16; 32_768];
    let n = unsafe {
        K32GetMappedFileNameW(
            GetCurrentProcess(),
            base,
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    };
    if n == 0 {
        return Err(format!(
            "cannot find the file this program was started from: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(String::from_utf16_lossy(&buf[..n as usize]))
}

/// Opens the file this process is running from, for reading, and makes sure it is that file.
///
/// The download stays writable by its user while this runs, and a running program's file can
/// be renamed: another program could move it aside and put a different file under its name
/// after the administrator approved this one. So the file is opened by the name Windows has
/// for the mapped image now, with sharing that stops anyone from writing, renaming or
/// deleting it while it is open; then that name is asked for again and must not have
/// changed. The opened file is pinned under that name from the open on, and the image still
/// has the name afterwards; two files cannot share a name, so they are one file. (The same
/// call both times: it can give 8.3 short names, which other calls spell out in full.)
pub fn open_running_image() -> Result<std::fs::File, String> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, OPEN_EXISTING};
    let again = "download nts-time again and run the new copy";
    let before = image_file_name()?;
    let name = wide(format!(r"\\?\GLOBALROOT{before}"));
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "cannot open the file this program was started from ({}); {again}",
            std::io::Error::last_os_error()
        ));
    }
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    if image_file_name()? != before {
        return Err(format!(
            "the file this program was started from was replaced while it ran; {again}"
        ));
    }
    Ok(file)
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::path::absolute(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// Whether `a` and `b` are the same file or folder however each is spelled: a short (8.3)
/// name, a `\\?\` prefix, a junction or a substituted drive on the way. By identity (volume
/// serial number and file index), with links followed; `false` when either cannot be opened.
pub fn same_file(a: &Path, b: &Path) -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING,
    };
    let id = |p: &Path| -> Option<(u32, u32, u32)> {
        let name = wide(p);
        // No access asked for: reading a file's identity needs none.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) } != FALSE;
        unsafe { CloseHandle(handle) };
        ok.then_some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    matches!((id(a), id(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_survive_windows_quoting() {
        assert_eq!(quote_arg("install"), "install");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(
            quote_arg("C:\\dir with space\\"),
            "\"C:\\dir with space\\\\\""
        );
    }

    #[test]
    fn the_running_image_is_read_from_its_own_file() {
        use std::io::Read;
        let mut bytes = vec![];
        open_running_image()
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(
            bytes,
            std::fs::read(std::env::current_exe().unwrap()).unwrap()
        );
        // While setup holds it, the file cannot be renamed (which is how it could be swapped).
        let held = open_running_image().unwrap();
        let me = std::env::current_exe().unwrap();
        let aside = me.with_extension("moved");
        if std::fs::rename(&me, &aside).is_ok() {
            let _ = std::fs::rename(&aside, &me);
            panic!("the running image was renamed while held");
        }
        drop(held);
    }

    #[test]
    fn well_known_folders_resolve() {
        assert!(program_files().unwrap().is_absolute());
        assert!(program_data().unwrap().is_absolute());
        assert!(system_dir().join("w32tm.exe").exists());
        assert!(current_user_sid().unwrap().starts_with("S-1-"));
    }

    #[test]
    fn paths_compare_like_ntfs_names() {
        assert!(same_path(
            Path::new(r"C:\Program Files\X\a.exe"),
            Path::new(r"c:\program files\x\A.EXE")
        ));
        assert!(!same_path(
            Path::new(r"C:\a\b.exe"),
            Path::new(r"C:\a\c.exe")
        ));
    }
}
