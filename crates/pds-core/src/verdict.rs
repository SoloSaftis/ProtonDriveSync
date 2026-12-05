//! One plain answer to "is everything synced?", for the window, the tray and
//! `proton-drive-sync status`. It follows the same rules as the file
//! manager's emblems (`pds_status`), so the answer and the green marks agree.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::config::{Config, Pair};
use crate::engine::{self, Round};
use crate::status::{self, State};
use crate::util;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Verdict {
    /// Every synced folder has finished a sync, the last one went well, and
    /// nothing here has changed since.
    pub synced: bool,
    /// `Everything is synced`, `Not synced yet` or `Not synced`.
    pub headline: String,
    /// Why, in one or two sentences.
    pub detail: String,
    /// Files and empty folders here that are not on Drive yet.
    pub waiting: usize,
    /// When the synced folders were last all checked with Drive (the oldest
    /// of their last completed syncs).
    pub last_complete: Option<i64>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn clean(path: &Path) -> PathBuf {
    path.components().collect()
}

/// What the first sync of one folder has done: (top-level items done, items).
fn first_sync_progress(pair: &Pair, state: &Path) -> (usize, usize) {
    let patterns: Vec<glob::Pattern> = pair.exclude.iter().filter_map(|p| glob::Pattern::new(p).ok()).collect();
    let Ok(entries) = std::fs::read_dir(pair.local_path()) else { return (0, 0) };
    let tops: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || t.is_file()))
        .map(|e| e.file_name())
        .filter(|n| !status::skipped_name(n.as_bytes()) && !patterns.iter().any(|p| p.matches(&n.to_string_lossy())))
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    let round = Round::load(state).unwrap_or_default();
    let done = tops
        .iter()
        .filter(|t| round.uploaded.contains_key(*t) || (round.first_run && round.downloaded.contains_key(*t)))
        .count();
    (done, tops.len())
}

