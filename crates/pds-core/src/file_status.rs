//! The sync status of an item in My files, as the window's file list shows
//! it: found through the synced folder that holds it and its local copy,
//! with the same rules the file manager's emblems use (`pds_status`).

use std::path::{Path, PathBuf};

use pds_status::{Root, State};

use crate::cli;
use crate::config::{Config, Pair};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// The local copy's state.
    Local(State),
    /// On Drive only; the next sync downloads it.
    WaitingToDownload,
    /// In a synced folder that only uploads, and not on this computer.
    NotDownloaded,
    /// Its name matches the folder's exclude patterns, or is never synced.
    Excluded,
    /// In a synced folder that is turned off.
    SyncOff,
    /// Not in any synced folder.
    OnlineOnly,
}

impl FileStatus {
    /// (icon, words)
    pub fn describe(self) -> (&'static str, &'static str) {
        match self {
            FileStatus::Local(State::Synced) => ("emblem-protonsync-synced", "Synced"),
            FileStatus::Local(State::Syncing) => ("emblem-protonsync-syncing", "Waiting to sync"),
            FileStatus::Local(State::Failed) => ("emblem-protonsync-failed", "Not synced: the last sync failed"),
            FileStatus::Local(State::Paused) => ("emblem-protonsync-paused", "Not synced: syncing is paused"),
            FileStatus::WaitingToDownload => ("emblem-protonsync-syncing", "Waiting to download"),
            FileStatus::NotDownloaded => ("weather-overcast-symbolic", "Online only (this folder only uploads)"),
            FileStatus::Excluded => ("action-unavailable-symbolic", "Not synced (excluded)"),
            FileStatus::SyncOff => ("media-playback-pause-symbolic", "Online only (syncing this folder is off)"),
            FileStatus::OnlineOnly => ("weather-overcast-symbolic", "Online only"),
        }
    }
}

/// The local file for a Drive path at or below the pair's Drive folder, and
/// the names from the pair's folder down to it.
pub fn local_of(pair: &Pair, remote: &str) -> Option<(PathBuf, Vec<String>)> {
    let mut names = Vec::new();
    let mut current = remote.to_string();
    while current != pair.remote {
        let (parent, name) = cli::split_remote(&current)?;
        names.push(name);
        current = parent;
    }
    names.reverse();
    let local = names.iter().fold(pair.local_path(), |path, name| path.join(name));
    Some((local, names))
}

/// The synced folder holding `remote` (the innermost if they are nested).
fn pair_of<'a>(config: &'a Config, remote: &str) -> Option<(&'a Pair, PathBuf, Vec<String>)> {
    config
        .pairs
        .iter()
        .filter_map(|pair| local_of(pair, remote).map(|(local, names)| (pair, local, names)))
        .min_by_key(|(_, _, names)| names.len())
}

fn excluded(pair: &Pair, names: &[String]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let patterns: Vec<glob::Pattern> = pair.exclude.iter().filter_map(|p| glob::Pattern::new(p).ok()).collect();
    names.iter().any(|name| {
        name.contains('/')
            || pds_status::skipped_name(std::ffi::OsStr::new(name).as_bytes())
            || patterns.iter().any(|p| p.matches(name))
    })
}

/// Status of the Drive item `remote` (a path the CLI lists). `roots` are
/// the synced folders' state files (`pds_status::read_roots`). Folders are
/// scanned below, so call this off the GUI thread.
pub fn status(config: &Config, roots: &[Root], remote: &str, now: i64) -> FileStatus {
    let Some((pair, local, names)) = pair_of(config, remote) else { return FileStatus::OnlineOnly };
    if !pair.enabled {
        return FileStatus::SyncOff;
    }
    if excluded(pair, &names) {
        return FileStatus::Excluded;
    }
    if std::fs::symlink_metadata(&local).is_err() {
        return if pair.direction.downloads() { FileStatus::WaitingToDownload } else { FileStatus::NotDownloaded };
    }
    let root = clean(&pair.local_path());
    let params = match roots.iter().find(|r| r.path == root) {
        Some(found) => found.params.clone(),
        // never synced yet
        None => return FileStatus::Local(if config.paused { State::Paused } else { State::Syncing }),
    };
    match pds_status::path_state(&root, &local, &params, now) {
        Some(state) => FileStatus::Local(state),
        None => FileStatus::Excluded,
    }
}

