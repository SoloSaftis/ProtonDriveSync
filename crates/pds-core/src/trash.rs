//! Moves files and folders to the desktop's trash, from where the person can
//! bring them back (the FreeDesktop.org trash specification, which the file
//! managers follow).
//!
//! Nothing is ever copied: a file goes to the trash of the file system it is
//! on (the home trash if that is the same one, else `.Trash-<uid>` at the top
//! of its file system), so moving it there is a rename and cannot lose a
//! byte half-way. Where no such trash can be made, the file stays where it
//! is and the caller is told.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::util;

/// The person's own trash: `$XDG_DATA_HOME/Trash`, by default
/// `~/.local/share/Trash`. `$PROTON_SYNC_TRASH` names another folder to use
/// as that trash (trials of the sync on made-up data use one, so that what
/// they remove does not end up among the person's own deleted files).
pub fn home_trash() -> io::Result<PathBuf> {
    if let Some(own) = std::env::var_os("PROTON_SYNC_TRASH").map(PathBuf::from).filter(|path| path.is_absolute()) {
        return Ok(own);
    }
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|path| path.is_absolute());
    let data = match data {
        Some(data) => data,
        None => {
            let home = std::env::var_os("HOME").map(PathBuf::from).filter(|path| path.is_absolute());
            home.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home folder to keep a trash in"))?.join(".local/share")
        }
    };
    Ok(data.join("Trash"))
}

/// Moves the file or folder at `path` (absolute) to the trash and returns
/// where it is now.
pub fn put(path: &Path) -> io::Result<PathBuf> {
    // SAFETY: getuid has no failure mode and touches no memory.
    put_with(path, &home_trash()?, unsafe { libc::getuid() })
}

/// As [`put`]; with `home`, into that trash folder instead of the person's
/// own (the tests use one of their own).
pub fn put_into(path: &Path, home: Option<&Path>) -> io::Result<PathBuf> {
    match home {
        // SAFETY: getuid has no failure mode and touches no memory.
        Some(home) => put_with(path, home, unsafe { libc::getuid() }),
        None => put(path),
    }
}

/// As [`put`], with the home trash and the user id given.
pub fn put_with(path: &Path, home: &Path, uid: u32) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an absolute path of a file or folder"));
    }
    let md = fs::symlink_metadata(path)?;
    // the home trash, if the file is on its file system
    if make_trash(home).is_ok() && fs::metadata(home.join("files")).is_ok_and(|trash| trash.dev() == md.dev()) {
        return store(path, home, path);
    }
    // else the trash at the top of the file's own file system
    let top = top_dir(path, md.dev());
    let shared = top.join(".Trash");
    let sticky = fs::symlink_metadata(&shared).is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o1000 != 0);
    let own = top.join(format!(".Trash-{uid}"));
    let trash = if sticky && make_trash(&shared.join(uid.to_string())).is_ok() {
        shared.join(uid.to_string())
    } else {
        make_trash(&own)?;
        own
    };
    if !fs::metadata(trash.join("files")).is_ok_and(|t| t.dev() == md.dev()) {
        return Err(io::Error::other(format!("no trash on the file system of {}", path.display())));
    }
    store(path, &trash, path.strip_prefix(&top).unwrap_or(path))
}

/// Creates a trash folder's two parts, for the person only.
fn make_trash(trash: &Path) -> io::Result<()> {
    for part in ["files", "info"] {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(trash.join(part))?;
    }
    Ok(())
}

/// The topmost folder above `path` that is on the file system `dev`.
fn top_dir(path: &Path, dev: u64) -> PathBuf {
    let mut top = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    while let Some(parent) = top.parent() {
        if !fs::metadata(parent).is_ok_and(|m| m.dev() == dev) {
            break;
        }
        top = parent.to_path_buf();
    }
    top
}

/// `Path=` of a trash record: the bytes of the path, with everything but
/// plain characters written as `%XX`.
fn encoded(path: &Path) -> String {
    let mut text = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            text.push(byte as char);
        } else {
            text.push_str(&format!("%{byte:02X}"));
        }
    }
    text
}

