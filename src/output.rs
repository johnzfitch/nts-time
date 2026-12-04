//! What this program writes: text from the network made safe to print, and files opened
//! without following links.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Text that arrived from the network (server names, error strings) with control characters
/// replaced, so a server cannot drive the terminal or the installer transcript.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

/// FILE_FLAG_OPEN_REPARSE_POINT: open a link itself, never whatever it points at.
pub(crate) const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
pub(crate) const ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Opens an output file without following a symbolic link in the final path component.
/// This process normally runs as SYSTEM or elevated, so a link planted where it writes
/// would otherwise redirect that write to any file on the machine. The directory itself
/// is the caller's responsibility (the installer protects the ones it creates).
/// Opens a file for reading without following a symbolic link in the final path component,
/// for the same reason as `open_output`.
pub(crate) fn open_input(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.file_attributes() & ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to read through a reparse point",
        ));
    }
    Ok(file)
}

pub(crate) fn open_output(path: &Path, must_be_new: bool) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let mut options = std::fs::OpenOptions::new();
    if must_be_new {
        options.write(true).create_new(true);
    } else {
        options.append(true).create(true);
    }
    let file = options.custom_flags(OPEN_REPARSE_POINT).open(path)?;
    if file.metadata()?.file_attributes() & ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to write through a reparse point",
        ));
    }
    Ok(file)
}

/// Saves the raw `--slew-test` samples beside the executable, in a new file each time.
/// That directory is exactly as trusted as the program being run elevated; a fixed path
/// under %ProgramData% is not, because any user may create it before the first install.
pub(crate) fn save_slew_test(json: &str, started_unix: u64) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate the executable: {e}"))?;
    let dir = exe.parent().ok_or("executable has no parent directory")?;
    let path = dir.join(format!("slew-test-{started_unix}.json"));
    let mut file = open_output(&path, true).map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(json.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_text_is_printed_without_control_characters() {
        assert_eq!(
            printable("resolve evil\x1b[2J\r\nhost\x07: no address"),
            "resolve evil\u{fffd}[2J\u{fffd}\u{fffd}host\u{fffd}: no address"
        );
        assert_eq!(
            printable("NTS-KE: zeit ist ünverfügbar"),
            "NTS-KE: zeit ist ünverfügbar"
        );
    }

    #[test]
    fn output_files_are_never_overwritten_or_written_through_links() {
        let dir = std::env::temp_dir().join(format!("nts-time-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("runs.jsonl");
        for line in ["one", "two"] {
            writeln!(open_output(&log, false).unwrap(), "{line}").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");
        let error = open_output(&log, true).err().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");

        // Creating a symbolic link needs a privilege (or Developer Mode); CI runs elevated.
        let target = dir.join("target.txt");
        std::fs::write(&target, "untouched").unwrap();
        let link = dir.join("link.jsonl");
        let dangling = dir.join("dangling.json");
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok()
            && std::os::windows::fs::symlink_file(dir.join("missing.txt"), &dangling).is_ok();
        if linked {
            assert!(open_output(&link, false).is_err());
            assert!(open_output(&link, true).is_err());
            assert!(open_output(&dangling, true).is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
            assert!(!dir.join("missing.txt").exists());
        } else {
            eprintln!("SKIPPED symbolic-link assertions: no privilege to create links");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
