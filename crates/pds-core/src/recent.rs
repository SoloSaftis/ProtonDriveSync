//! Recently synced files (`recent.json` in the state folder), newest first,
//! for the Activity page: what was fetched and sent, and what was renamed,
//! moved or put into the trash to follow the other side. Only the sync
//! engine writes it, while it holds the run lock.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util;

/// How many files the list keeps.
pub const RECENT_MAX: usize = 300;

/// What a sync did with a file or folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// Fetched from Drive or sent to it.
    #[default]
    Copied,
    /// Given another name on one side, as on the other.
    Renamed,
    /// Put into another folder on one side, as on the other.
    Moved,
    /// Moved to the trash here: it is no longer on Drive.
    Trashed,
}

impl Action {
    fn is_copied(&self) -> bool {
        *self == Action::Copied
    }
}

fn no_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    /// The file (or, renamed, moved or trashed, the folder) on this
    /// computer: where it is now, or where it was before it went to the trash.
    pub path: PathBuf,
    /// The file on Drive.
    pub remote: String,
    /// The direction: to Drive (true: sent, or renamed there as here) or
    /// from it (false: fetched, or renamed or trashed here as on Drive).
    pub uploaded: bool,
    pub size: u64,
    /// Unix time it was synced.
    pub time: i64,
    #[serde(skip_serializing_if = "Action::is_copied")]
    pub action: Action,
    /// Renamed or moved: where it was before.
    #[serde(skip_serializing_if = "no_path")]
    pub was: PathBuf,
}