/// The answer for the enabled synced folders in `config`, whose state is
/// below `state_dir`. Walks the folders (a few hundred milliseconds for tens
/// of thousands of files), so call it off the GUI thread.
pub fn check(config: &Config, state_dir: &Path, now: i64) -> Verdict {
    let pairs: Vec<&Pair> = config.enabled_pairs().collect();
    if pairs.is_empty() {
        return Verdict {
            headline: "No folder is synced".into(),
            detail: "Add a folder on the My computer page to sync it with Proton Drive.".into(),
            ..Verdict::default()
        };
    }
    let running = engine::is_running(state_dir);
    let (mut waiting, mut failed, mut never) = (0usize, false, 0usize);
    let (mut done, mut total) = (0usize, 0usize);
    let mut last_complete = Some(i64::MAX);
    for pair in &pairs {
        let state = engine::pair_state_dir(state_dir, &pair.id);
        let root = status::read_root(&state).filter(|r| r.path == clean(&pair.local_path()));
        let completed = util::mtime_secs(&state.join("last-success"));
        last_complete = last_complete.zip(completed).map(|(a, b)| a.min(b));
        let Some(root) = root else {
            never += 1; // never run, or the folder was changed since
            continue;
        };
        failed |= root.params.run_state() == State::Failed;
        if root.params.synced_until.is_none() || completed.is_none() {
            never += 1;
            let (d, t) = first_sync_progress(pair, &state);
            done += d;
            total += t;
        }
        let patterns: Vec<glob::Pattern> = pair.exclude.iter().filter_map(|p| glob::Pattern::new(p).ok()).collect();
        let skip = |name: &OsStr| patterns.iter().any(|p| p.matches(&name.to_string_lossy()));
        waiting += status::count_unsynced(&root.path, &root.params, now, &skip);
    }
    let last_complete = last_complete.filter(|&t| t != i64::MAX);
    let why_not = if running {
        "It is syncing now."
    } else if config.paused {
        "Syncing is paused; click Resume sync to go on."
    } else if failed {
        "The last sync failed; it is tried again at the next sync."
    } else {
        "This happens at the next sync."
    };
    let (synced, headline, detail) = if never > 0 {
        let progress = if total > 0 {
            format!("The first sync has not finished: {done} of {} here are done. ", plural(total, "item", "items"))
        } else {
            "The first sync has not finished. ".to_string()
        };
        (false, "Not synced yet", format!("{progress}{why_not}"))
    } else if waiting > 0 {
        let what = plural(waiting, "file or folder here is", "files or folders here are");
        (false, "Not synced", format!("{what} not on Proton Drive yet. {why_not}"))
    } else if failed {
        (false, "Not synced", "The last sync failed, so new files on Proton Drive may be missing here. It is tried again at the next sync.".to_string())
    } else {
        let now_doing = if running {
            " Checking Proton Drive for changes now."
        } else if config.paused {
            " Syncing is paused, so new changes wait until you resume it."
        } else {
            ""
        };
        (true, "Everything is synced", format!("All files here are on Proton Drive.{now_doing}"))
    };
    Verdict { synced, headline: headline.into(), detail, waiting, last_complete }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn answers() {
        let dir = util::test_dir("verdict");
        let local = dir.join("local");
        let state = dir.join("state");
        fs::create_dir_all(local.join("Docs")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(local.join("Docs/a.txt"), "a").unwrap();
        let mut config = Config {
            pairs: vec![Pair { id: "default".into(), local: local.display().to_string(), ..Pair::default() }],
            ..Config::default()
        };
        let now = util::now_secs();

        // never run
        let v = check(&config, &state, now);
        assert!(!v.synced);
        assert_eq!(v.headline, "Not synced yet");

        // first sync under way: Docs not done
        fs::write(state.join("root"), format!("{}\n", local.display())).unwrap();
        fs::write(state.join("status"), "failed\n").unwrap();
        fs::write(state.join("round-progress"), "").unwrap();
        let v = check(&config, &state, now);
        assert_eq!((v.synced, v.headline.as_str(), v.waiting), (false, "Not synced yet", 1));
        assert!(v.detail.contains("0 of 1 item here are done"), "{}", v.detail);
        assert!(v.detail.contains("last sync failed"), "{}", v.detail);

        // complete, and nothing changed since
        fs::write(state.join("status"), "synced\n").unwrap();
        fs::remove_file(state.join("round-progress")).unwrap();
        fs::write(state.join("synced-until"), format!("{}\n", now + 5)).unwrap();
        util::touch(&state.join("last-success")).unwrap();
        let v = check(&config, &state, now);
        assert!(v.synced, "{v:?}");
        assert_eq!(v.headline, "Everything is synced");
        assert!(v.last_complete.is_some());
        config.paused = true;
        assert!(check(&config, &state, now).detail.contains("paused"));
        config.paused = false;

        // a change waits; an excluded one does not count
        fs::write(state.join("synced-until"), format!("{}\n", now - 5)).unwrap();
        config.pairs[0].exclude = vec!["Docs".into()];
        assert!(check(&config, &state, now).synced);
        config.pairs[0].exclude.clear();
        let v = check(&config, &state, now);
        assert_eq!((v.synced, v.headline.as_str(), v.waiting), (false, "Not synced", 1));
        assert!(v.detail.starts_with("1 file or folder here is not on Proton Drive yet."), "{}", v.detail);

        // a failed run with nothing waiting: Drive's side may be missing
        fs::write(state.join("synced-until"), format!("{}\n", now + 5)).unwrap();
        fs::write(state.join("status"), "failed\n").unwrap();
        let v = check(&config, &state, now);
        assert!(!v.synced && v.detail.contains("may be missing"), "{v:?}");

        config.pairs[0].enabled = false;
        assert_eq!(check(&config, &state, now).headline, "No folder is synced");
        fs::remove_dir_all(&dir).unwrap();
    }
}
