//! The run log (`--log`): one JSON line per run, appended.
//!
//! The log is closed off once a month (UTC), and early once it passes `ROTATE_BYTES`: it is
//! renamed to `<stem>-YYYY-MM.jsonl` (the month of its first run) and compressed into
//! `<stem>-YYYY-MM.zip` beside it, a plain zip that Explorer opens. Once the archives
//! together pass `KEEP_BYTES`, the oldest go. At about 1 MB of log a day, a month is about
//! 5 MB zipped and 1 GB keeps well over a decade.
//!
//! Every step is a rename or the creation of a new file, and each is finished by the next
//! run if this one stops part-way: a closed-off `.jsonl` without its `.zip` is compressed
//! again, and an unfinished `.zip.partial` is thrown away. Rotation never costs a run its
//! line, and one step failing does not stop the others: what went wrong is returned, and
//! the caller records it in that run's line (the scheduled task has nowhere else to say it).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

use crate::output::{open_input, open_output};

/// The live log is closed off early once it is this large.
pub(crate) const ROTATE_BYTES: u64 = 100 * 1024 * 1024;
/// The archives together are kept under this.
pub(crate) const KEEP_BYTES: u64 = 1024 * 1024 * 1024;

/// How long a run waits for another to finish with the log: closing off a month and
/// zipping it takes seconds at most.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Held while this process rotates the log or appends to it; released on drop.
pub(crate) struct LogLock(#[allow(dead_code)] crate::clocklock::ClockLock);

/// For `<log>.lock` in nts-time's data folder: SYSTEM and Administrators, nothing
/// inherited. Not readable by other users, as files in that folder otherwise are: anyone
/// who could open it could hold it and keep every run from logging. Setup trusts nothing
/// else there.
const LOCK_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// The permissions a log's lock is made with, by where the log is, never by who happens to
/// make it first: in the data folder (`data_dir`), [`LOCK_SDDL`]; anywhere else, the
/// folder's own (`None`, inherited), so whoever may write that log may lock it, elevated or
/// not, and who that is stays the folder owner's choice. The data folder however it is
/// spelled (`C:\PROGRA~3\nts-time`, a junction to it): by identity once it exists, by path
/// before.
fn lock_sddl(log_dir: &Path, data_dir: Option<&Path>) -> Option<&'static str> {
    use crate::install::os::{same_file, same_path};
    data_dir
        .is_some_and(|d| same_path(log_dir, d) || same_file(log_dir, d))
        .then_some(LOCK_SDDL)
}

/// One writer of a log at a time, from rotation to the appended line. The clock lock does
/// not cover that: dry runs and a run skipped for the clock lock write to the log without
/// it, and two writers at once could interleave a line, or append to a log another is
/// zipping and lose the line. The lock is a file beside the log, `<log>.lock`, held open
/// with no sharing (see `clocklock::hold`).
pub(crate) fn lock(path: &Path, wait: Duration) -> Result<LogLock, String> {
    let data_dir = crate::install::Paths::new().ok().map(|p| p.data_dir);
    lock_with(path, wait, data_dir.as_deref())
}

/// `lock`, with nts-time's data folder given.
fn lock_with(path: &Path, wait: Duration, data_dir: Option<&Path>) -> Result<LogLock, String> {
    use crate::clocklock::{Acquired, hold};
    let lock_path = with_suffix(path, ".lock");
    let log_dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let sddl = lock_sddl(log_dir, data_dir);
    if sddl.is_some() {
        // nts-time's data folder: never made here (only setup and a run about to change the
        // clock make it, with its own permissions; anything else would leave one the user
        // owns, which setup refuses), and written only once trusted, as the clock lock does
        // it: a folder or junction someone else put there is never written through.
        if std::fs::symlink_metadata(log_dir).is_err() {
            return Err(format!(
                "cannot lock log {}: nts-time's data folder {} is not there",
                path.display(),
                log_dir.display()
            ));
        }
        crate::install::acl::Checker::default()
            .assert_trusted_item(log_dir, true)
            .map_err(|e| format!("not writing log {}: {e}", path.display()))?;
    } else if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match hold(&lock_path, wait, sddl) {
        Ok(Acquired::Held(held)) => Ok(LogLock(held)),
        Ok(Acquired::Busy) => Err(format!(
            "another nts-time run kept {} busy for {} s; this run's line was not written",
            path.display(),
            wait.as_secs()
        )),
        Ok(Acquired::NotInstalled) => Err(format!(
            "cannot lock log {}: its folder is missing",
            path.display()
        )),
        Err(e) => Err(format!("cannot lock log {}: {e}", lock_path.display())),
    }
}

