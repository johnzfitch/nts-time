//! Plain-language results, the run log as setup and the status window read it, and
//! timestamps.

use crate::runlog::civil;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// An error message as a sentence on its own: capital first letter, full stop.
pub(super) fn sentence(e: &str) -> String {
    let mut chars = e.trim().chars();
    let mut s: String = match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

/// "8 of 8 agree, to within ±3.1 ms", from a run record.
pub(super) fn servers_summary(v: &serde_json::Value) -> Option<String> {
    let servers = v["servers"].as_array()?;
    // A run that stopped before asking any (see the run's action): nothing to say about them.
    if servers.is_empty() {
        return None;
    }
    let responded = servers.iter().filter(|s| !s["best"].is_null()).count();
    let agree = v["selection"]["truechimers"].as_array().map_or(0, Vec::len);
    if responded == 0 {
        return Some("none answered".into());
    }
    let silent = servers.len() - responded;
    let mut text = if silent == 0 {
        format!("{agree} of {responded} agree")
    } else {
        format!("{agree} of {responded} that answered agree ({silent} did not answer)")
    };
    let selection = &v["selection"];
    let interval = selection["interval"]
        .as_array()
        .and_then(|i| match i.as_slice() {
            [low, high] => Some([low.as_f64()?, high.as_f64()?]),
            _ => None,
        });
    if let Some(offset) = selection["offset"].as_f64()
        && let Some(s) = spread(interval, offset)
    {
        text.push_str(&format!(", to within ±{}", amount(s)));
    }
    Some(text)
}

/// How far the true correction can be from `offset`, either way, given where the agreeing
/// servers' intervals overlap: what is left to know once the clock has moved by `offset`.
/// This is agreement with the servers, not a measured distance from UTC: network paths that
/// are slower one way than the other, and errors the servers share, are not in it.
pub(super) fn spread(interval: Option<[f64; 2]>, offset: f64) -> Option<f64> {
    let [low, high] = interval?;
    if !(low.is_finite() && high.is_finite() && offset.is_finite()) {
        return None;
    }
    Some((offset - low).max(high - offset).max(0.0))
}

/// 0.0059 -> "5.9 ms", 3.2 -> "3.2 s", 7200 -> "2.0 h".
pub(super) fn amount(seconds: f64) -> String {
    let a = seconds.abs();
    if a < 1.0 {
        format!("{:.1} ms", a * 1e3)
    } else if a < 120.0 {
        format!("{a:.1} s")
    } else if a < 7_200.0 {
        format!("{:.0} min", a / 60.0)
    } else if a < 172_800.0 {
        format!("{:.1} h", a / 3_600.0)
    } else {
        format!("{:.1} days", a / 86_400.0)
    }
}

/// `amount` with its sign: "+6.0 ms", "-2.0 s".
fn signed(seconds: f64) -> String {
    let sign = if seconds < 0.0 { '-' } else { '+' };
    format!("{sign}{}", amount(seconds))
}

/// `offset` is the correction the servers ask for: negative means the clock is ahead.
/// `spread` is how sure they are of it (see [`spread`]).
pub(super) fn clock_error(offset: f64, spread: Option<f64>) -> String {
    if offset.abs() < ACCURATE {
        return match spread {
            Some(s) => format!(
                "this PC's clock already matches them, to within ±{}",
                amount(s)
            ),
            None => "this PC's clock already matches them".into(),
        };
    }
    let direction = if offset < 0.0 { "ahead" } else { "behind" };
    let within = spread.map_or(String::new(), |s| format!(" (±{})", amount(s)));
    format!("this PC's clock is {} {direction}{within}", amount(offset))
}

/// Below this a correction is reported as no correction rather than as "0.0 ms".
pub(super) const ACCURATE: f64 = 0.000_1;

fn run_spread(run: &crate::Run, offset: f64) -> Option<f64> {
    spread(run.selection.interval, offset)
}

pub(super) fn check_summary(run: &crate::Run) -> String {
    let responded = run.servers.iter().filter(|s| s.best.is_some()).count();
    let silent = run.servers.len() - responded;
    let agree = run.selection.truechimers.len();
    // Servers that did not answer are not disagreeing; say which is which.
    let who = if silent == 0 {
        format!("{agree} of {responded} agree")
    } else {
        format!("{agree} of {responded} that answered agree ({silent} did not answer)")
    };
    match run.selection.offset {
        Some(o) => format!("{who}; {}", clock_error(o, run_spread(run, o))),
        None => who,
    }
}

pub(super) fn check_failure(run: &crate::Run, code: i32, max_offset: f64) -> String {
    let responded = run.servers.iter().filter(|s| s.best.is_some()).count();
    match (code, run.selection.offset) {
        (3, Some(o)) => format!(
            "the time servers agree that {}, more than the {} nts-time corrects on its own; set the date and time by hand first",
            clock_error(o, run_spread(run, o)),
            amount(max_offset)
        ),
        (2, _) if responded == 0 => {
            "no time server answered; check the internet connection (nts-time needs TCP port 4460 and UDP port 123)".to_string()
        }
        (2, _) => format!(
            "the time servers did not agree well enough ({})",
            run.selection.reason
        ),
        _ => run.action.clone(),
    }
}

/// One line of runs.jsonl in words, such as "clock corrected by 6.9 ms, gradually over 14 s".
/// Whether the run set the clock (or found it accurate), rather than refusing to.
pub(super) fn corrected(v: &serde_json::Value) -> bool {
    v["action_detail"]["kind"]
        .as_str()
        .is_some_and(|k| k != "slew-then-stopped")
}

pub(super) fn describe_run(v: &serde_json::Value) -> String {
    let detail = &v["action_detail"];
    let requested = detail["requested"].as_f64().unwrap_or(0.0);
    let action = v["action"].as_str().unwrap_or("");
    match detail["kind"].as_str() {
        Some("step") => format!("clock corrected by {} (set directly)", amount(requested)),
        Some("slew-failed-then-step") => format!(
            "clock corrected by {} (set directly: the gradual correction did not move it as asked)",
            amount(requested)
        ),
        // Not "corrected partly": the clock may have moved the other way, or by far more
        // than asked, when something else moved it.
        Some("slew-then-stopped") => format!(
            "not corrected: a gradual correction of {} stopped after the clock moved {}: {}",
            signed(requested),
            signed(detail["achieved"].as_f64().unwrap_or(0.0)),
            crate::printable(action.strip_prefix("failed: ").unwrap_or(action))
        ),
        Some(_) if requested.abs() < ACCURATE => {
            "clock already matched the time servers; nothing to correct".into()
        }
        Some(_) => format!(
            "clock corrected by {}, gradually over {:.0} s",
            amount(requested),
            detail["slew_seconds"].as_f64().unwrap_or(0.0)
        ),
        None if action.starts_with("refused: no agreement") => {
            "not corrected, the time servers did not agree; it tries again at the next run".into()
        }
        None if action.starts_with("skipped: another") => {
            "not corrected, another nts-time run was changing the clock; it tries again at the next run".into()
        }
        None if action.starts_with("refused: offset") => {
            "not corrected, the clock is off by more than nts-time corrects on its own".into()
        }
        None => crate::printable(action),
    }
}

/// A run that seems to start this far in the future still counts as just now: the clock may
/// have been set back a little since, by that run itself for one.
const FUTURE_TOLERANCE: f64 = 120.0;

/// Seconds since a runs.jsonl line's run finished, by this PC's clock: by the clock as the
/// run left it (`finished_unix`), so a run that set the clock forward an hour does not look
/// an hour old; by when it started for a line from before that was recorded. `None` when
/// the line has neither, or one so far ahead of now that the clock must have been set back
/// since: how long ago it ran is then unknown.
pub(super) fn age(v: &serde_json::Value) -> Option<f64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let when = v["finished_unix"]
        .as_f64()
        .or_else(|| v["started_unix"].as_f64())?;
    let age = now - when;
    (age.is_finite() && age >= -FUTURE_TOLERANCE).then_some(age.max(0.0))
}

