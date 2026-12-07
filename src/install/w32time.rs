//! Windows' own time service (W32Time): saving its settings, turning its sync off, and
//! putting it back. The backup file format is the one 0.1.0's `install.ps1` wrote, so this
//! program also undoes an installation made by those scripts.

use serde::Serialize;
use serde_json::Value;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_SERVICE_ALREADY_RUNNING, FALSE, GetLastError,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_DWORD,
    REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW,
    QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT,
    SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONTROL_STOP, SERVICE_DEMAND_START,
    SERVICE_DISABLED, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, StartServiceW,
};

use super::acl::wide;
use super::task;

pub const PARAMETERS: &str = r"SYSTEM\CurrentControlSet\Services\W32Time\Parameters";
pub const CONFIG: &str = r"SYSTEM\CurrentControlSet\Services\W32Time\Config";
pub const TASK_FOLDER: &str = r"\Microsoft\Windows\Time Synchronization";
const SERVICE: &str = "W32Time";
/// Bigger backups are refused; a real one is a few hundred bytes.
pub const MAX_BACKUP_BYTES: u64 = 65_536;

// ---------------------------------------------------------------- registry

pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn reg_error(what: &str, path: &str, code: u32) -> String {
    format!(
        "{what} HKLM\\{path}: {}",
        std::io::Error::from_raw_os_error(code as i32)
    )
}