/// Before a run's line is appended to the log at `path`: closes off an earlier month (or a
/// log past `ROTATE_BYTES`) and tidies the archives. `now` is the run's start time. Returns
/// what went wrong, if anything; the line can be appended either way.
pub(crate) fn prepare(path: &Path, now: SystemTime) -> Option<String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let problems = rotate(path, now, ROTATE_BYTES, KEEP_BYTES);
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// Appends one run's line.
pub(crate) fn append(path: &Path, line: &str) -> Result<(), String> {
    open_output(path, false)
        .and_then(|mut f| writeln!(f, "{line}"))
        .map_err(|e| format!("cannot write log {}: {e}", path.display()))
}

/// Closes off the live log if it belongs to an earlier month or has grown past
/// `rotate_bytes`, compresses every closed-off log, and drops the oldest archives past
/// `keep_bytes`. Each step is tried whatever happened to the others; returns the problems.
fn rotate(path: &Path, now: SystemTime, rotate_bytes: u64, keep_bytes: u64) -> Vec<String> {
    let (dir, stem) = match parts(path) {
        Ok(p) => p,
        Err(e) => return vec![e],
    };
    // What an earlier run left unfinished.
    let mut problems = compress_closed(&dir, &stem);

    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.is_file()
        && meta.len() > 0
    {
        let (year, month) = month_of(first_run(path).unwrap_or(now));
        let (this_year, this_month) = month_of(now);
        if (year, month) != (this_year, this_month) || meta.len() >= rotate_bytes {
            let closed = free_name(&dir, &stem, year, month);
            match move_new(path, &closed) {
                // Problems with older files are already listed.
                Ok(()) => {
                    for p in compress_closed(&dir, &stem) {
                        if !problems.contains(&p) {
                            problems.push(p);
                        }
                    }
                }
                Err(e) => problems.push(e),
            }
        }
    }
    if let Err(e) = prune(&dir, &stem, keep_bytes) {
        problems.push(e);
    }
    problems
}

/// The log's directory and file stem ("runs" for runs.jsonl).
fn parts(path: &Path) -> Result<(PathBuf, String), String> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("{}: no usable file name", path.display()))?
        .to_string();
    Ok((dir, stem))
}