/// Puts `path` into `trash` under a name that is free there, with the record
/// that lets a file manager bring it back to `shown`.
fn store(path: &Path, trash: &Path, shown: &Path) -> io::Result<PathBuf> {
    let base = path.file_name().unwrap_or_default().to_os_string();
    let record = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        encoded(shown),
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
    );
    for attempt in 1..10_000u32 {
        let mut name = base.clone();
        if attempt > 1 {
            name.push(format!(".{attempt}"));
        }
        let mut info_name: OsString = name.clone();
        info_name.push(".trashinfo");
        let info = trash.join("info").join(info_name);
        let target = trash.join("files").join(&name);
        // the record is made first, and only by whoever gets the name
        let mut file = match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let written = file.write_all(record.as_bytes()).and_then(|()| file.sync_all());
        let moved = written.and_then(|()| util::rename_noreplace(path, &target));
        match moved {
            Ok(()) => return Ok(target),
            Err(err) => {
                let _ = fs::remove_file(&info);
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
        }
    }
    Err(io::Error::other("no free name in the trash"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_goes_to_the_trash_with_its_way_back() {
        let dir = util::test_dir("trash");
        let home = dir.join("data/Trash");
        let file = dir.join("Docs/My file ø.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "one").unwrap();
        let at = put_with(&file, &home, 1000).unwrap();
        assert_eq!(at, home.join("files/My file ø.txt"));
        assert!(!file.exists());
        assert_eq!(fs::read_to_string(&at).unwrap(), "one");
        let record = fs::read_to_string(home.join("info/My file ø.txt.trashinfo")).unwrap();
        let mut lines = record.lines();
        assert_eq!(lines.next(), Some("[Trash Info]"));
        let shown = format!("Path={}/Docs/My%20file%20%C3%B8.txt", encoded(&dir));
        assert_eq!(lines.next(), Some(shown.as_str()));
        assert!(lines.next().is_some_and(|line| line.starts_with("DeletionDate=20") && line.len() == "DeletionDate=".len() + 19));
        assert_eq!(fs::metadata(home.join("files")).unwrap().permissions().mode() & 0o777, 0o700);

        // a second file of that name gets a name of its own; the first one is not touched
        fs::write(&file, "two").unwrap();
        let second = put_with(&file, &home, 1000).unwrap();
        assert_eq!(second, home.join("files/My file ø.txt.2"));
        assert_eq!((fs::read_to_string(&at).unwrap(), fs::read_to_string(&second).unwrap()), ("one".to_string(), "two".to_string()));
        assert!(home.join("info/My file ø.txt.2.trashinfo").exists());
        // nor is something in the trash that has no record
        fs::write(home.join("files/stray.txt"), "stray").unwrap();
        fs::write(dir.join("stray.txt"), "mine").unwrap();
        let third = put_with(&dir.join("stray.txt"), &home, 1000).unwrap();
        assert_eq!(third, home.join("files/stray.txt.2"));
        assert_eq!(fs::read_to_string(home.join("files/stray.txt")).unwrap(), "stray");
        assert!(!home.join("info/stray.txt.trashinfo").exists(), "the record of the name that was taken is not left behind");

        // a folder goes as one item, with what is in it
        fs::write(dir.join("Docs/inner.txt"), "in").unwrap();
        let folder = put_with(&dir.join("Docs"), &home, 1000).unwrap();
        assert_eq!(fs::read_to_string(folder.join("inner.txt")).unwrap(), "in");
        assert!(!dir.join("Docs").exists());

        // what is not there, or not named in full, is refused
        assert!(put_with(&dir.join("missing"), &home, 1000).is_err());
        assert!(put_with(Path::new("relative.txt"), &home, 1000).is_err());
        assert!(put_with(Path::new("/"), &home, 1000).is_err());
        // a link goes to the trash itself, not what it points to
        fs::write(dir.join("target.txt"), "kept").unwrap();
        std::os::unix::fs::symlink(dir.join("target.txt"), dir.join("link")).unwrap();
        put_with(&dir.join("link"), &home, 1000).unwrap();
        assert!(dir.join("target.txt").exists() && fs::symlink_metadata(dir.join("link")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_top_of_a_file_system_and_the_home_trash() {
        let dir = util::test_dir("trash-top");
        let dev = fs::metadata(&dir).unwrap().dev();
        fs::create_dir_all(dir.join("a/b")).unwrap();
        let top = top_dir(&dir.join("a/b/c.txt"), dev);
        assert!(dir.starts_with(&top), "{} is above {}", top.display(), dir.display());
        assert_eq!(fs::metadata(&top).unwrap().dev(), dev);
        assert!(top.parent().is_none_or(|parent| fs::metadata(parent).unwrap().dev() != dev));
        assert_eq!(top_dir(&dir.join("x"), dev.wrapping_add(1)), dir, "a file system nothing above is on: the folder itself");
        assert_eq!(encoded(Path::new("/a b/ø%.txt")), "/a%20b/%C3%B8%25.txt");
        assert!(home_trash().is_ok_and(|trash| trash.is_absolute() && trash.ends_with("Trash")));
        fs::remove_dir_all(&dir).unwrap();
    }
}
