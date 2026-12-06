//! Task Scheduler through its COM API: task states come back as numbers, so this works the
//! same on every Windows display language (schtasks' text output is localised).

use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::TaskScheduler::{
    IRegisteredTask, ITaskFolder, ITaskService, TASK_CREATE_OR_UPDATE, TASK_ENUM_HIDDEN,
    TASK_LOGON_SERVICE_ACCOUNT, TASK_STATE, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::BSTR;

pub const FOLDER: &str = r"\nts-time";
pub const NAME: &str = "Sync";

/// TASK_STATE values, as Get-ScheduledTask names them.
pub fn state_name(state: TASK_STATE) -> &'static str {
    match state.0 {
        1 => "Disabled",
        2 => "Queued",
        3 => "Ready",
        4 => "Running",
        _ => "Unknown",
    }
}

pub const RUNNING: i32 = 4;
/// TASK_STATE_QUEUED
pub const QUEUED: i32 = 2;
/// TASK_STATE_DISABLED
pub const DISABLED: i32 = 1;

fn com(what: &str, e: windows::core::Error) -> String {
    format!("Task Scheduler: {what}: {e}")
}

fn service() -> Result<ITaskService, String> {
    unsafe {
        // S_FALSE (already initialised) and RPC_E_CHANGED_MODE both leave COM usable here.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| com("create", e))?;
        let none = VARIANT::default();
        service
            .Connect(&none, &none, &none, &none)
            .map_err(|e| com("connect", e))?;
        Ok(service)
    }
}

fn folder(service: &ITaskService, path: &str) -> Result<Option<ITaskFolder>, String> {
    match unsafe { service.GetFolder(&BSTR::from(path)) } {
        Ok(f) => Ok(Some(f)),
        // 0x80070002 / 0x80070003: no such folder.
        Err(e) if matches!(e.code().0 as u32, 0x8007_0002 | 0x8007_0003) => Ok(None),
        Err(e) => Err(com(&format!("open folder {path}"), e)),
    }
}

fn task(path_folder: &str, name: &str) -> Result<Option<IRegisteredTask>, String> {
    let service = service()?;
    let Some(folder) = folder(&service, path_folder)? else {
        return Ok(None);
    };
    match unsafe { folder.GetTask(&BSTR::from(name)) } {
        Ok(t) => Ok(Some(t)),
        Err(e) if matches!(e.code().0 as u32, 0x8007_0002 | 0x8007_0003) => Ok(None),
        Err(e) => Err(com(&format!("open task {name}"), e)),
    }
}

/// Names and states of the tasks in a folder (hidden ones included); empty if it is missing.
pub fn list(path: &str) -> Result<Vec<(String, TASK_STATE)>, String> {
    let service = service()?;
    let Some(folder) = folder(&service, path)? else {
        return Ok(vec![]);
    };
    let mut out = vec![];
    unsafe {
        let tasks = folder
            .GetTasks(TASK_ENUM_HIDDEN.0)
            .map_err(|e| com("list tasks", e))?;
        let count = tasks.Count().map_err(|e| com("count tasks", e))?;
        for i in 1..=count {
            let t = tasks
                .get_Item(&VARIANT::from(i))
                .map_err(|e| com("read task", e))?;
            let name = t.Name().map_err(|e| com("task name", e))?.to_string();
            let state = t.State().map_err(|e| com("task state", e))?;
            out.push((name, state));
        }
    }
    Ok(out)
}

pub fn set_enabled(path: &str, name: &str, enabled: bool) -> Result<(), String> {
    let Some(t) = task(path, name)? else {
        return Err(format!("task {path}\\{name} not found"));
    };
    let flag = if enabled { VARIANT_TRUE } else { VARIANT_FALSE };
    unsafe { t.SetEnabled(flag) }.map_err(|e| com(&format!("enable/disable {name}"), e))
}

pub fn exists() -> Result<bool, String> {
    Ok(task(FOLDER, NAME)?.is_some())
}

pub fn state() -> Result<Option<i32>, String> {
    match task(FOLDER, NAME)? {
        None => Ok(None),
        Some(t) => Ok(Some(
            unsafe { t.State() }.map_err(|e| com("task state", e))?.0,
        )),
    }
}