impl Key {
    pub fn open(path: &str, write: bool) -> Result<Key, String> {
        let access: REG_SAM_FLAGS =
            KEY_QUERY_VALUE | KEY_WOW64_64KEY | if write { KEY_SET_VALUE } else { 0 };
        let mut key: HKEY = std::ptr::null_mut();
        let name = wide(path);
        let code = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, name.as_ptr(), 0, access, &mut key) };
        if code != 0 {
            return Err(reg_error("open", path, code));
        }
        Ok(Key(key))
    }

    /// For reading a key that may not be there: `None` when it is not.
    pub fn open_if_present(path: &str) -> Result<Option<Key>, String> {
        let mut key: HKEY = std::ptr::null_mut();
        let name = wide(path);
        let code = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                name.as_ptr(),
                0,
                KEY_QUERY_VALUE | KEY_WOW64_64KEY,
                &mut key,
            )
        };
        match code {
            0 => Ok(Some(Key(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => Err(reg_error("open", path, code)),
        }
    }

    pub fn create(path: &str) -> Result<Key, String> {
        let mut key: HKEY = std::ptr::null_mut();
        let name = wide(path);
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                name.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if code != 0 {
            return Err(reg_error("create", path, code));
        }
        Ok(Key(key))
    }

    /// Deletes a key under HKLM and everything below it; a missing key is not an error.
    pub fn delete_tree(path: &str) -> Result<(), String> {
        let name = wide(path);
        let code = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, name.as_ptr()) };
        if code != 0 && code != ERROR_FILE_NOT_FOUND {
            return Err(reg_error("delete", path, code));
        }
        Ok(())
    }

    fn raw(&self, name: &str) -> Result<Option<(u32, Vec<u8>)>, String> {
        let value = wide(name);
        let (mut kind, mut len) = (0u32, 0u32);
        let code = unsafe {
            RegQueryValueExW(
                self.0,
                value.as_ptr(),
                std::ptr::null(),
                &mut kind,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if code != 0 {
            return Err(format!("read value {name}: error {code}"));
        }
        let mut data = vec![0u8; len as usize];
        let code = unsafe {
            RegQueryValueExW(
                self.0,
                value.as_ptr(),
                std::ptr::null(),
                &mut kind,
                data.as_mut_ptr(),
                &mut len,
            )
        };
        if code != 0 {
            return Err(format!("read value {name}: error {code}"));
        }
        data.truncate(len as usize);
        Ok(Some((kind, data)))
    }

    pub fn get_string(&self, name: &str) -> Result<Option<String>, String> {
        match self.raw(name)? {
            None => Ok(None),
            Some((kind, data)) if kind == REG_SZ || kind == REG_EXPAND_SZ => {
                let units: Vec<u16> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .take_while(|&u| u != 0)
                    .collect();
                Ok(Some(String::from_utf16_lossy(&units)))
            }
            Some(_) => Err(format!("value {name} is not a string")),
        }
    }

    pub fn get_dword(&self, name: &str) -> Result<Option<u32>, String> {
        match self.raw(name)? {
            None => Ok(None),
            Some((kind, data)) if kind == REG_DWORD && data.len() == 4 => {
                Ok(Some(u32::from_le_bytes([
                    data[0], data[1], data[2], data[3],
                ])))
            }
            Some(_) => Err(format!("value {name} is not a DWORD")),
        }
    }

    pub fn set_string(&self, name: &str, value: &str) -> Result<(), String> {
        let data = wide(value);
        let bytes =
            unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 2) };
        self.set(name, REG_SZ, bytes)
    }

    pub fn set_dword(&self, name: &str, value: u32) -> Result<(), String> {
        self.set(name, REG_DWORD, &value.to_le_bytes())
    }

    /// Removes a value; one that is not there is not an error.
    pub fn delete_value(&self, name: &str) -> Result<(), String> {
        let value = wide(name);
        let code = unsafe { RegDeleteValueW(self.0, value.as_ptr()) };
        if code != 0 && code != ERROR_FILE_NOT_FOUND {
            return Err(format!("delete value {name}: error {code}"));
        }
        Ok(())
    }

    fn set(&self, name: &str, kind: u32, bytes: &[u8]) -> Result<(), String> {
        let value = wide(name);
        let code = unsafe {
            RegSetValueExW(
                self.0,
                value.as_ptr(),
                0,
                kind,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        if code != 0 {
            return Err(format!("write value {name}: error {code}"));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- service

struct Service {
    scm: SC_HANDLE,
    service: SC_HANDLE,
}

impl Drop for Service {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.service);
            CloseServiceHandle(self.scm);
        }
    }
}

fn last_error(what: &str) -> String {
    format!(
        "{what}: {}",
        std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    )
}

impl Service {
    /// Read-only access is enough to report the start type; changes need administrator rights.
    fn open(write: bool) -> Result<Service, String> {
        let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if scm.is_null() {
            return Err(last_error("OpenSCManager"));
        }
        let name = wide(SERVICE);
        let service = unsafe {
            OpenServiceW(
                scm,
                name.as_ptr(),
                SERVICE_QUERY_CONFIG
                    | SERVICE_QUERY_STATUS
                    | if write {
                        SERVICE_CHANGE_CONFIG | SERVICE_STOP | SERVICE_START
                    } else {
                        0
                    },
            )
        };
        if service.is_null() {
            let e = last_error("OpenService W32Time");
            unsafe { CloseServiceHandle(scm) };
            return Err(e);
        }
        Ok(Service { scm, service })
    }

    /// As Get-Service reports it: Automatic, Manual or Disabled.
    fn start_type(&self) -> Result<String, String> {
        let mut needed = 0u32;
        unsafe { QueryServiceConfigW(self.service, std::ptr::null_mut(), 0, &mut needed) };
        let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        if unsafe {
            QueryServiceConfigW(self.service, buf.as_mut_ptr().cast(), needed, &mut needed)
        } == FALSE
        {
            return Err(last_error("QueryServiceConfig W32Time"));
        }
        let config = unsafe { &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
        Ok(match config.dwStartType {
            SERVICE_AUTO_START => "Automatic",
            SERVICE_DEMAND_START => "Manual",
            SERVICE_DISABLED => "Disabled",
            other => return Err(format!("W32Time has an unexpected start type {other}")),
        }
        .to_string())
    }

    fn set_start_type(&self, start_type: &str) -> Result<(), String> {
        let value = match start_type {
            "Automatic" => SERVICE_AUTO_START,
            "Manual" => SERVICE_DEMAND_START,
            "Disabled" => SERVICE_DISABLED,
            other => return Err(format!("unexpected start type {other}")),
        };
        let ok = unsafe {
            ChangeServiceConfigW(
                self.service,
                SERVICE_NO_CHANGE,
                value,
                SERVICE_NO_CHANGE,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if ok == FALSE {
            return Err(last_error("ChangeServiceConfig W32Time"));
        }
        Ok(())
    }

    fn state(&self) -> Result<u32, String> {
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { QueryServiceStatus(self.service, &mut status) } == FALSE {
            return Err(last_error("QueryServiceStatus W32Time"));
        }
        Ok(status.dwCurrentState)
    }

    fn wait_for(&self, wanted: u32) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while self.state()? != wanted {
            if std::time::Instant::now() > deadline {
                return Err("W32Time did not change state within 60 s".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        if self.state()? == SERVICE_STOPPED {
            return Ok(());
        }
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { ControlService(self.service, SERVICE_CONTROL_STOP, &mut status) } == FALSE {
            // Read before `state` queries the service, which resets it on success.
            let code = unsafe { GetLastError() };
            if self.state()? != SERVICE_STOPPED {
                return Err(format!(
                    "stop W32Time: {}",
                    std::io::Error::from_raw_os_error(code as i32)
                ));
            }
        }
        self.wait_for(SERVICE_STOPPED)
    }

    fn start(&self) -> Result<(), String> {
        if unsafe { StartServiceW(self.service, 0, std::ptr::null()) } == FALSE
            && unsafe { GetLastError() } != ERROR_SERVICE_ALREADY_RUNNING
        {
            return Err(last_error("start W32Time"));
        }
        self.wait_for(SERVICE_RUNNING)
    }
}

// ---------------------------------------------------------------- backup

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TaskEntry {
    pub name: String,
    pub state: String,
}

/// The settings saved before W32Time's sync is turned off.
#[derive(Serialize, Debug)]
pub struct Backup {
    pub saved: String,
    #[serde(rename = "Type")]
    pub kind: Option<String>,
    #[serde(rename = "NtpServer")]
    pub ntp_server: Option<String>,
    #[serde(rename = "UtilizeSslTimeData")]
    pub utilize_ssl_time_data: Option<u32>,
    #[serde(rename = "StartType")]
    pub start_type: String,
    #[serde(rename = "Tasks")]
    pub tasks: Vec<TaskEntry>,
}

pub fn capture(saved: String) -> Result<Backup, String> {
    let params = Key::open(PARAMETERS, false)?;
    let config = Key::open(CONFIG, false)?;
    let tasks = task::list(TASK_FOLDER)?
        .into_iter()
        .map(|(name, state)| TaskEntry {
            name,
            state: task::state_name(state).to_string(),
        })
        .collect();
    Ok(Backup {
        saved,
        kind: params.get_string("Type")?,
        ntp_server: params.get_string("NtpServer")?,
        utilize_ssl_time_data: config.get_dword("UtilizeSslTimeData")?,
        start_type: Service::open(false)?.start_type()?,
        tasks,
    })
}

/// What uninstall writes back, after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restore {
    pub kind: String,
    pub start_type: String,
    pub ntp_server: Option<String>,
    pub utilize_ssl_time_data: Option<u32>,
    pub enable_tasks: Vec<String>,
}

/// As 0.1.0's `ConvertTo-ValidatedW32TimeBackup` did. Uninstall runs elevated and writes these values
/// to the W32Time registry keys and to the service and task configuration. The backup's ACL
/// is checked before it is read; this is the second line of defence: only the kinds of value
/// Windows itself stores there are accepted. Like PowerShell's `-in`, the known names match
/// regardless of case (both installers save the registry's own spelling, which may be "ntp"),
/// and the result uses the canonical spelling.
pub fn validate(text: &str) -> Result<Restore, String> {
    // Windows PowerShell 5.1's Set-Content -Encoding UTF8 starts the file with a BOM.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("W32Time backup is not valid JSON: {e}"))?;
    let Value::Object(fields) = value else {
        return Err("W32Time backup is not a JSON object".into());
    };
    let string_in = |name: &str, allowed: &[&'static str]| -> Result<String, String> {
        match fields.get(name) {
            Some(Value::String(s)) if let Some(c) = canonical(s, allowed) => Ok(c.to_string()),
            other => Err(format!(
                "W32Time backup has an unexpected {name}: {}",
                other.map_or("(missing)".to_string(), |v| v.to_string())
            )),
        }
    };
    let kind = string_in("Type", &["NTP", "NT5DS", "NoSync", "AllSync"])?;
    let start_type = string_in("StartType", &["Automatic", "Manual", "Disabled"])?;
    // Space-separated peers, each "host,0xflags"; hosts may be names or IP literals.
    let ntp_server = match fields.get("NtpServer") {
        None | Some(Value::Null) => None,
        Some(Value::String(s))
            if s.len() <= 1024
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".:,_[] -".contains(&b)) =>
        {
            Some(s.clone())
        }
        Some(_) => return Err("W32Time backup has an unexpected NtpServer value".into()),
    };
    let utilize_ssl_time_data = match fields.get("UtilizeSslTimeData") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) if n.as_u64().is_some_and(|v| v <= u64::from(u32::MAX)) => {
            Some(n.as_u64().unwrap() as u32)
        }
        Some(_) => return Err("W32Time backup has an unexpected UtilizeSslTimeData value".into()),
    };
    let entries: Vec<&Value> = match fields.get("Tasks") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(items)) => items.iter().collect(),
        Some(single) => vec![single], // PowerShell's @() also accepts a lone entry
    };
    let mut enable_tasks = vec![];
    for entry in entries {
        let task = match entry {
            Value::Null => continue,
            Value::Object(task) => task,
            _ => return Err("W32Time backup has an unexpected task entry".into()),
        };
        let name = match task.get("name") {
            Some(Value::String(n))
                if (1..=128).contains(&n.len())
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" _.-".contains(&b)) =>
            {
                n.clone()
            }
            _ => return Err("W32Time backup has an unexpected task name".into()),
        };
        match task.get("state") {
            Some(Value::String(s))
                if let Some(state) =
                    canonical(s, &["Ready", "Running", "Queued", "Disabled", "Unknown"]) =>
            {
                if state != "Disabled" {
                    enable_tasks.push(name);
                }
            }
            _ => {
                return Err(format!(
                    "W32Time backup has an unexpected state for task {name}"
                ));
            }
        }
    }
    Ok(Restore {
        kind,
        start_type,
        ntp_server,
        utilize_ssl_time_data,
        enable_tasks,
    })
}