/// "3 minutes ago" for a runs.jsonl line.
pub(super) fn ago(v: &serde_json::Value) -> String {
    let Some(age) = age(v) else {
        return "time unknown".into();
    };
    let secs = age as u64;
    let (n, unit) = match secs {
        0..60 => return "just now".into(),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// runs.jsonl gets a line per run and holds up to a month of them: read the end only, this
/// much to start with...
pub(super) const LOG_WINDOW: u64 = 64 * 1024;
/// ...and at most this much, for a run with many servers and samples: a line for 32 servers
/// with 8 samples each is about 80 KB.
pub(super) const LOG_WINDOW_MAX: u64 = 16 * 1024 * 1024;

/// The whole lines at the end of `log`: those in the last `LOG_WINDOW` bytes, or as far back
/// as it takes (up to `LOG_WINDOW_MAX`) to have at least one, however long it is. Never the
/// line cut by the window's start, nor one still being written (no newline yet).
pub(super) fn tail_lines(log: &Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(log) else {
        return vec![];
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return vec![];
    };
    let mut window = LOG_WINDOW;
    loop {
        let from = len.saturating_sub(window);
        let mut bytes = vec![];
        if f.seek(SeekFrom::Start(from)).is_err()
            || (&mut f).take(window).read_to_end(&mut bytes).is_err()
        {
            return vec![];
        }
        let text = String::from_utf8_lossy(&bytes);
        let complete = text.rfind('\n').map_or("", |end| &text[..end]);
        let mut lines: Vec<String> = complete.lines().map(str::to_string).collect();
        if from > 0 && !lines.is_empty() {
            // Begins before the window, or exactly at its start: which, is unknown.
            lines.remove(0);
        }
        if !lines.is_empty() || from == 0 || window >= LOG_WINDOW_MAX {
            return lines;
        }
        window = (window * 4).min(LOG_WINDOW_MAX);
    }
}

/// The newest line of runs.jsonl.
pub(super) fn last_run(log: &Path) -> Option<serde_json::Value> {
    tail_lines(log)
        .iter()
        .rev()
        .find_map(|l| serde_json::from_str(l).ok())
}

/// The log's last whole line, to tell later lines from it (see [`run_after`]).
pub(super) fn last_line(log: &Path) -> Option<String> {
    tail_lines(log).pop()
}

/// The first run record the log got after `before`, its last line when the run was started
/// (`None`: it had none). By the log's own lines, not by start times: a run that set the
/// clock back leaves a record that starts "later" than a run after it. When `before` is no
/// longer there, the run closed off the month (see `crate::runlog`) and the log holds only
/// lines written since.
pub(super) fn run_after(log: &Path, before: Option<&str>) -> Option<serde_json::Value> {
    lines_after(tail_lines(log), before)
        .iter()
        .find_map(|l| serde_json::from_str(l).ok())
}

fn lines_after(mut lines: Vec<String>, before: Option<&str>) -> Vec<String> {
    if let Some(i) = before.and_then(|b| lines.iter().rposition(|l| l == b)) {
        lines.drain(..=i);
    }
    lines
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
pub(super) fn utc_task_boundary(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, _) = civil(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

pub(super) fn compact_timestamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, _) = civil(t);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
    fn results_are_described_in_plain_words() {
        assert_eq!(amount(-0.005_89), "5.9 ms");
        assert_eq!(amount(3.24), "3.2 s");
        assert_eq!(amount(600.0), "10 min");
        assert_eq!(amount(86_400.0), "24.0 h");
        assert_eq!(
            clock_error(-0.0059, None),
            "this PC's clock is 5.9 ms ahead"
        );
        assert_eq!(
            clock_error(2.5, Some(0.0031)),
            "this PC's clock is 2.5 s behind (±3.1 ms)"
        );
        assert_eq!(
            clock_error(0.000_04, Some(0.0042)),
            "this PC's clock already matches them, to within ±4.2 ms"
        );
        // The far edge of the overlap, either side of the correction.
        assert_eq!(spread(Some([-0.010, 0.002]), -0.004), Some(0.006));
        assert_eq!(spread(Some([-0.010, 0.002]), 0.0), Some(0.010));
        assert_eq!(spread(None, 0.0), None);
        assert_eq!(spread(Some([f64::NAN, 0.0]), 0.0), None);
        let tiny = serde_json::json!({
            "action": "slewed clock by +0.000040 s",
            "action_detail": {"kind": "slew", "requested": 0.000_04, "slew_seconds": 0.1}
        });
        assert_eq!(
            describe_run(&tiny),
            "clock already matched the time servers; nothing to correct"
        );

        let slew = serde_json::json!({
            "action": "slewed clock by -0.006941 s over 13.9 s at 500.0 ppm (measured -0.006938 s)",
            "action_detail": {"kind": "slew", "requested": -0.006941, "slew_seconds": 13.9}
        });
        assert_eq!(
            describe_run(&slew),
            "clock corrected by 6.9 ms, gradually over 14 s"
        );
        let step = serde_json::json!({
            "action": "stepped clock by +3.000000 s",
            "action_detail": {"kind": "step", "requested": 3.0}
        });
        assert_eq!(
            describe_run(&step),
            "clock corrected by 3.0 s (set directly)"
        );
        let refused = serde_json::json!({"action": "refused: no agreement", "action_detail": null});
        assert!(
            describe_run(&refused).starts_with("not corrected, the time servers did not agree")
        );
        // A slew that moved the clock and then stopped: on record, and not "corrected".
        let stopped = serde_json::json!({
            "action": "failed: after the slew the clock is still off by -2.000000 s, over --max-offset 1",
            "action_detail": {"kind": "slew-then-stopped", "requested": 0.006, "achieved": 0.002}
        });
        assert!(!corrected(&stopped));
        assert!(corrected(&step));
        let said = describe_run(&stopped);
        assert_eq!(
            said,
            "not corrected: a gradual correction of +6.0 ms stopped after the clock moved +2.0 ms: after the slew the clock is still off by -2.000000 s, over --max-offset 1"
        );
        // The other way, by far more: said as it is, with signs, never as a part done.
        let jumped = serde_json::json!({
            "action": "failed: the clock moved +3600.001000 s during a slew that could move it 0.001000 s: something else moved it",
            "action_detail": {"kind": "slew-then-stopped", "requested": 0.001, "achieved": 3600.001}
        });
        let said = describe_run(&jumped);
        assert!(
            said.starts_with("not corrected: a gradual correction of +1.0 ms stopped after the clock moved +60 min:"),
            "{said}"
        );

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now - 5.0})),
            "just now"
        );
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now - 61.0})),
            "1 minute ago"
        );
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now - 7_300.0})),
            "2 hours ago"
        );
        // Set back a little since (by that run's own step, say): still just now.
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now + 30.0})),
            "just now"
        );
        // Set back by more, or no start time: unknown, not "just now".
        assert_eq!(
            ago(&serde_json::json!({"started_unix": now + 3_600.0})),
            "time unknown"
        );
        assert_eq!(ago(&serde_json::json!({})), "time unknown");
        assert_eq!(age(&serde_json::json!({"started_unix": "x"})), None);
        // Codex's case: a run that stepped the clock an hour forward started "an hour ago"
        // by the corrected clock, but finished just now.
        let stepped =
            serde_json::json!({"started_unix": now - 3_600.0, "finished_unix": now - 2.0});
        assert_eq!(ago(&stepped), "just now");
    }

    #[test]
    fn window_text_reads_as_sentences() {
        assert_eq!(
            sentence("the scheduled task could not run nts-time"),
            "The scheduled task could not run nts-time."
        );
        assert_eq!(sentence("Done."), "Done.");
        assert_eq!(sentence(""), "");
        let run = |answered: &[bool], agree: usize| {
            serde_json::json!({
                "servers": answered.iter().map(|&a| serde_json::json!({
                    "best": if a { serde_json::json!({"offset": 0.0}) } else { serde_json::Value::Null }
                })).collect::<Vec<_>>(),
                "selection": { "truechimers": vec!["x"; agree] },
            })
        };
        assert_eq!(
            servers_summary(&run(&[true; 8], 8)).unwrap(),
            "8 of 8 agree"
        );
        assert_eq!(
            servers_summary(&run(&[true, true, true, false], 3)).unwrap(),
            "3 of 3 that answered agree (1 did not answer)"
        );
        assert_eq!(
            servers_summary(&run(&[false, false], 0)).unwrap(),
            "none answered"
        );
        // A run that stopped before asking any server: no row at all, never "none answered".
        assert_eq!(servers_summary(&run(&[], 0)), None);
        let mut agreed = run(&[true; 8], 8);
        agreed["selection"]["offset"] = serde_json::json!(-0.004);
        agreed["selection"]["interval"] = serde_json::json!([-0.010, 0.002]);
        assert_eq!(
            servers_summary(&agreed).unwrap(),
            "8 of 8 agree, to within ±6.0 ms"
        );
    }

    #[test]
    fn only_the_runs_log_lines_that_matter_are_read() {
        let path =
            std::env::temp_dir().join(format!("nts-time-runs-test-{}.jsonl", std::process::id()));
        let line = |n: u32| {
            format!(
                "{{\"n\":{n},\"started_unix\":{n}.5,\"pad\":\"{}\"}}\n",
                "x".repeat(200)
            )
        };
        let mut text = String::new();
        for n in 0..1000 {
            text.push_str(&line(n));
        }
        std::fs::write(&path, &text).unwrap();
        assert_eq!(last_run(&path).unwrap()["n"], 999);
        let before = last_line(&path);
        // What a new run appends, not an older line.
        assert!(run_after(&path, before.as_deref()).is_none());
        let mut more = text.clone();
        more.push_str(&line(1000));
        // A line still being written does not count yet.
        more.push_str("{\"n\":10");
        std::fs::write(&path, &more).unwrap();
        assert_eq!(run_after(&path, before.as_deref()).unwrap()["n"], 1000);
        // A run that started a new log (a new month) is found too.
        std::fs::write(&path, line(1001)).unwrap();
        assert_eq!(run_after(&path, before.as_deref()).unwrap()["n"], 1001);
        // Codex's case: the newest record is from an earlier run that set the clock back, so
        // it "started" after this setup did. With no new line it is not taken for this run's.
        let ahead = "{\"n\":3000,\"started_unix\":99999999999.5}\n";
        std::fs::write(&path, text.clone() + ahead).unwrap();
        let before = last_line(&path);
        assert!(run_after(&path, before.as_deref()).is_none());
        // An empty log before: the first line is the run's.
        std::fs::write(&path, line(1)).unwrap();
        assert_eq!(run_after(&path, None).unwrap()["n"], 1);
        std::fs::write(&path, &more).unwrap();
        assert_eq!(last_run(&path).unwrap()["n"], 1000);
        // A last record longer than the first window (many servers, many samples) is read
        // whole, not lost; alone in the log, too.
        let long = format!(
            "{{\"n\":2000,\"started_unix\":2000.5,\"pad\":\"{}\"}}\n",
            "y".repeat(80 * 1024)
        );
        std::fs::write(&path, text.clone() + &long).unwrap();
        assert_eq!(last_run(&path).unwrap()["n"], 2000);
        std::fs::write(&path, &long).unwrap();
        assert_eq!(last_run(&path).unwrap()["n"], 2000);
        let _ = std::fs::remove_file(&path);
        assert!(last_run(&path).is_none());
    }

    #[test]
    fn servers_that_did_not_answer_are_not_counted_as_disagreeing() {
        let server = |host: &str, answered: bool| crate::ServerResult {
            host: host.into(),
            group: host.into(),
            ke_ms: None,
            ntp_server: None,
            samples: vec![],
            sample_errors: vec![],
            address_errors: vec![],
            best: answered.then(|| crate::nts::Sample {
                t1_unix_ns: 0,
                t2_rel: 0.0,
                t3_rel: 0.0,
                t4_rel: 0.0,
                offset: -0.0059,
                delay: 0.01,
                stratum: 1,
                root_delay: 0.0,
                root_dispersion: 0.0,
            }),
            error: (!answered).then(|| "NTS-KE connect timed out".into()),
        };
        let run = |servers: Vec<crate::ServerResult>| {
            let selection = crate::select(&servers, 3);
            crate::Run {
                version: "test",
                started_unix: 0.0,
                finished_unix: 0.0,
                apply: false,
                servers,
                selection,
                action: String::new(),
                action_detail: None,
                log_rotation: None,
            }
        };
        let all = run(["a", "b", "c", "d"].map(|h| server(h, true)).into());
        assert_eq!(
            check_summary(&all),
            "4 of 4 agree; this PC's clock is 5.9 ms ahead (±7.0 ms)"
        );
        let two_silent = run(vec![
            server("a", true),
            server("b", true),
            server("c", true),
            server("d", false),
            server("e", false),
        ]);
        assert_eq!(
            check_summary(&two_silent),
            "3 of 3 that answered agree (2 did not answer); this PC's clock is 5.9 ms ahead (±7.0 ms)"
        );
    }
}
