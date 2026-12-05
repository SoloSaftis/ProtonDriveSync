//! Sync status of files and folders, worked out from a few small state files
//! and from file timestamps.
//!
//! The sync engine writes, for every synced folder ("pair"), a directory with:
//!
//! * `root`          absolute path of the local folder
//! * `status`        `synced` | `syncing` | `failed` (state of the last/current run),
//!   or `paused` when the person stopped syncing (Quit or Stop)
//! * `synced-until`  unix time; files changed after it have not been uploaded yet
//!
//! The first pair lives directly in the state directory (this is also the
//! layout of the original Python script); further pairs live in
//! `pairs/<id>/` below it.
//!
//! A file is judged by its own timestamps. A folder shows the worst state of
//! everything inside it (failed > syncing > synced). Only the synced folder
//! itself also reflects the state of the run as a whole. While syncing is
//! stopped, what is waiting to be uploaded shows `paused` instead of `syncing`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Seconds a file must have been left alone before it counts as complete
/// while the very first download is still running.
pub const SETTLE_SECONDS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum State {
    Synced = 0,
    Syncing = 1,
    Failed = 2,
    /// Syncing is stopped until the person starts it again. Numbered last so
    /// the values the Dolphin plugin already knows stay the same.
    Paused = 3,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Synced => "synced",
            State::Syncing => "syncing",
            State::Failed => "failed",
            State::Paused => "paused",
        }
    }

    pub fn parse(text: &str) -> Option<State> {
        match text.trim() {
            "synced" => Some(State::Synced),
            "syncing" => Some(State::Syncing),
            "failed" => Some(State::Failed),
            "paused" => Some(State::Paused),
            _ => None,
        }
    }
}

/// What the engine last said about one synced folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Params {
    /// A run is in progress.
    pub syncing: bool,
    /// The last run failed.
    pub failed: bool,
    /// Syncing is stopped.
    pub paused: bool,
    /// `None`: no run has completed yet.
    pub synced_until: Option<i64>,
}

impl Params {
    pub fn new(run: State, synced_until: Option<i64>) -> Params {
        Params { syncing: run == State::Syncing, failed: run == State::Failed, paused: run == State::Paused, synced_until }
    }

    /// State of the run as a whole.
    pub fn run_state(&self) -> State {
        if self.failed {
            State::Failed
        } else if self.paused {
            State::Paused
        } else if self.syncing {
            State::Syncing
        } else {
            State::Synced
        }
    }
}

/// Names the sync engine never uploads: partial downloads, lock files and the
/// KDE per-folder settings file.
pub fn skipped_name(name: &[u8]) -> bool {
    name == b".directory"
        || name.starts_with(b".~lock.")
        || name.ends_with(b".part")
        || name.ends_with(b".crdownload")
        || name.ends_with(b".tmp")
}

/// State of one item from the time it last changed (`max(mtime, ctime)`).
pub fn item_state(changed: i64, p: &Params, now: i64) -> State {
    let pending = match p.synced_until {
        // edited or added since the last completed sync
        Some(until) => changed > until,
        // first download still running: something that has stopped changing is complete
        None => p.syncing && now - changed < SETTLE_SECONDS,
    };
    if !pending {
        State::Synced
    } else if p.failed {
        State::Failed
    } else if p.paused {
        State::Paused
    } else {
        State::Syncing
    }
}

fn changed_time(md: &fs::Metadata) -> i64 {
    md.mtime().max(md.ctime())
}

fn scan_dir(path: &Path, own: &fs::Metadata, p: &Params, now: i64, out: &mut HashMap<PathBuf, State>) -> State {
    let mut worst = State::Synced;
    let mut empty = true;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_bytes();
            if bytes == b".directory" {
                continue;
            }
            empty = false;
            if skipped_name(bytes) {
                continue;
            }
            let child = entry.path();
            let Ok(md) = fs::symlink_metadata(&child) else { continue };
            let file_type = md.file_type();
            let state = if file_type.is_dir() {
                scan_dir(&child, &md, p, now, out)
            } else if file_type.is_file() {
                item_state(changed_time(&md), p, now)
            } else {
                continue; // symlinks and special files are not synced
            };
            worst = worst.max(state);
        }
    }
    // The folder's own date matters when it is empty (a new empty folder still
    // has to be uploaded) and during the first download (entries still arriving).
    if empty || p.synced_until.is_none() {
        worst = worst.max(item_state(changed_time(own), p, now));
    }
    out.insert(path.to_path_buf(), worst);
    worst
}