/// The allowed spelling that `s` matches, ignoring ASCII case.
fn canonical(s: &str, allowed: &[&'static str]) -> Option<&'static str> {
    allowed.iter().copied().find(|a| a.eq_ignore_ascii_case(s))
}

// ---------------------------------------------------------------- changes

/// Stops plain NTP: no sync source for W32Time, Secure Time Seeding off (it sets the clock
/// from unauthenticated TLS handshake data), its sync tasks disabled, the service stopped.
pub fn disable_windows_sync() -> Result<(), String> {
    Key::open(PARAMETERS, true)?.set_string("Type", "NoSync")?;
    Key::open(CONFIG, true)?.set_dword("UtilizeSslTimeData", 0)?;
    for (name, _) in task::list(TASK_FOLDER)? {
        task::set_enabled(TASK_FOLDER, &name, false)?;
    }
    Service::open(true)?.stop()
}

/// Where Group Policy's "Configure Windows NTP Client" puts the time source (W32Time.admx).
/// W32Time takes these over the service's own Parameters.
pub const POLICY_PARAMETERS: &str = r"SOFTWARE\Policies\Microsoft\W32Time\Parameters";

/// What sets this PC's clock now: the service's own Type, and the Type Group Policy sets
/// over it, if any. Readable by any account.
pub fn time_source() -> Result<(Option<String>, Option<String>), String> {
    let own = Key::open(PARAMETERS, false)?.get_string("Type")?;
    let policy = match Key::open_if_present(POLICY_PARAMETERS)? {
        Some(k) => k.get_string("Type")?,
        None => None,
    };
    Ok((own, policy))
}

/// The Type W32Time goes by: Group Policy's when it sets one, which takes precedence over
/// the service's own.
pub fn effective_type<'a>(own: Option<&'a str>, policy: Option<&'a str>) -> Option<&'a str> {
    policy.or(own)
}

/// Whether nts-time may take over the clock from what sets it now (see [`time_source`]).
/// Refused when Group Policy sets a source: W32Time would go on syncing by it, and two
/// programs would set the clock. Refused when the PC follows its Windows domain (NT5DS, or
/// AllSync, which includes it, as W32Time goes by: a policy NoSync overrides the service's
/// own NT5DS) unless the user says to replace that: sign-in to the domain depends on the
/// domain's time, and someone else may be in charge of it. Not asked again once nts-time
/// keeps the clock (Type NoSync): an update or repair goes ahead.
pub fn may_take_over(
    own: Option<&str>,
    policy: Option<&str>,
    replace_domain_time: bool,
) -> Result<(), String> {
    let is = |t: Option<&str>, kinds: &[&str]| {
        t.is_some_and(|t| kinds.iter().any(|k| k.eq_ignore_ascii_case(t)))
    };
    if let Some(p) = policy
        && !is(Some(p), &["NoSync"])
    {
        return Err(format!(
            "Group Policy sets this PC's time source (Windows Time type {p}), so Windows would go on setting the clock alongside nts-time. Whoever manages this PC can change that policy; nothing was changed"
        ));
    }
    let effective = effective_type(own, policy);
    if is(effective, &["NT5DS", "AllSync"]) && !replace_domain_time {
        return Err(format!(
            "this PC takes its time from its Windows domain (type {}), which domain sign-in relies on: sign-in fails when this PC's clock is too far from the domain controllers' (by default more than 5 minutes; the domain's Kerberos policy sets it), and nts-time follows its NTS servers, not the domain. If the domain controllers keep accurate time and you want nts-time anyway, run \"nts-time install --replace-domain-time\" from an administrator prompt; nothing was changed",
            effective.unwrap_or_default()
        ));
    }
    Ok(())
}

/// Whether W32Time's own sync setting is off (Type NoSync), which nts-time sets while it
/// is the time source. The service's own Type, not Group Policy's (see [`effective_type`]):
/// the question is whether nts-time switched it off, and with a policy of NoSync an
/// uninstall must still put back the user's own settings.
pub fn sync_is_off() -> Result<bool, String> {
    let kind = Key::open(PARAMETERS, false)?.get_string("Type")?;
    Ok(kind.is_some_and(|k| k.eq_ignore_ascii_case("NoSync")))
}

/// Writes a validated backup back, or Windows 11's defaults when there is none.
pub fn restore(saved: Option<&Restore>) -> Result<String, String> {
    let params = Key::open(PARAMETERS, true)?;
    let config = Key::open(CONFIG, true)?;
    let existing: Vec<String> = task::list(TASK_FOLDER)?
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let summary = match saved {
        Some(r) => {
            params.set_string("Type", &r.kind)?;
            super::fail_point("restore")?;
            if let Some(server) = &r.ntp_server {
                params.set_string("NtpServer", server)?;
            }
            Service::open(true)?.set_start_type(&r.start_type)?;
            // Install always writes 0 here; a value that was not there before goes again.
            match r.utilize_ssl_time_data {
                Some(v) => config.set_dword("UtilizeSslTimeData", v)?,
                None => config.delete_value("UtilizeSslTimeData")?,
            }
            // Names from the backup only select among the tasks Windows has in this folder.
            for name in existing.iter().filter(|n| r.enable_tasks.contains(n)) {
                task::set_enabled(TASK_FOLDER, name, true)?;
            }
            format!(
                "restored W32Time: Type={} NtpServer={}",
                r.kind,
                r.ntp_server.as_deref().unwrap_or("")
            )
        }
        None => {
            params.set_string("Type", "NTP")?;
            params.set_string("NtpServer", "time.windows.com,0x9")?;
            config.set_dword("UtilizeSslTimeData", 1)?;
            for name in &existing {
                task::set_enabled(TASK_FOLDER, name, true)?;
            }
            "no backup found; restored Windows defaults (time.windows.com, NTP)".to_string()
        }
    };
    Ok(summary)
}

/// Starts W32Time and makes it pick up the restored settings and sync now. Returns what
/// w32tm printed, for the install log; a nonzero exit is an error naming the command, its
/// exit code and the first line it printed.
pub fn restart_and_resync() -> Result<String, String> {
    restart()?;
    resync()
}

/// Starts W32Time (running already is fine).
pub fn restart() -> Result<(), String> {
    Service::open(true)?.start()
}

/// Makes a running W32Time pick up its settings and sync now; as `restart_and_resync`.
pub fn resync() -> Result<String, String> {
    let mut transcript = vec![];
    for args in [&["/config", "/update"][..], &["/resync"][..]] {
        let (code, text) = super::os::capture_system_tool("w32tm.exe", args)?;
        let command = format!("w32tm {}", args.join(" "));
        if code != 0 {
            let first = text.lines().next().unwrap_or("").trim();
            return Err(format!("{command} failed (exit 0x{code:08X}): {first}"));
        }
        transcript.push(format!("{command}: {text}"));
    }
    Ok(transcript.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{ "saved": "2026-11-12T15:34:52.6354131-08:00", "Type": "NTP", "NtpServer": "time.windows.com,0x9",
  "UtilizeSslTimeData": 1, "StartType": "Manual",
  "Tasks": [ { "name": "ForceSynchronizeTime", "state": "Ready" },
             { "name": "SynchronizeTime", "state": "Disabled" } ] }"#;

    fn rejected(json: &str, needle: &str) {
        let e = validate(json).expect_err(json);
        assert!(e.contains(needle), "{json}: {e}");
    }

    #[test]
    fn a_clock_someone_else_manages_is_not_taken_over() {
        // Plain NTP (a home PC), or nts-time already keeping it: go ahead.
        assert!(may_take_over(Some("NTP"), None, false).is_ok());
        assert!(may_take_over(Some("NoSync"), None, false).is_ok());
        assert!(may_take_over(None, None, false).is_ok());
        // Group Policy sets a source: W32Time would keep setting the clock. No override.
        for policy in ["NT5DS", "NTP", "AllSync", "nt5ds"] {
            let e = may_take_over(Some("NTP"), Some(policy), true).unwrap_err();
            assert!(e.contains("Group Policy"), "{e}");
        }
        // A policy that turns sync off is no rival, and W32Time goes by it over its own
        // domain setting (Codex's case): no --replace-domain-time needed.
        assert!(may_take_over(Some("NTP"), Some("NoSync"), false).is_ok());
        assert!(may_take_over(Some("NT5DS"), Some("NoSync"), false).is_ok());
        assert_eq!(
            effective_type(Some("NT5DS"), Some("NoSync")),
            Some("NoSync")
        );
        assert_eq!(effective_type(Some("NT5DS"), None), Some("NT5DS"));
        // Domain time: only when asked for, and not asked again once nts-time keeps it.
        for own in ["NT5DS", "AllSync", "nt5ds"] {
            let e = may_take_over(Some(own), None, false).unwrap_err();
            assert!(e.contains("--replace-domain-time"), "{e}");
            assert!(e.contains("by default more than 5 minutes"), "{e}");
            assert!(may_take_over(Some(own), None, true).is_ok());
        }
    }

    #[test]
    fn a_real_backup_round_trips() {
        let r = validate(GOOD).unwrap();
        assert_eq!((r.kind.as_str(), r.start_type.as_str()), ("NTP", "Manual"));
        assert_eq!(r.ntp_server.as_deref(), Some("time.windows.com,0x9"));
        assert_eq!(r.utilize_ssl_time_data, Some(1));
        assert_eq!(
            r.enable_tasks,
            vec!["ForceSynchronizeTime"],
            "only enabled tasks are re-enabled"
        );
    }

    #[test]
    fn a_windows_powershell_backup_with_a_bom_is_read() {
        assert_eq!(
            validate(&format!("\u{feff}{GOOD}")).unwrap(),
            validate(GOOD).unwrap()
        );
    }

    #[test]
    fn absent_settings_stay_absent_and_peer_lists_are_valid() {
        let m = validate(r#"{"Type":"NT5DS","StartType":"Automatic","NtpServer":null,"UtilizeSslTimeData":null,"Tasks":[]}"#).unwrap();
        assert!(
            m.ntp_server.is_none()
                && m.utilize_ssl_time_data.is_none()
                && m.enable_tasks.is_empty()
        );
        let p = validate(r#"{"Type":"AllSync","StartType":"Disabled","NtpServer":"dc1.corp.example,0x8 [2001:db8::1],0x9 10.0.0.1"}"#).unwrap();
        assert!(p.ntp_server.unwrap().contains("2001:db8::1"));
        let single = validate(r#"{"Type":"NTP","StartType":"Manual","Tasks":{"name":"SynchronizeTime","state":"Ready"}}"#).unwrap();
        assert_eq!(single.enable_tasks, vec!["SynchronizeTime"]);
    }

    #[test]
    fn anything_windows_would_not_have_stored_is_refused() {
        rejected(
            r#"{"Type":"NTP; calc","StartType":"Manual"}"#,
            "unexpected Type",
        );
        rejected(r#"{"StartType":"Manual"}"#, "unexpected Type");
        rejected(
            r#"{"Type":["NTP"],"StartType":"Manual"}"#,
            "unexpected Type",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Boot"}"#,
            "unexpected StartType",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","NtpServer":"evil.example\",0x9"}"#,
            "unexpected NtpServer",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","NtpServer":"a\nb"}"#,
            "unexpected NtpServer",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","NtpServer":"a\n"}"#,
            "unexpected NtpServer",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","NtpServer":{"x":1}}"#,
            "unexpected NtpServer",
        );
        rejected(
            &format!(
                r#"{{"Type":"NTP","StartType":"Manual","NtpServer":"{}"}}"#,
                "a".repeat(1025)
            ),
            "unexpected NtpServer",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":"1"}"#,
            "unexpected UtilizeSslTimeData",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":-1}"#,
            "unexpected UtilizeSslTimeData",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":1.5}"#,
            "unexpected UtilizeSslTimeData",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":4294967296}"#,
            "unexpected UtilizeSslTimeData",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","Tasks":[{"name":"..\\\\nts-time\\\\Sync","state":"Ready"}]}"#,
            "unexpected task name",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","Tasks":[{"name":"*","state":"Ready"}]}"#,
            "unexpected task name",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","Tasks":[{"state":"Ready"}]}"#,
            "unexpected task name",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","Tasks":[{"name":"SynchronizeTime","state":"Enabled"}]}"#,
            "unexpected state",
        );
        rejected(
            r#"{"Type":"NTP","StartType":"Manual","Tasks":["SynchronizeTime"]}"#,
            "unexpected task entry",
        );
        rejected(r#""NTP""#, "not a JSON object");
        rejected("[1, 2]", "not a JSON object");
        rejected("{not json", "not valid JSON");
    }

    #[test]
    fn a_rust_written_backup_passes_the_rust_validator() {
        let b = Backup {
            saved: "2026-11-29T10:00:00.0000000Z".into(),
            kind: Some("NTP".into()),
            ntp_server: Some("time.windows.com,0x9".into()),
            utilize_ssl_time_data: Some(1),
            start_type: "Manual".into(),
            tasks: vec![
                TaskEntry {
                    name: "ForceSynchronizeTime".into(),
                    state: "Ready".into(),
                },
                TaskEntry {
                    name: "SynchronizeTime".into(),
                    state: "Disabled".into(),
                },
            ],
        };
        let json = serde_json::to_string_pretty(&b).unwrap();
        assert_eq!(validate(&json).unwrap(), validate(GOOD).unwrap());
    }

    #[test]
    fn known_names_match_regardless_of_case() {
        // The registry's own spelling is saved, and it is not always the canonical one.
        let r = validate(r#"{"Type":"ntp","StartType":"manual","Tasks":[{"name":"SynchronizeTime","state":"ready"},{"name":"ForceSynchronizeTime","state":"DISABLED"}]}"#).unwrap();
        assert_eq!((r.kind.as_str(), r.start_type.as_str()), ("NTP", "Manual"));
        assert_eq!(r.enable_tasks, vec!["SynchronizeTime"]);
        rejected(r#"{"Type":"ntp2","StartType":"Manual"}"#, "unexpected Type");
        rejected(
            r#"{"Type":"NTP","StartType":"manuall"}"#,
            "unexpected StartType",
        );
    }

    #[test]
    fn a_backup_written_here_reads_back() {
        // In the registry's own lower-case spelling, which the reader must accept.
        let b = Backup {
            saved: "2026-11-29T10:00:00.0000000Z".into(),
            kind: Some("ntp".into()),
            ntp_server: Some("time.windows.com,0x9".into()),
            utilize_ssl_time_data: Some(1),
            start_type: "Manual".into(),
            tasks: vec![TaskEntry {
                name: "ForceSynchronizeTime".into(),
                state: "Ready".into(),
            }],
        };
        let r = validate(&serde_json::to_string_pretty(&b).unwrap()).unwrap();
        assert_eq!(r.kind, "NTP");
        assert_eq!(r.ntp_server.as_deref(), Some("time.windows.com,0x9"));
        assert_eq!(r.utilize_ssl_time_data, Some(1));
        assert_eq!(r.start_type, "Manual");
        assert_eq!(r.enable_tasks, ["ForceSynchronizeTime"]);
    }

    #[test]
    fn current_settings_can_be_read_without_changing_anything() {
        // Read-only: registry values, service start type and task states.
        let b = capture("now".into()).unwrap();
        assert!(["Automatic", "Manual", "Disabled"].contains(&b.start_type.as_str()));
        assert!(
            b.tasks.iter().any(|t| t.name == "SynchronizeTime"),
            "{:?}",
            b.tasks
        );
        for t in &b.tasks {
            assert!(
                ["Ready", "Running", "Queued", "Disabled", "Unknown"].contains(&t.state.as_str())
            );
        }
    }
}