impl Item {
    pub fn name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

fn file(state_dir: &Path) -> PathBuf {
    state_dir.join("recent.json")
}

pub fn load(state_dir: &Path) -> Vec<Item> {
    fs::read_to_string(file(state_dir)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

/// Puts `items` at the top of the list. A file synced again appears once, at
/// its latest time. What is listed under the place a renamed or moved item
/// was at follows it: the item's own line is replaced, and the files in a
/// folder are listed where they are now.
pub fn record(state_dir: &Path, mut items: Vec<Item>) {
    if items.is_empty() {
        return;
    }
    items.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.path.cmp(&b.path)));
    items.dedup_by(|later, earlier| later.path == earlier.path);
    let mut list = load(state_dir);
    for new in items.iter().filter(|new| !no_path(&new.was)) {
        for old in &mut list {
            if let Ok(below) = old.path.strip_prefix(&new.was) {
                if !no_path(below) {
                    old.remote = format!("{}/{}", new.remote.trim_end_matches('/'), below.to_string_lossy());
                    old.path = new.path.join(below);
                }
            }
        }
    }
    list.retain(|old| !items.iter().any(|new| new.path == old.path || (!no_path(&new.was) && new.was == old.path)));
    items.extend(list);
    items.truncate(RECENT_MAX);
    if let Ok(text) = serde_json::to_string(&items) {
        let _ = util::write_atomic(&file(state_dir), text.as_bytes());
    }
}

/// Forgets the files below `local` (a synced folder that was removed).
pub fn forget_below(state_dir: &Path, local: &Path) {
    let mut list = load(state_dir);
    let before = list.len();
    list.retain(|item| !item.path.starts_with(local));
    if list.len() != before {
        if let Ok(text) = serde_json::to_string(&list) {
            let _ = util::write_atomic(&file(state_dir), text.as_bytes());
        }
    }
}

/// Regular files at or below `scope` that were created at or after `since`
/// (nanoseconds since 1970)
/// (their inode change time), newest first, at most `limit`. After a
/// download with "skip existing files" these are the files it wrote.
/// Returns (path, size, time).
fn changed_nanos(md: &fs::Metadata) -> i128 {
    md.ctime() as i128 * 1_000_000_000 + md.ctime_nsec() as i128
}

pub fn created_since(scope: &Path, since: i128, wanted: &dyn Fn(&OsStr) -> bool, limit: usize) -> Vec<(PathBuf, u64, i64)> {
    let mut found = Vec::new();
    let mut stack = vec![scope.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(md) = fs::symlink_metadata(&path) else { continue };
        if md.is_dir() {
            if let Ok(entries) = fs::read_dir(&path) {
                stack.extend(entries.flatten().map(|e| e.path()));
            }
        } else if md.is_file() && changed_nanos(&md) >= since && path.file_name().is_some_and(wanted) {
            found.push((path, md.len(), md.ctime()));
        }
    }
    found.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    found.truncate(limit);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pds-recent-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn item(path: &str, time: i64) -> Item {
        Item { path: PathBuf::from(path), remote: format!("/my-files{path}"), uploaded: true, size: 1, time, ..Item::default() }
    }

    #[test]
    fn a_rename_replaces_the_line_and_takes_what_is_below_along() {
        let dir = temp("renamed");
        record(&dir, vec![item("/d/old.txt", 1), item("/d/sub/in.txt", 2), item("/other.txt", 3)]);
        // a file gets another name: one line, under the new name
        record(&dir, vec![Item { action: Action::Renamed, was: "/d/old.txt".into(), uploaded: false, ..item("/d/new.txt", 4) }]);
        let list = load(&dir);
        let paths: Vec<String> = list.iter().map(|i| i.path.display().to_string()).collect();
        assert_eq!(paths, ["/d/new.txt", "/other.txt", "/d/sub/in.txt"]);
        assert_eq!((list[0].action, list[0].was.clone(), list[0].uploaded), (Action::Renamed, PathBuf::from("/d/old.txt"), false));
        // a folder is moved: the files listed in it are where they are now
        record(&dir, vec![Item { action: Action::Moved, was: "/d".into(), size: 0, ..item("/e/d", 5) }]);
        let list = load(&dir);
        let paths: Vec<String> = list.iter().map(|i| i.path.display().to_string()).collect();
        assert_eq!(paths, ["/e/d", "/e/d/new.txt", "/other.txt", "/e/d/sub/in.txt"]);
        assert_eq!(list[3].remote, "/my-files/e/d/sub/in.txt");
        // what is read back is what was written, and a list written before these fields is read as fetched and sent
        assert_eq!(list[2].action, Action::Copied);
        let old: Vec<Item> = serde_json::from_str(r#"[{"path":"/a","remote":"/my-files/a","uploaded":false,"size":3,"time":9}]"#).unwrap();
        assert_eq!((old[0].action, old[0].was.clone()), (Action::Copied, PathBuf::new()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn newest_first_without_repeats() {
        let dir = temp("order");
        record(&dir, vec![item("/a", 1), item("/b", 2)]);
        record(&dir, vec![item("/a", 5), item("/c", 3)]);
        let names: Vec<_> = load(&dir).iter().map(|i| (i.path.display().to_string(), i.time)).collect();
        assert_eq!(names, vec![("/a".to_string(), 5), ("/c".to_string(), 3), ("/b".to_string(), 2)]);
        forget_below(&dir, Path::new("/a"));
        assert_eq!(load(&dir).len(), 2);
        let many: Vec<Item> = (0..RECENT_MAX as i64 + 20).map(|n| item(&format!("/n{n}"), 10 + n)).collect();
        record(&dir, many);
        let list = load(&dir);
        assert_eq!(list.len(), RECENT_MAX);
        assert_eq!(list[0].time, 10 + RECENT_MAX as i64 + 19);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_new_files_only() {
        let dir = temp("created");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/new.txt"), b"hello").unwrap();
        fs::write(dir.join("skip.part"), b"x").unwrap();
        let since = (util::now_secs() - 5) as i128 * 1_000_000_000;
        let wanted = |n: &OsStr| !n.to_string_lossy().ends_with(".part");
        let found = created_since(&dir, since, &wanted, 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, dir.join("sub/new.txt"));
        assert_eq!(found[0].1, 5);
        assert!(created_since(&dir, (util::now_secs() + 60) as i128 * 1_000_000_000, &wanted, 10).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