/// When the log's first run started, from its first complete line. Not the file's creation
/// time: NTFS gives a file created right after another of the same name was renamed away
/// that one's creation time ("tunnelling"), which is exactly what rotation does.
fn first_run(path: &Path) -> Option<SystemTime> {
    let mut head = vec![];
    open_input(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    let end = head.iter().position(|&b| b == b'\n')?;
    let v: serde_json::Value = serde_json::from_slice(&head[..end]).ok()?;
    let secs = v["started_unix"]
        .as_f64()
        .filter(|s| s.is_finite() && *s >= 0.0)?;
    UNIX_EPOCH.checked_add(Duration::from_secs_f64(secs))
}

fn month_of(t: SystemTime) -> (i64, u32) {
    let (year, month, ..) = civil(t);
    (year, month)
}

/// `<stem>-YYYY-MM`, or `<stem>-YYYY-MM-N` when that month was already closed off (the log
/// passed `ROTATE_BYTES`), with neither a `.jsonl` nor a `.zip` of that name yet.
fn free_name(dir: &Path, stem: &str, year: i64, month: u32) -> PathBuf {
    (1..)
        .map(|n| match n {
            1 => format!("{stem}-{year:04}-{month:02}"),
            n => format!("{stem}-{year:04}-{month:02}-{n}"),
        })
        .map(|name| dir.join(name))
        // Suffixes, not with_extension: a stem with a dot of its own (`nts.runs`) would have
        // its last part taken for the extension and replaced, giving every candidate the same
        // name and this search no end.
        .find(|base| {
            !with_suffix(base, ".jsonl").exists()
                && !with_suffix(base, ".zip").exists()
                && !with_suffix(base, ".zip.partial").exists()
        })
        .map(|base| with_suffix(&base, ".jsonl"))
        .expect("an unused name")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Renames `from` to `to`, which must not exist (no replacing).
fn move_new(from: &Path, to: &Path) -> Result<(), String> {
    let (f, t) = (
        crate::install::acl::wide(from),
        crate::install::acl::wide(to),
    );
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_WRITE_THROUGH) } == FALSE {
        return Err(format!(
            "cannot rename {} to {}: {}",
            from.display(),
            to.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// The closed-off logs and archives beside the live log, oldest first: (sort key, path).
fn siblings(dir: &Path, stem: &str, extension: &str) -> Vec<((i64, u32, u32), PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut found: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let key = archive_key(&name, stem, extension)?;
            Some((key, e.path()))
        })
        .collect();
    found.sort();
    found
}

/// (year, month, n) from "<stem>-YYYY-MM[-N].<extension>"; None for any other name.
fn archive_key(name: &str, stem: &str, extension: &str) -> Option<(i64, u32, u32)> {
    let rest = name.strip_prefix(stem)?.strip_prefix('-')?;
    let rest = rest.strip_suffix(extension)?.strip_suffix('.')?;
    let mut fields = rest.split('-');
    let year = fields.next().filter(|y| y.len() == 4)?.parse().ok()?;
    let month = fields
        .next()
        .filter(|m| m.len() == 2)?
        .parse()
        .ok()
        .filter(|m| (1..=12).contains(m))?;
    let n = match fields.next() {
        None => 1,
        Some(n) => n.parse().ok().filter(|&n| n >= 2)?,
    };
    fields.next().is_none().then_some((year, month, n))
}

/// Whether a log at `path` would be taken for a closed-off month of another log beside it
/// (`office-2026-11.jsonl` for `office.jsonl`'s), which that log's rotation zips and
/// deletes. `--log` refuses such a name.
pub(crate) fn looks_like_archive(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.char_indices()
        .filter(|&(i, c)| c == '-' && i > 0)
        .any(|(i, _)| archive_key(name, &name[..i], "jsonl").is_some())
}

/// Compresses every closed-off `.jsonl` into its `.zip` and then deletes it. One that
/// cannot be is left for the next run, and the others are still done. One with a lock
/// beside it is the live log of some run (one written before `--log` refused such names):
/// left alone.
fn compress_closed(dir: &Path, stem: &str) -> Vec<String> {
    siblings(dir, stem, "jsonl")
        .into_iter()
        .filter(|(_, jsonl)| !with_suffix(jsonl, ".lock").exists())
        .filter_map(|(_, jsonl)| compress_one(&jsonl).err())
        .collect()
}

fn compress_one(jsonl: &Path) -> Result<(), String> {
    {
        let jsonl = jsonl.to_path_buf();
        let zip = jsonl.with_extension("zip");
        let partial = with_suffix(&zip, ".partial");
        let mut data = vec![];
        open_input(&jsonl)
            .and_then(|mut f| f.read_to_end(&mut data))
            .map_err(|e| format!("{}: {e}", jsonl.display()))?;
        let name = jsonl
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("runs.jsonl");
        // A .zip is only ever there complete (it is renamed into place after being
        // flushed), so a .jsonl beside one that holds exactly it was left by a run that
        // stopped just before deleting it. One the zip does not hold is some other file
        // that only has the name (another log's, say): both are kept.
        if zip.exists() {
            if !zip_holds(&zip, name, &data) {
                return Err(format!(
                    "{} is not what {} holds: both kept",
                    jsonl.display(),
                    zip.display()
                ));
            }
        } else {
            if partial.exists() {
                std::fs::remove_file(&partial)
                    .map_err(|e| format!("{}: {e}", partial.display()))?;
            }
            let modified = std::fs::metadata(&jsonl)
                .and_then(|m| m.modified())
                .unwrap_or_else(|_| SystemTime::now());
            let bytes = zip_one(name, &data, modified)?;
            {
                let mut f = open_output(&partial, true)
                    .map_err(|e| format!("{}: {e}", partial.display()))?;
                f.write_all(&bytes)
                    .and_then(|()| f.sync_all())
                    .map_err(|e| format!("{}: {e}", partial.display()))?;
            }
            move_new(&partial, &zip)?;
        }
        std::fs::remove_file(&jsonl).map_err(|e| format!("{}: {e}", jsonl.display()))?;
    }
    Ok(())
}

/// Deletes the oldest archives while together they are over `keep_bytes`; the newest one
/// always stays.
fn prune(dir: &Path, stem: &str, keep_bytes: u64) -> Result<(), String> {
    let archives = siblings(dir, stem, "zip");
    let sizes: Vec<u64> = archives
        .iter()
        .map(|(_, p)| std::fs::metadata(p).map_or(0, |m| m.len()))
        .collect();
    let mut total: u64 = sizes.iter().sum();
    for ((_, path), size) in archives
        .iter()
        .zip(&sizes)
        .take(archives.len().saturating_sub(1))
    {
        if total <= keep_bytes {
            break;
        }
        std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
        total -= size;
    }
    Ok(())
}

// ---------------------------------------------------------------- zip

/// Whether `zip`, as `zip_one` writes one, holds `data` under `name`: by the name, CRC-32 and
/// length in its local header, without inflating it. A zip that leaves those to a data
/// descriptor after the file (flag bit 3, zeros in the header) is not one `zip_one` wrote,
/// and it would seem to hold an empty file: it holds nothing here.
fn zip_holds(zip: &Path, name: &str, data: &[u8]) -> bool {
    let mut head = vec![];
    if open_input(zip)
        .and_then(|f| f.take(30 + name.len() as u64).read_to_end(&mut head))
        .is_err()
        || head.len() < 30 + name.len()
    {
        return false;
    }
    let u16_at = |i: usize| u16::from_le_bytes([head[i], head[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().expect("4 bytes"));
    u32_at(0) == 0x0403_4b50
        && u16_at(6) & 0x0008 == 0
        && u32_at(14) == crc32(data)
        && u64::from(u32_at(22)) == data.len() as u64
        && usize::from(u16_at(26)) == name.len()
        && &head[30..30 + name.len()] == name.as_bytes()
}

/// A zip archive holding one Deflate-compressed file (PKWARE APPNOTE 6.3, no ZIP64: the
/// live log is closed off long before 4 GiB).
fn zip_one(name: &str, data: &[u8], modified: SystemTime) -> Result<Vec<u8>, String> {
    let too_big = || format!("{name} is too large for a zip without ZIP64");
    let size = u32::try_from(data.len()).map_err(|_| too_big())?;
    let compressed = miniz_oxide::deflate::compress_to_vec(data, 6);
    let packed = u32::try_from(compressed.len()).map_err(|_| too_big())?;
    let crc = crc32(data);
    let (time, date) = dos_time(modified);
    let name_len = u16::try_from(name.len()).map_err(|_| too_big())?;
    // Bit 11: the name is UTF-8.
    let (version, flags, method): (u16, u16, u16) = (20, 0x0800, 8);

    let mut out = Vec::with_capacity(compressed.len() + 2 * name.len() + 100);
    let put16 = |o: &mut Vec<u8>, v: u16| o.extend_from_slice(&v.to_le_bytes());
    let put32 = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());

    // Local file header, then the data.
    put32(&mut out, 0x0403_4b50);
    for v in [version, flags, method, time, date] {
        put16(&mut out, v);
    }
    for v in [crc, packed, size] {
        put32(&mut out, v);
    }
    put16(&mut out, name_len);
    put16(&mut out, 0);
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&compressed);

    // Central directory: the one entry.
    let central = u32::try_from(out.len()).map_err(|_| too_big())?;
    put32(&mut out, 0x0201_4b50);
    for v in [version, version, flags, method, time, date] {
        put16(&mut out, v);
    }
    for v in [crc, packed, size] {
        put32(&mut out, v);
    }
    for v in [name_len, 0, 0, 0, 0] {
        put16(&mut out, v); // name, extra, comment lengths; disk; internal attributes
    }
    put32(&mut out, 0); // external attributes
    put32(&mut out, 0); // offset of the local header
    out.extend_from_slice(name.as_bytes());
    let central_len = u32::try_from(out.len()).map_err(|_| too_big())? - central;

    // End of central directory.
    put32(&mut out, 0x0605_4b50);
    for v in [0, 0, 1, 1] {
        put16(&mut out, v);
    }
    put32(&mut out, central_len);
    put32(&mut out, central);
    put16(&mut out, 0);
    Ok(out)
}

/// MS-DOS time and date (local time is what zip tools assume; UTC is used here, which they
/// show as is), clamped to the range the format holds (1980 to 2107).
fn dos_time(t: SystemTime) -> (u16, u16) {
    let (year, month, day, hour, minute, second, _) = civil(t);
    if year < 1980 {
        return (0, (1 << 5) | 1);
    }
    let year = (year - 1980).min(127) as u16;
    let time = ((hour as u16) << 11) | ((minute as u16) << 5) | (second as u16 / 2);
    let date = (year << 9) | ((month as u16) << 5) | day as u16;
    (time, date)
}

/// CRC-32 (IEEE 802.3, reflected, as zip uses).
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !data.iter().fold(!0u32, |c, &b| {
        TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8)
    })
}