/// Walks `root` and returns the state of it and of every folder below it.
/// Empty when `root` is not a directory.
pub fn scan_tree(root: &Path, p: &Params, now: i64) -> HashMap<PathBuf, State> {
    let mut out = HashMap::new();
    let Ok(md) = fs::symlink_metadata(root) else { return out };
    if !md.file_type().is_dir() {
        return out;
    }
    let content = scan_dir(root, &md, p, now, &mut out);
    // the synced folder itself also shows that a run is going on or has failed
    out.insert(root.to_path_buf(), content.max(p.run_state()));
    out
}

/// State of one file or folder inside a synced folder, as the file manager
/// shows it (a folder from everything below it). `None` when it does not
/// exist or is never synced.
pub fn path_state(path: &Path, p: &Params, now: i64) -> Option<State> {
    let md = fs::symlink_metadata(path).ok()?;
    if path.file_name().is_some_and(|n| skipped_name(n.as_bytes())) {
        return None;
    }
    if md.file_type().is_dir() {
        let mut below = HashMap::new();
        Some(scan_dir(path, &md, p, now, &mut below))
    } else if md.file_type().is_file() {
        Some(item_state(changed_time(&md), p, now))
    } else {
        None
    }
}

/// One synced folder as described by its state files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    pub params: Params,
}

fn read_trimmed(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn read_root(dir: &Path) -> Option<Root> {
    let root = read_trimmed(&dir.join("root"))?;
    let path = PathBuf::from(root);
    if !path.is_absolute() {
        return None;
    }
    let run = State::parse(&read_trimmed(&dir.join("status"))?)?;
    let synced_until = read_trimmed(&dir.join("synced-until")).and_then(|t| t.parse::<f64>().ok()).map(|t| t as i64);
    Some(Root { path: clean(&path), params: Params::new(run, synced_until) })
}

/// Removes trailing slashes and `.` components; does not touch the file system.
fn clean(path: &Path) -> PathBuf {
    path.components().collect()
}

/// The directories that hold state files: `state_dir` itself and every
/// directory in `state_dir/pairs`.
pub fn state_dirs(state_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![state_dir.to_path_buf()];
    if let Ok(entries) = fs::read_dir(state_dir.join("pairs")) {
        let mut pairs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        pairs.sort();
        dirs.extend(pairs);
    }
    dirs
}

/// Reads every synced folder the engine knows about.
pub fn read_roots(state_dir: &Path) -> Vec<Root> {
    state_dirs(state_dir).iter().filter_map(|d| read_root(d)).collect()
}

/// Result of a scan of every root.
#[derive(Debug, Default, Clone)]
pub struct Scan {
    dirs: HashMap<PathBuf, State>,
}

impl Scan {
    pub fn run(roots: &[Root], now: i64) -> Scan {
        let mut dirs = HashMap::new();
        for root in roots {
            dirs.extend(scan_tree(&root.path, &root.params, now));
        }
        Scan { dirs }
    }

    pub fn dir_state(&self, path: &Path) -> Option<State> {
        self.dirs.get(path).copied()
    }

    pub fn len(&self) -> usize {
        self.dirs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }
}

/// Answer for one path shown by a file manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Not inside a synced folder, or something that is never synced.
    None,
    /// A folder inside a synced folder that has not been scanned yet.
    UnknownDir,
    State(State),
}

/// The root that contains `path` (the innermost one if roots are nested).
pub fn root_of<'a>(roots: &'a [Root], path: &Path) -> Option<&'a Root> {
    roots.iter().filter(|r| path.starts_with(&r.path)).max_by_key(|r| r.path.as_os_str().len())
}

