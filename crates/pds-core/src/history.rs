//! Activity history: one entry per finished run (`history.json`), newest last.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::util;

pub const HISTORY_MAX: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// Unix time the run ended.
    pub finished: i64,
    pub ok: bool,
    pub seconds: u64,
    /// Synced folders handled in the run.
    pub pairs: u32,
    /// Top-level Drive items fetched.
    pub downloaded: u32,
    /// Local files sent.
    pub uploaded: u32,
    pub errors: Vec<String>,
}

impl Entry {
    /// One line for the activity list, e.g. `2 down, 14 up` or `Failed: …`.
    pub fn summary(&self) -> String {
        if self.ok {
            match (self.downloaded, self.uploaded) {
                (0, 0) => "Everything was already up to date".to_string(),
                (down, up) => format!("{down} Drive item(s) checked for new files, {up} local file(s) uploaded"),
            }
        } else {
            match self.errors.first() {
                Some(first) => format!("Failed: {}", util::truncate(first.lines().next().unwrap_or(""), 160)),
                None => "Failed".to_string(),
            }
        }
    }
}

pub fn load(state_dir: &Path) -> Vec<Entry> {
    fs::read_to_string(state_dir.join("history.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn append(state_dir: &Path, mut entry: Entry) {
    entry.errors.truncate(20);
    for error in &mut entry.errors {
        *error = util::truncate(error, 500);
    }
    let mut entries = load(state_dir);
    entries.push(entry);
    let excess = entries.len().saturating_sub(HISTORY_MAX);
    entries.drain(..excess);
    if let Ok(mut text) = serde_json::to_string_pretty(&entries) {
        text.push('\n');
        let _ = util::write_atomic(&state_dir.join("history.json"), text.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_entries() {
        let dir = util::test_dir("history");
        assert!(load(&dir).is_empty());
        for i in 0..(HISTORY_MAX as i64 + 5) {
            append(&dir, Entry { finished: i, ok: true, ..Entry::default() });
        }
        let entries = load(&dir);
        assert_eq!(entries.len(), HISTORY_MAX);
        assert_eq!(entries[0].finished, 5);
        assert_eq!(entries.last().unwrap().finished, HISTORY_MAX as i64 + 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn summaries() {
        let mut e = Entry { ok: true, ..Entry::default() };
        assert_eq!(e.summary(), "Everything was already up to date");
        e.uploaded = 3;
        assert!(e.summary().contains("3 local file(s) uploaded"));
        e.ok = false;
        assert_eq!(e.summary(), "Failed");
        e.errors = vec!["download Work: boom\nmore".into()];
        assert_eq!(e.summary(), "Failed: download Work: boom");
    }
}