/// (year, month, day, hour, minute, second, nanoseconds) in UTC.
pub(crate) fn civil(t: SystemTime) -> (i64, u32, u32, u32, u32, u32, u32) {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
        d.subsec_nanos(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-30T12:00:00Z and a day later, in the next month.
    const NOV_30: u64 = 1_796_040_000;
    const DEC_1: u64 = NOV_30 + 86_400;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn record(secs: u64) -> String {
        format!(r#"{{"version":"test","started_unix":{secs}.5,"action":"dry run"}}"#)
    }

    /// What `run_once` does with a run's line.
    fn log_run(log: &Path, line: &str, now: SystemTime) -> Option<String> {
        let problem = prepare(log, now);
        append(log, line).unwrap();
        problem
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nts-time-runlog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    /// What Windows' own tar.exe (libarchive) extracts from a zip.
    fn extracted(zip: &Path) -> Vec<u8> {
        let tar = crate::install::os::system_dir().join("tar.exe");
        let out = std::process::Command::new(tar)
            .arg("-xOf")
            .arg(zip)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "tar: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    #[test]
    fn a_log_name_with_a_dot_in_its_stem_rotates_month_after_month() {
        let dir = scratch("dotted");
        let log = dir.join("nts.runs.jsonl");
        std::fs::write(&log, record(NOV_30) + "\n").unwrap();
        assert_eq!(log_run(&log, &record(DEC_1), at(DEC_1)), None);
        assert_eq!(names(&dir), ["nts.runs-2026-11.zip", "nts.runs.jsonl"]);
        // The second rotation is the one that used to search for a free name forever.
        let jan_1 = DEC_1 + 31 * 86_400;
        assert_eq!(log_run(&log, &record(jan_1), at(jan_1)), None);
        assert_eq!(
            names(&dir),
            [
                "nts.runs-2026-11.zip",
                "nts.runs-2026-12.zip",
                "nts.runs.jsonl"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_live_log_named_like_an_archive_is_never_zipped_away() {
        assert!(looks_like_archive(Path::new(
            r"C:\logs\office-2026-11.jsonl"
        )));
        assert!(looks_like_archive(Path::new("a-b-2026-11-2.jsonl")));
        assert!(!looks_like_archive(Path::new("office.jsonl")));
        assert!(!looks_like_archive(Path::new("office-2026-11.log")));
        assert!(!looks_like_archive(Path::new("-2026-11.jsonl")));
        assert!(!looks_like_archive(Path::new("office-2026-13.jsonl")));
        // Codex's case: office-2026-11.jsonl is the live log of another run (it has its
        // lock), and office.jsonl's rotation must leave it be.
        let dir = scratch("collide");
        let other = dir.join("office-2026-11.jsonl");
        std::fs::write(&other, record(NOV_30) + "\n").unwrap();
        drop(lock(&other, Duration::ZERO).unwrap());
        let log = dir.join("office.jsonl");
        std::fs::write(&log, record(NOV_30) + "\n").unwrap();
        log_run(&log, &record(DEC_1), at(DEC_1));
        assert!(other.exists(), "another run's live log was deleted");
        assert_eq!(
            std::fs::read_to_string(&other).unwrap(),
            record(NOV_30)
                + "
"
        );
        // This log was still closed off, under a free name.
        assert!(
            dir.join("office-2026-11-2.zip").exists(),
            "{:?}",
            names(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_zip_with_a_data_descriptor_holds_no_empty_log() {
        let dir = scratch("descriptor");
        let zip = dir.join("office-2026-11.zip");
        let name = "office-2026-11.jsonl";
        let mut bytes = zip_one(name, b"", at(NOV_30)).unwrap();
        std::fs::write(&zip, &bytes).unwrap();
        assert!(zip_holds(&zip, name, b""));
        // Another program's zip: CRC and length after the data, zeros in the header.
        bytes[6] |= 0x08;
        std::fs::write(&zip, &bytes).unwrap();
        assert!(!zip_holds(&zip, name, b""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_that_only_shares_an_archives_name_is_kept() {
        // Codex's case without a lock to tell it by: office-2026-11.jsonl is someone's own
        // log (an older nts-time wrote it), and office.jsonl closed off November already.
        let dir = scratch("same-name");
        let log = dir.join("office.jsonl");
        std::fs::write(&log, record(NOV_30) + "\n").unwrap();
        log_run(&log, &record(DEC_1), at(DEC_1));
        assert!(dir.join("office-2026-11.zip").exists(), "{:?}", names(&dir));
        let other = dir.join("office-2026-11.jsonl");
        let theirs = record(NOV_30 + 60) + "\n" + &record(NOV_30 + 120) + "\n";
        std::fs::write(&other, &theirs).unwrap();
        let problem = prepare(&log, at(DEC_1 + 60)).expect("reported");
        assert!(problem.contains("both kept"), "{problem}");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), theirs);
        // A .jsonl the zip does hold (a run stopped before deleting it) still goes.
        std::fs::remove_file(&other).unwrap();
        std::fs::write(&other, record(NOV_30) + "\n").unwrap();
        assert_eq!(prepare(&log, at(DEC_1 + 120)), None);
        assert!(!other.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_in_the_data_folder_is_written_only_in_a_trusted_folder_that_is_there() {
        let root = scratch("data-folder");
        let data = root.join("nts-time");
        // Missing: not made here, so an unelevated run cannot plant one the user owns.
        let error = lock_with(&data.join("runs.jsonl"), Duration::ZERO, Some(&data))
            .err()
            .expect("locked a log in a missing data folder");
        assert!(error.contains("is not there"), "{error}");
        assert!(!data.exists());
        // A junction someone put there: never written through.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&data)
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let error = lock_with(&data.join("runs.jsonl"), Duration::ZERO, Some(&data))
            .err()
            .expect("locked a log through a junction");
        assert!(error.contains("not writing log"), "{error}");
        assert_eq!(names(&elsewhere), Vec::<String>::new());
        std::fs::remove_dir(&data).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn one_writer_of_a_log_at_a_time() {
        let dir = scratch("lock");
        let log = dir.join("runs.jsonl");
        let first = lock(&log, Duration::ZERO).unwrap();
        let started = std::time::Instant::now();
        let second = lock(&log, Duration::from_millis(300));
        let error = second.err().expect("a second writer got the lock");
        assert!(error.contains("busy"), "{error}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        // Outside the data folder the lock has the folder's permissions, whoever made it
        // (tests run both ways: CI is elevated), so the same writers can open it later.
        let info = crate::install::acl::security_of(&dir.join("runs.jsonl.lock"))
            .unwrap()
            .unwrap();
        assert!(!info.dacl_protected, "{info:?}");
        // In the data folder: SYSTEM and Administrators only, also when made unelevated.
        let data = Path::new(r"C:\ProgramData\nts-time");
        assert_eq!(lock_sddl(data, Some(data)), Some(LOCK_SDDL));
        assert_eq!(
            lock_sddl(Path::new(r"C:\ProgramData\NTS-TIME\"), Some(data)),
            Some(LOCK_SDDL)
        );
        assert_eq!(lock_sddl(&dir, Some(data)), None);
        assert_eq!(lock_sddl(&dir, None), None);
        // The data folder spelled some other way is still it (taking `dir` as the data
        // folder): with a \\?\ prefix, or through a junction to it.
        let verbatim = PathBuf::from(format!(
            r"\\?\{}",
            std::path::absolute(&dir).unwrap().display()
        ));
        assert_eq!(lock_sddl(&verbatim, Some(&dir)), Some(LOCK_SDDL));
        let junction = scratch("lock-junction").join("to-data");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&dir)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(lock_sddl(&junction, Some(&dir)), Some(LOCK_SDDL));
        assert_eq!(lock_sddl(junction.parent().unwrap(), Some(&dir)), None);
        std::fs::remove_dir(&junction).unwrap();
        let _ = std::fs::remove_dir_all(junction.parent().unwrap());
        drop(first);
        let again = lock(&log, Duration::ZERO).unwrap();
        // Rotation never takes the lock file for a log or an archive.
        append(&log, &record(1)).unwrap();
        drop(again);
        assert_eq!(names(&dir), ["runs.jsonl", "runs.jsonl.lock"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checksums_and_dates_follow_the_zip_format() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        // 2026-11-30 12:00:00
        assert_eq!(dos_time(at(NOV_30)), (12 << 11, (46 << 9) | (11 << 5) | 30));
        assert_eq!(month_of(at(NOV_30)), (2026, 11));
        assert_eq!(month_of(at(DEC_1)), (2026, 12));
    }

    #[test]
    fn archive_names_are_recognised_exactly() {
        assert_eq!(
            archive_key("runs-2026-11.zip", "runs", "zip"),
            Some((2026, 11, 1))
        );
        assert_eq!(
            archive_key("runs-2026-11-3.zip", "runs", "zip"),
            Some((2026, 11, 3))
        );
        assert_eq!(
            archive_key("runs-2026-11.jsonl", "runs", "jsonl"),
            Some((2026, 11, 1))
        );
        for other in [
            "runs.jsonl",
            "runs-2026-13.zip",
            "runs-2026-1.zip",
            "runs-2026-11-1.zip",
            "runs-2026-11-x.zip",
            "runs-2026-11.zip.partial",
            "other-2026-11.zip",
            "runs-2026-11-2-2.zip",
        ] {
            assert_eq!(archive_key(other, "runs", "zip"), None, "{other}");
        }
        // Archive order is by month, then by part.
        let mut keys = vec![(2026, 11, 2), (2026, 12, 1), (2026, 11, 1), (2025, 12, 1)];
        keys.sort();
        assert_eq!(
            keys,
            [(2025, 12, 1), (2026, 11, 1), (2026, 11, 2), (2026, 12, 1)]
        );
    }

    #[test]
    fn a_new_month_closes_off_and_zips_the_last_one() {
        let dir = scratch("month");
        let log = dir.join("runs.jsonl");
        let november = format!("{}\n{}\n", record(NOV_30 - 86_400), record(NOV_30));
        std::fs::write(&log, &november).unwrap();

        // Same month: nothing happens.
        assert_eq!(log_run(&log, &record(NOV_30 + 600), at(NOV_30 + 600)), None);
        assert_eq!(names(&dir), ["runs.jsonl"]);

        // The first run in December starts a new file.
        assert_eq!(log_run(&log, &record(DEC_1), at(DEC_1)), None);
        assert_eq!(names(&dir), ["runs-2026-11.zip", "runs.jsonl"]);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), record(DEC_1) + "\n");
        let archived = extracted(&dir.join("runs-2026-11.zip"));
        assert_eq!(
            String::from_utf8(archived).unwrap(),
            november + &record(NOV_30 + 600) + "\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_large_log_is_closed_off_early_under_a_new_name() {
        let dir = scratch("size");
        let log = dir.join("runs.jsonl");
        let body = format!("{}\n", record(NOV_30)).repeat(50);
        std::fs::write(&log, &body).unwrap();
        assert!(rotate(&log, at(NOV_30), 1_000, KEEP_BYTES).is_empty());
        std::fs::write(&log, &body).unwrap();
        assert!(rotate(&log, at(NOV_30), 1_000, KEEP_BYTES).is_empty());
        assert_eq!(names(&dir), ["runs-2026-11-2.zip", "runs-2026-11.zip"]);
        assert_eq!(extracted(&dir.join("runs-2026-11-2.zip")), body.as_bytes());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_rotation_is_finished_by_the_next_run() {
        let dir = scratch("resume");
        let log = dir.join("runs.jsonl");
        // Renamed but not compressed, a compressed copy whose original was not deleted, and
        // an unfinished archive.
        std::fs::write(
            dir.join("runs-2026-09.jsonl"),
            record(NOV_30 - 80 * 86_400) + "\n",
        )
        .unwrap();
        // The original of a zip that was written: the same bytes (see zip_holds).
        std::fs::write(dir.join("runs-2026-10.jsonl"), "kept\n").unwrap();
        std::fs::write(
            dir.join("runs-2026-10.zip"),
            zip_one("runs-2026-10.jsonl", b"kept\n", at(NOV_30)).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("runs-2026-09.zip.partial"), b"half").unwrap();
        assert_eq!(log_run(&log, &record(NOV_30), at(NOV_30)), None);
        assert_eq!(
            names(&dir),
            ["runs-2026-09.zip", "runs-2026-10.zip", "runs.jsonl"]
        );
        assert_eq!(
            extracted(&dir.join("runs-2026-09.zip")),
            (record(NOV_30 - 80 * 86_400) + "\n").as_bytes()
        );
        assert_eq!(extracted(&dir.join("runs-2026-10.zip")), b"kept\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_oldest_archives_go_once_the_total_passes_the_limit() {
        let dir = scratch("prune");
        for name in [
            "runs-2026-08.zip",
            "runs-2026-09.zip",
            "runs-2026-09-2.zip",
            "runs-2026-10.zip",
            "other.zip",
        ] {
            std::fs::write(dir.join(name), [0u8; 400]).unwrap();
        }
        prune(&dir, "runs", 900).unwrap();
        assert_eq!(
            names(&dir),
            ["other.zip", "runs-2026-09-2.zip", "runs-2026-10.zip"]
        );
        // The newest stays even when it alone is over the limit.
        prune(&dir, "runs", 10).unwrap();
        assert_eq!(names(&dir), ["other.zip", "runs-2026-10.zip"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_cannot_be_compressed_does_not_hold_up_the_month() {
        let dir = scratch("stuck");
        let log = dir.join("runs.jsonl");
        // September's leftover cannot be compressed: a directory is where its unfinished
        // archive would be, and cannot be removed as a file.
        std::fs::write(dir.join("runs-2026-09.jsonl"), "x\n").unwrap();
        std::fs::create_dir(dir.join("runs-2026-09.zip.partial")).unwrap();
        std::fs::write(&log, record(NOV_30) + "\n").unwrap();
        let problem = log_run(&log, &record(DEC_1), at(DEC_1)).unwrap();
        assert!(problem.contains("runs-2026-09.zip.partial"), "{problem}");
        // Reported once, and November was still closed off and zipped.
        assert_eq!(problem.matches("runs-2026-09").count(), 1, "{problem}");
        assert_eq!(
            names(&dir),
            [
                "runs-2026-09.jsonl",
                "runs-2026-09.zip.partial",
                "runs-2026-11.zip",
                "runs.jsonl"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_whose_first_line_is_unreadable_still_gets_logged_to() {
        let dir = scratch("garbage");
        let log = dir.join("runs.jsonl");
        std::fs::write(&log, "not json\n").unwrap();
        assert_eq!(log_run(&log, &record(DEC_1), at(DEC_1)), None);
        // Taken as this month's: kept, and the line appended.
        assert_eq!(names(&dir), ["runs.jsonl"]);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("not json\n{}\n", record(DEC_1))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