/// State of `path` (an absolute, clean path). Folders are answered from `scan`.
pub fn query(roots: &[Root], scan: Option<&Scan>, path: &Path, now: i64) -> Answer {
    let Some(root) = root_of(roots, path) else { return Answer::None };
    let name = path.file_name().unwrap_or(OsStr::new(""));
    if path != root.path && skipped_name(name.as_bytes()) {
        return Answer::None;
    }
    let Ok(md) = fs::symlink_metadata(path) else { return Answer::None };
    let file_type = md.file_type();
    if file_type.is_dir() {
        match scan.and_then(|s| s.dir_state(path)) {
            Some(state) => Answer::State(state),
            None => Answer::UnknownDir,
        }
    } else if file_type.is_file() {
        Answer::State(item_state(changed_time(&md), &root.params, now))
    } else {
        Answer::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> i64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pds-status-{tag}-{}-{}", std::process::id(), now()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn params(run: State, until: Option<i64>) -> Params {
        Params::new(run, until)
    }

    #[test]
    fn single_paths() {
        let dir = temp_dir("path");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/a.txt"), b"a").unwrap();
        fs::write(dir.join("x.part"), b"a").unwrap();
        let synced = params(State::Synced, Some(now() + 10));
        assert_eq!(path_state(&dir.join("sub"), &synced, now()), Some(State::Synced));
        assert_eq!(path_state(&dir.join("sub/a.txt"), &synced, now()), Some(State::Synced));
        assert_eq!(path_state(&dir.join("x.part"), &synced, now()), None);
        assert_eq!(path_state(&dir.join("missing"), &synced, now()), None);
        let changed = params(State::Synced, Some(now() - 100));
        assert_eq!(path_state(&dir.join("sub"), &changed, now()), Some(State::Syncing));
        let stopped = params(State::Paused, Some(now() - 100));
        assert_eq!(path_state(&dir.join("sub/a.txt"), &stopped, now()), Some(State::Paused));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skipped_names() {
        for name in [".directory", ".~lock.report.odt#", "movie.mkv.part", "a.crdownload", "x.tmp"] {
            assert!(skipped_name(name.as_bytes()), "{name}");
        }
        for name in ["report.odt", ".hidden", "part", "tmp", "a.parts"] {
            assert!(!skipped_name(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn item_rules_after_a_completed_sync() {
        let p = params(State::Synced, Some(1000));
        assert_eq!(item_state(1000, &p, 5000), State::Synced);
        assert_eq!(item_state(1001, &p, 5000), State::Syncing);
        let p = params(State::Failed, Some(1000));
        assert_eq!(item_state(999, &p, 5000), State::Synced);
        assert_eq!(item_state(1001, &p, 5000), State::Failed);
        let p = params(State::Syncing, Some(1000));
        assert_eq!(item_state(1001, &p, 5000), State::Syncing);
    }

    #[test]
    fn stopped_syncing() {
        assert_eq!(State::parse("paused\n"), Some(State::Paused));
        assert_eq!(State::Paused.as_str(), "paused");
        assert_eq!(State::Paused as u8, 3, "the plugin knows the states by number");
        let p = params(State::Paused, Some(1000));
        assert_eq!(p.run_state(), State::Paused);
        assert_eq!(item_state(999, &p, 5000), State::Synced);
        assert_eq!(item_state(1001, &p, 5000), State::Paused, "waiting to be uploaded, but stopped");
        // stopped during the first download: nothing is arriving any more
        assert_eq!(item_state(5000, &params(State::Paused, None), 5000), State::Synced);

        let root = temp_dir("paused");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/file.txt"), b"x").unwrap();
        let t = now();
        let scan = scan_tree(&root, &params(State::Paused, Some(t + 10)), t);
        assert_eq!(scan[&root.join("a")], State::Synced);
        assert_eq!(scan[&root], State::Paused, "the synced folder shows that syncing is stopped");
        let scan = scan_tree(&root, &params(State::Paused, Some(t - 10)), t);
        assert_eq!(scan[&root.join("a")], State::Paused);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn item_rules_during_first_download() {
        let p = params(State::Syncing, None);
        assert_eq!(item_state(5000 - 59, &p, 5000), State::Syncing);
        assert_eq!(item_state(5000 - 60, &p, 5000), State::Synced);
        // not running: nothing is known to be pending
        assert_eq!(item_state(5000, &params(State::Failed, None), 5000), State::Synced);
        assert_eq!(item_state(5000, &params(State::Synced, None), 5000), State::Synced);
    }

    #[test]
    fn folders_show_the_worst_state_of_their_contents() {
        let root = temp_dir("worst");
        fs::create_dir_all(root.join("a/deep")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("a/deep/file.txt"), b"x").unwrap();
        fs::write(root.join("b/file.txt"), b"x").unwrap();
        fs::write(root.join("b/ignored.tmp"), b"x").unwrap();
        let t = now();

        // everything was written before the last completed sync
        let p = params(State::Synced, Some(t + 10));
        let scan = scan_tree(&root, &p, t);
        for dir in ["", "a", "a/deep", "b", "empty"] {
            assert_eq!(scan[&root.join(dir)], State::Synced, "{dir}");
        }

        // everything was written after it: all pending, including the new empty folder
        let p = params(State::Synced, Some(t - 10));
        let scan = scan_tree(&root, &p, t);
        for dir in ["", "a", "a/deep", "b", "empty"] {
            assert_eq!(scan[&root.join(dir)], State::Syncing, "{dir}");
        }

        // ... and red once the run that should have uploaded them failed
        let p = params(State::Failed, Some(t - 10));
        let scan = scan_tree(&root, &p, t);
        assert_eq!(scan[&root.join("a")], State::Failed);
        assert_eq!(scan[&root], State::Failed);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_root_reflects_the_run() {
        let root = temp_dir("root");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/file.txt"), b"x").unwrap();
        let t = now();
        let scan = scan_tree(&root, &params(State::Syncing, Some(t + 10)), t);
        assert_eq!(scan[&root.join("a")], State::Synced);
        assert_eq!(scan[&root], State::Syncing);
        let scan = scan_tree(&root, &params(State::Failed, Some(t + 10)), t);
        assert_eq!(scan[&root.join("a")], State::Synced);
        assert_eq!(scan[&root], State::Failed);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn skipped_files_and_symlinks_do_not_count() {
        let root = temp_dir("skip");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/partial.part"), b"x").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", root.join("a/link")).unwrap();
        let t = now();
        // pending by date, but nothing in the folder is ever uploaded and it is not empty
        let scan = scan_tree(&root, &params(State::Synced, Some(t - 10)), t);
        assert_eq!(scan[&root.join("a")], State::Synced);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reads_legacy_and_pair_state_dirs() {
        let state = temp_dir("state");
        fs::write(state.join("root"), "/data/one/\n").unwrap();
        fs::write(state.join("status"), "syncing\n").unwrap();
        fs::create_dir_all(state.join("pairs/work")).unwrap();
        fs::write(state.join("pairs/work/root"), "/data/two\n").unwrap();
        fs::write(state.join("pairs/work/status"), "failed\n").unwrap();
        fs::write(state.join("pairs/work/synced-until"), "1700000000\n").unwrap();
        fs::create_dir_all(state.join("pairs/broken")).unwrap();
        fs::write(state.join("pairs/broken/root"), "relative/path\n").unwrap();
        fs::write(state.join("pairs/broken/status"), "synced\n").unwrap();

        let roots = read_roots(&state);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].path, PathBuf::from("/data/one"));
        assert_eq!(roots[0].params, params(State::Syncing, None));
        assert_eq!(roots[1].path, PathBuf::from("/data/two"));
        assert_eq!(roots[1].params, params(State::Failed, Some(1_700_000_000)));
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn query_answers() {
        let root = temp_dir("query");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/file.txt"), b"x").unwrap();
        fs::write(root.join("a/x.part"), b"x").unwrap();
        let t = now();
        let roots = vec![Root { path: root.clone(), params: params(State::Synced, Some(t + 10)) }];
        assert_eq!(query(&roots, None, Path::new("/somewhere/else"), t), Answer::None);
        assert_eq!(query(&roots, None, &root.join("a"), t), Answer::UnknownDir);
        assert_eq!(query(&roots, None, &root.join("a/file.txt"), t), Answer::State(State::Synced));
        assert_eq!(query(&roots, None, &root.join("a/x.part"), t), Answer::None);
        assert_eq!(query(&roots, None, &root.join("a/missing"), t), Answer::None);
        let scan = Scan::run(&roots, t);
        assert_eq!(query(&roots, Some(&scan), &root.join("a"), t), Answer::State(State::Synced));
        assert_eq!(query(&roots, Some(&scan), &root, t), Answer::State(State::Synced));
        // a sibling whose name merely starts with the root's name is outside
        let sibling = PathBuf::from(format!("{}-other", root.display()));
        assert_eq!(query(&roots, Some(&scan), &sibling, t), Answer::None);
        fs::remove_dir_all(&root).unwrap();
    }
}
