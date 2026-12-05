//! Recently synced files (`recent.json` in the state folder), newest first,
//! for the Activity page. Only the sync engine writes it, while it holds the
//! run lock.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util;

/// How many files the list keeps.
pub const RECENT_MAX: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    /// The file on this computer.
    pub path: PathBuf,
    /// The file on Drive.
    pub remote: String,
    /// Sent to Drive (true) or fetched from it (false).
    pub uploaded: bool,
    pub size: u64,
    /// Unix time it was synced.
    pub time: i64,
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
/// its latest time.
pub fn record(state_dir: &Path, mut items: Vec<Item>) {
    if items.is_empty() {
        return;
    }
    items.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.path.cmp(&b.path)));
    items.dedup_by(|later, earlier| later.path == earlier.path);
    let mut list = load(state_dir);
    list.retain(|old| !items.iter().any(|new| new.path == old.path));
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
        Item { path: PathBuf::from(path), remote: format!("/my-files{path}"), uploaded: true, size: 1, time }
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
