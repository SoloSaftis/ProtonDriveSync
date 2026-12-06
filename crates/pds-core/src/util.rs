//! Small file helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn system_time(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

/// Modification time in whole seconds, if the file exists.
pub fn mtime_secs(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0))
}

/// Writes an executable script (for tests' stand-in programs). The file is
/// written by a child process: if this process held it open for writing,
/// another thread starting a program at that moment would keep a copy of
/// that handle until its exec, and running the script would fail with
/// "Text file busy".
pub fn write_executable(path: &Path, contents: &str) -> io::Result<()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1.tmp\" && chmod 755 \"$1.tmp\" && mv -f \"$1.tmp\" \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()?;
    let written = child.stdin.take().map(|mut stdin| stdin.write_all(contents.as_bytes())).unwrap_or(Ok(()));
    let status = child.wait()?;
    written?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("could not write {}", path.display())))
    }
}

/// Writes through a temporary file and a rename, so readers never see a
/// half-written file.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    {
        let mut file = File::create(&tmp)?;
        file.write_all(contents)?;
    }
    fs::rename(&tmp, path)
}

/// Creates the file if needed and sets its modification time to `secs`.
/// Existing contents are kept.
pub fn touch_at(path: &Path, secs: i64) -> io::Result<()> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    file.set_modified(system_time(secs))
}

/// Creates the file if needed and sets its modification time exactly.
pub fn touch_time(path: &Path, time: SystemTime) -> io::Result<()> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    file.set_modified(time)
}

/// Nanoseconds since the epoch.
pub fn nanos(time: SystemTime) -> i128 {
    time.duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0)
}

/// Modification time in nanoseconds, if the file exists.
pub fn mtime_nanos(path: &Path) -> Option<i128> {
    Some(nanos(fs::metadata(path).ok()?.modified().ok()?))
}

pub fn touch(path: &Path) -> io::Result<()> {
    touch_at(path, now_secs())
}

/// Renames `from` to `to` unless something is at `to` already (the error is
/// then `AlreadyExists`): in one step where the system can (`renameat2`), so
/// that nothing a person put there meanwhile is ever replaced.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path contains a NUL byte"))
    };
    let (from_c, to_c) = (c_path(from)?, c_path(to)?);
    // SAFETY: both arguments are valid C strings that outlive the call.
    let done = unsafe { libc::renameat2(libc::AT_FDCWD, from_c.as_ptr(), libc::AT_FDCWD, to_c.as_ptr(), libc::RENAME_NOREPLACE) };
    if done == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // a file system that cannot do it in one step: look, then rename
        Some(libc::ENOSYS) | Some(libc::EINVAL) => {
            if fs::symlink_metadata(to).is_ok() {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            fs::rename(from, to)
        }
        _ => Err(err),
    }
}

pub fn read_trimmed(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Lowercase hex SHA-1 of a file.
pub fn sha1_of(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Cuts `text` to at most `max` characters.
pub fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

/// `1.5 MB`-style size, as the upstream GUI formats it.
pub fn format_size(bytes: Option<u64>) -> String {
    let Some(bytes) = bytes else { return "—".to_string() };
    let mut size = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1024.0 || unit == "TB" {
            return if unit == "B" { format!("{bytes} B") } else { format!("{size:.1} {unit}") };
        }
        size /= 1024.0;
    }
    unreachable!()
}

#[cfg(test)]
pub(crate) fn test_dir(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pds-core-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(format_size(None), "—");
        assert_eq!(format_size(Some(0)), "0 B");
        assert_eq!(format_size(Some(1023)), "1023 B");
        assert_eq!(format_size(Some(1024)), "1.0 KB");
        assert_eq!(format_size(Some(5 * 1024 * 1024 + 512 * 1024)), "5.5 MB");
        assert_eq!(format_size(Some(3 * 1024u64.pow(4))), "3.0 TB");
        assert_eq!(format_size(Some(5000 * 1024u64.pow(4))), "5000.0 TB");
    }

    #[test]
    fn truncates_on_character_boundaries() {
        assert_eq!(truncate("blåbær", 3), "blå");
        assert_eq!(truncate("abc", 10), "abc");
    }

    #[test]
    fn atomic_write_touch_and_sha1() {
        let dir = test_dir("util");
        let file = dir.join("a.txt");
        write_atomic(&file, b"abc").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"abc");
        assert!(!dir.join("a.txt.tmp").exists());
        assert_eq!(sha1_of(&file).unwrap(), "a9993e364706816aba3e25717850c26c9cd0d89d");
        touch_at(&file, 1_000_000).unwrap();
        assert_eq!(mtime_secs(&file), Some(1_000_000));
        assert_eq!(fs::read(&file).unwrap(), b"abc", "touch keeps the contents");
        let marker = dir.join("marker");
        touch(&marker).unwrap();
        assert!(marker.exists());
        assert_eq!(read_trimmed(&marker), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