fn clean(path: &Path) -> PathBuf {
    path.components().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Direction;
    use pds_status::Params;

    fn pair(local: &Path, remote: &str, direction: Direction) -> Pair {
        Pair {
            id: "p".into(),
            enabled: true,
            local: local.display().to_string(),
            remote: remote.into(),
            direction,
            exclude: vec!["*.iso".into()],
        }
    }

    #[test]
    fn maps_drive_paths_to_local_files() {
        let p = pair(Path::new("/home/u/Drive"), "/my-files", Direction::default());
        assert_eq!(local_of(&p, "/my-files").unwrap().0, PathBuf::from("/home/u/Drive"));
        assert_eq!(local_of(&p, "/my-files/A/b.txt").unwrap(), (PathBuf::from("/home/u/Drive/A/b.txt"), vec!["A".into(), "b.txt".into()]));
        let sub = pair(Path::new("/home/u/Work"), "/my-files/Work", Direction::default());
        assert_eq!(local_of(&sub, "/my-files/Work/x").unwrap().0, PathBuf::from("/home/u/Work/x"));
        assert!(local_of(&sub, "/my-files/Other/x").is_none());
        assert!(local_of(&sub, "/my-files/Workshop").is_none());
    }

    #[test]
    fn statuses() {
        let dir = crate::util::test_dir("file-status");
        let local = dir.join("Drive");
        std::fs::create_dir_all(local.join("A")).unwrap();
        std::fs::write(local.join("A/old.txt"), b"x").unwrap();
        std::fs::write(local.join("big.iso"), b"x").unwrap();
        let now = crate::util::now_secs();
        let mut config = Config { pairs: vec![pair(&local, "/my-files/Sync", Direction::default())], ..Config::default() };
        let roots = vec![Root { path: local.clone(), params: Params::new(State::Synced, Some(now + 10)) }];
        let st = |c: &Config, r: &str| status(c, &roots, r, now);
        assert_eq!(st(&config, "/my-files/Sync/A/old.txt"), FileStatus::Local(State::Synced));
        assert_eq!(st(&config, "/my-files/Sync/A"), FileStatus::Local(State::Synced));
        assert_eq!(st(&config, "/my-files/Sync/new.txt"), FileStatus::WaitingToDownload);
        assert_eq!(st(&config, "/my-files/Sync/big.iso"), FileStatus::Excluded);
        assert_eq!(st(&config, "/my-files/Sync/.~lock.a#"), FileStatus::Excluded);
        assert_eq!(st(&config, "/my-files/Elsewhere"), FileStatus::OnlineOnly);
        assert_eq!(st(&config, "/my-files"), FileStatus::OnlineOnly);
        let edited = Params::new(State::Synced, Some(now - 100));
        let roots_edited = vec![Root { path: local.clone(), params: edited }];
        assert_eq!(status(&config, &roots_edited, "/my-files/Sync/A/old.txt", now), FileStatus::Local(State::Syncing));
        assert_eq!(status(&config, &[], "/my-files/Sync/A/old.txt", now), FileStatus::Local(State::Syncing));
        config.pairs[0].direction = Direction::UploadOnly;
        assert_eq!(st(&config, "/my-files/Sync/new.txt"), FileStatus::NotDownloaded);
        config.pairs[0].enabled = false;
        assert_eq!(st(&config, "/my-files/Sync/A/old.txt"), FileStatus::SyncOff);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
