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
