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
    /// The run was asked to stop (Pause sync, Quit, logging out, an update)
    /// before it finished. Not a failure: the next run goes on from there.
    pub stopped: bool,
    /// Files fetched from Drive one by one (new there, or gone here).
    pub fetched: u32,
    /// Files and folders renamed or moved as the other side has them.
    pub renamed: u32,
    /// Local files moved to the trash because they were deleted on Drive.
    pub removed: u32,
    /// Files moved to Drive's trash because they were deleted here.
    pub trashed_on_drive: u32,
    /// Files that wait for the person's decision.
    pub held: u32,
}

/// What versions before `stopped` recorded as the error of a stopped run.
const OLD_STOP_ERROR: &str = "Cancelled";

impl Entry {
    /// One line for the activity list, e.g. `2 down, 14 up` or `Failed: …`.
    pub fn summary(&self) -> String {
        let first_error = || self.errors.first().map(|e| util::truncate(e.lines().next().unwrap_or(""), 160));
        if self.ok {
            let mut parts = Vec::new();
            if self.downloaded > 0 || (self.uploaded > 0 && self.fetched == 0) {
                parts.push(format!("{} Drive item(s) checked for new files, {} local file(s) uploaded", self.downloaded, self.uploaded));
            } else if self.uploaded > 0 {
                parts.push(format!("{} local file(s) uploaded", self.uploaded));
            }
            for (count, what) in [
                (self.fetched, "file(s) downloaded"),
                (self.renamed, "renamed or moved"),
                (self.removed, "moved to the trash (deleted on Drive)"),
                (self.trashed_on_drive, "moved to Drive's trash (deleted here)"),
                (self.held, "file(s) wait for your decision"),
            ] {
                if count > 0 {
                    parts.push(format!("{count} {what}"));
                }
            }
            match parts.is_empty() {
                true => "Everything was already up to date".to_string(),
                false => parts.join(", "),
            }
        } else if self.stopped {
            match first_error() {
                Some(first) => format!("Stopped before it finished, after an error: {first}"),
                None => "Stopped before it finished".to_string(),
            }
        } else {
            match first_error() {
                Some(first) => format!("Failed: {first}"),
                None => "Failed".to_string(),
            }
        }
    }

    /// An entry written before stopped runs were told apart: its "Cancelled"
    /// error means it was stopped.
    fn tidy(mut self) -> Entry {
        if !self.ok && self.errors.iter().any(|e| e == OLD_STOP_ERROR) {
            self.errors.retain(|e| e != OLD_STOP_ERROR);
            self.stopped = true;
        }
        self
    }
}

pub fn load(state_dir: &Path) -> Vec<Entry> {
    fs::read_to_string(state_dir.join("history.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<Entry>>(&text).ok())
        .map(|entries| entries.into_iter().map(Entry::tidy).collect())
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
        e.stopped = true;
        assert_eq!(e.summary(), "Stopped before it finished, after an error: download Work: boom");
        e.errors.clear();
        assert_eq!(e.summary(), "Stopped before it finished");
    }

    #[test]
    fn older_entries_of_stopped_runs_are_not_failures() {
        let dir = util::test_dir("history-old");
        fs::write(
            dir.join("history.json"),
            r#"[{"finished":1,"ok":false,"errors":["Cancelled"]},
                {"finished":2,"ok":false,"errors":["upload A: Failed: 1 items","Cancelled"]},
                {"finished":3,"ok":false,"errors":["download B: boom"]},
                {"finished":4,"ok":true}]"#,
        )
        .unwrap();
        let entries = load(&dir);
        let seen: Vec<(bool, String)> = entries.iter().map(|e| (e.stopped, e.summary())).collect();
        assert_eq!(
            seen,
            [
                (true, "Stopped before it finished".to_string()),
                (true, "Stopped before it finished, after an error: upload A: Failed: 1 items".to_string()),
                (false, "Failed: download B: boom".to_string()),
                (false, "Everything was already up to date".to_string()),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