pub fn stop() -> Result<(), String> {
    if let Some(t) = task(FOLDER, NAME)? {
        unsafe { t.Stop(0) }.map_err(|e| com("stop task", e))?;
    }
    Ok(())
}

/// Registers (or replaces) \nts-time\Sync from task XML, running as SYSTEM.
pub fn register(xml: &str) -> Result<(), String> {
    let service = service()?;
    let folder = match folder(&service, FOLDER)? {
        Some(f) => f,
        None => {
            let root = folder(&service, r"\")?.ok_or("Task Scheduler has no root folder")?;
            unsafe { root.CreateFolder(&BSTR::from(&FOLDER[1..]), &VARIANT::default()) }
                .map_err(|e| com("create folder \\nts-time", e))?
        }
    };
    let none = VARIANT::default();
    unsafe {
        folder.RegisterTask(
            &BSTR::from(NAME),
            &BSTR::from(xml),
            TASK_CREATE_OR_UPDATE.0,
            &VARIANT::from(BSTR::from("S-1-5-18")),
            &none,
            TASK_LOGON_SERVICE_ACCOUNT,
            &none,
        )
    }
    .map_err(|e| com("register \\nts-time\\Sync", e))?;
    Ok(())
}

/// Deletes \nts-time\Sync, and the folder when nothing else is in it.
pub fn delete() -> Result<(), String> {
    let service = service()?;
    let Some(folder) = folder(&service, FOLDER)? else {
        return Ok(());
    };
    match unsafe { folder.DeleteTask(&BSTR::from(NAME), 0) } {
        Ok(()) => {}
        Err(e) if matches!(e.code().0 as u32, 0x8007_0002 | 0x8007_0003) => {}
        Err(e) => return Err(com("delete \\nts-time\\Sync", e)),
    }
    if let Some(root) = folder_if_empty(&service)? {
        let _ = unsafe { root.DeleteFolder(&BSTR::from(&FOLDER[1..]), 0) };
    }
    Ok(())
}

fn folder_if_empty(service: &ITaskService) -> Result<Option<ITaskFolder>, String> {
    let Some(f) = folder(service, FOLDER)? else {
        return Ok(None);
    };
    let tasks = unsafe { f.GetTasks(TASK_ENUM_HIDDEN.0) }.map_err(|e| com("list tasks", e))?;
    let subfolders = unsafe { f.GetFolders(0) }.map_err(|e| com("list folders", e))?;
    let empty = unsafe { tasks.Count() }.unwrap_or(1) == 0
        && unsafe { subfolders.Count() }.unwrap_or(1) == 0;
    if !empty {
        return Ok(None);
    }
    folder(service, r"\")
}

/// How the run started by `run_and_wait` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The run is over: the task's last result, which is the program's exit code or, when the
    /// program could not be started, a Task Scheduler or Windows error code.
    Finished(i32),
    /// Still queued or running when the wait ran out, or Task Scheduler has not recorded the
    /// run as started: no result for this run yet.
    StillRunning,
}

/// Starts the task now and waits up to `limit` for that run to end. The run is followed
/// through the instance Task Scheduler returns for it, so a run that is still queued is
/// waited for, not taken for finished.
pub fn run_and_wait(limit: std::time::Duration) -> Result<RunOutcome, String> {
    let t = task(FOLDER, NAME)?.ok_or("task \\nts-time\\Sync not found")?;
    // A result is this run's only if the last run time moved on from before the start.
    let started_before = unsafe { t.LastRunTime() }.unwrap_or(0.0);
    let instance = unsafe { t.Run(&VARIANT::default()) }.map_err(|e| com("run task", e))?;
    let deadline = std::time::Instant::now() + limit;
    // Give the scheduler a moment to move the task out of Ready.
    std::thread::sleep(std::time::Duration::from_secs(2));
    loop {
        // The instance stops answering once its run is over. The registered task's own state
        // is checked too, in case the instance reports a state before the run has started.
        let instance_active = unsafe { instance.Refresh() }.is_ok()
            && unsafe { instance.State() }.is_ok_and(|s| matches!(s.0, QUEUED | RUNNING));
        let task_active = unsafe { t.State() }.is_ok_and(|s| matches!(s.0, QUEUED | RUNNING));
        if !instance_active && !task_active {
            break;
        }
        if std::time::Instant::now() >= deadline {
            return Ok(RunOutcome::StillRunning);
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if unsafe { t.LastRunTime() }.unwrap_or(0.0) == started_before {
        return Ok(RunOutcome::StillRunning);
    }
    unsafe { t.LastTaskResult() }
        .map(RunOutcome::Finished)
        .map_err(|e| com("last result", e))
}

/// Task Scheduler's informational results (SCHED_S_*), such as "has not yet run" (0x41303)
/// or "is still running" (0x41301): not an outcome of the run.
pub fn is_scheduler_status(result: i32) -> bool {
    (0x0004_1300..=0x0004_13FF).contains(&result)
}

/// What the installed task was registered with: its `--servers` (`None`: the defaults) and
/// how often it runs, in minutes. `None` when there is no task. Needs elevation.
pub fn installed_settings() -> Result<Option<(Option<String>, u32)>, String> {
    let Some(t) = task(FOLDER, NAME)? else {
        return Ok(None);
    };
    let xml = unsafe { t.Xml() }
        .map_err(|e| com("read task \\nts-time\\Sync", e))?
        .to_string();
    settings_in(&xml).map(Some)
}

/// The `--servers` and interval in a task's XML, as Task Scheduler gives it back.
fn settings_in(xml: &str) -> Result<(Option<String>, u32), String> {
    let element = |name: &str| -> Option<String> {
        let open = format!("<{name}>");
        let start = xml.find(&open)? + open.len();
        let end = xml[start..].find('<')? + start;
        Some(xml_unescape(&xml[start..end]))
    };
    let interval = element("Interval").ok_or("the installed task has no repeat interval")?;
    let minutes = minutes_in(&interval)
        .filter(|m| (1..=1440).contains(m))
        .ok_or_else(|| {
            format!("the installed task's interval {interval} is not 1 to 1440 minutes")
        })?;
    let arguments = element("Arguments").ok_or("the installed task has no arguments")?;
    let words = split_arguments(&arguments);
    let servers = match words.iter().position(|w| w == "--servers") {
        Some(i) => Some(
            words
                .get(i + 1)
                .filter(|v| !v.starts_with("--"))
                .ok_or("the installed task's --servers has no value")?
                .clone(),
        ),
        // Mentioned but not as a word of its own: unreadable, so not the defaults either.
        None if arguments.contains("--servers") => {
            return Err(format!(
                "cannot read --servers in the installed task's arguments: {arguments}"
            ));
        }
        None => None,
    };
    Ok((servers, minutes))
}

/// Command-line words as the task's arguments hold them: split at spaces outside double
/// quotes, the quotes dropped. Enough for what setup (and 0.1.0's install.ps1, which quoted
/// every word after --log) wrote; neither puts a quote inside a word.
fn split_arguments(text: &str) -> Vec<String> {
    let (mut words, mut word, mut quoted, mut any) = (vec![], String::new(), false, false);
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ' ' | '\t' if !quoted => {
                if any {
                    words.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

/// Whole minutes in a duration as Task Scheduler writes one: PT15M, PT1H30M, P1D. `None` for
/// anything else (months, seconds, fractions).
fn minutes_in(duration: &str) -> Option<u32> {
    let (mut total, mut number, mut in_time, mut any) = (0u64, None::<u64>, false, false);
    for c in duration.strip_prefix('P')?.chars() {
        let unit = match c {
            '0'..='9' => {
                let digit = u64::from(c as u8 - b'0');
                number = Some(number.unwrap_or(0).checked_mul(10)?.checked_add(digit)?);
                continue;
            }
            'T' if !in_time && number.is_none() => {
                in_time = true;
                continue;
            }
            'D' if !in_time => 1440,
            'H' if in_time => 60,
            'M' if in_time => 1,
            _ => return None,
        };
        total = total.checked_add(number.take()?.checked_mul(unit)?)?;
        any = true;
    }
    if number.is_some() || !any {
        return None;
    }
    u32::try_from(total).ok()
}

fn xml_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The same task 0.1.0's install.ps1 registered: SYSTEM, at boot (after 1 min) and every
/// `interval_minutes`, at most one instance, 30 min limit, also on battery.
pub fn definition(
    command: &str,
    arguments: &str,
    interval_minutes: u32,
    start_utc: &str,
    enabled: bool,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Sets the clock from NTS-authenticated time servers (nts-time). Undo: Settings &gt; Apps &gt; nts-time, or nts-time.exe uninstall</Description>
    <URI>\nts-time\Sync</URI>
  </RegistrationInfo>
  <Triggers>
    <BootTrigger>
      <Enabled>true</Enabled>
      <Delay>PT1M</Delay>
    </BootTrigger>
    <TimeTrigger>
      <Repetition>
        <Interval>PT{interval_minutes}M</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
      <StartBoundary>{start_utc}</StartBoundary>
      <Enabled>true</Enabled>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT30M</ExecutionTimeLimit>
    <Enabled>{enabled}</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        xml_escape(command),
        xml_escape(arguments)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_escapes_paths_and_carries_the_schedule() {
        let x = definition(
            r"C:\Program Files\nts-time\nts-time.exe",
            r#"--apply --log "C:\ProgramData\nts-time\runs.jsonl" & <x>"#,
            15,
            "2026-11-29T10:01:00Z",
            false,
        );
        assert!(x.contains(r"<Command>C:\Program Files\nts-time\nts-time.exe</Command>"));
        assert!(
            x.contains("--log &quot;C:\\ProgramData\\nts-time\\runs.jsonl&quot; &amp; &lt;x&gt;")
        );
        assert!(x.contains("<Interval>PT15M</Interval>"));
        assert!(x.contains("<UserId>S-1-5-18</UserId>"));
        assert!(x.contains("<Delay>PT1M</Delay>"));
        assert!(x.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(x.contains("<Enabled>false</Enabled>\n  </Settings>"));
    }

    #[test]
    fn an_installed_tasks_servers_and_interval_are_read_back() {
        let args = r#"--apply --log "C:\ProgramData\nts-time\runs.jsonl" --servers "a.example=one,b.example=two""#;
        let x = definition(
            r"C:\Program Files\nts-time\nts-time.exe",
            args,
            30,
            "2026-11-29T10:01:00Z",
            false,
        );
        assert_eq!(
            settings_in(&x).unwrap(),
            (Some("a.example=one,b.example=two".to_string()), 30)
        );
        // The defaults: no --servers.
        let x = definition(
            "nts-time.exe",
            r#"--apply --log "C:\x\runs.jsonl""#,
            15,
            "2026-11-29T10:01:00Z",
            false,
        );
        assert_eq!(settings_in(&x).unwrap(), (None, 15));
        // How Task Scheduler gives intervals back (it rewrites PT60M as PT1H).
        for (d, m) in [
            ("PT15M", 15),
            ("PT1H", 60),
            ("PT1H30M", 90),
            ("P1D", 1440),
            ("PT1440M", 1440),
        ] {
            assert_eq!(minutes_in(d), Some(m), "{d}");
        }
        for d in ["", "P", "PT", "P1M", "PT30S", "PT1.5H", "15", "PT15"] {
            assert_eq!(minutes_in(d), None, "{d}");
        }
        let two_days = x.replace("PT15M", "P2D");
        assert!(settings_in(&two_days).is_err());
        // 0.1.0's install.ps1 quoted the option too.
        let old = definition(
            "nts-time.exe",
            r#"--apply --log "C:\x\runs.jsonl" "--servers" "a.example=one,b.example=two""#,
            15,
            "2026-11-29T10:01:00Z",
            false,
        );
        assert_eq!(
            settings_in(&old).unwrap().0.as_deref(),
            Some("a.example=one,b.example=two")
        );
        // Present but not readable: an error, never the defaults.
        let odd = definition(
            "nts-time.exe",
            r#"--apply --servers=a.example=one"#,
            15,
            "2026-11-29T10:01:00Z",
            false,
        );
        assert!(settings_in(&odd).is_err());
        let empty = definition(
            "nts-time.exe",
            r#"--apply --servers"#,
            15,
            "2026-11-29T10:01:00Z",
            false,
        );
        assert!(settings_in(&empty).is_err());
    }

    #[test]
    fn windows_time_tasks_are_readable_as_numbers() {
        // Read-only, and the same on every display language.
        let tasks = list(r"\Microsoft\Windows\Time Synchronization").unwrap();
        assert!(
            tasks.iter().any(|(n, _)| n == "SynchronizeTime"),
            "{tasks:?}"
        );
        assert!(list(r"\nts-time-no-such-folder").unwrap().is_empty());
    }
}
