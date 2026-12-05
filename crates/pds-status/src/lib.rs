//! Sync status of files and folders, worked out from a few small state files
//! and from file timestamps.
//!
//! The sync engine writes, for every synced folder ("pair"), a directory with:
//!
//! * `root`          absolute path of the local folder
//! * `status`        `synced` | `syncing` | `failed` (state of the last/current run),
//!   or `paused` when the person stopped syncing (Quit or Stop)
//! * `synced-until`  unix time; files changed after it have not been uploaded yet
//! * `round-progress` only while a sync round is unfinished: per top-level
//!   item, what is already in line with Drive (see [`Cover`])
//!
//! The first pair lives directly in the state directory (this is also the
//! layout of the original Python script); further pairs live in
//! `pairs/<id>/` below it.
//!
//! A file is judged by its own timestamps. A folder shows the worst state of
//! everything inside it (failed > syncing > synced). Only the synced folder
//! itself also reflects the state of the run as a whole. While syncing is
//! stopped, what is waiting to be uploaded shows `paused` instead of `syncing`.
//!
//! Until the first sync has finished, nothing is green unless the round's
//! progress says that part is done: a top-level item counts once it was
//! checked or uploaded, a downloaded file once its download is complete.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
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
    /// The unfinished round's progress by top-level name (`round-progress`);
    /// `None` when no round is going on (or an older engine wrote the state).
    pub round: Option<BTreeMap<OsString, Cover>>,
}

/// What an unfinished sync round has already brought in line with Drive
/// below one top-level item, in unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cover {
    /// Checked or uploaded: everything changed at or before this is on Drive.
    pub before: Option<i64>,
    /// Downloads of it: files written within one of these came from Drive.
    pub windows: Vec<(i64, i64)>,
}

impl Cover {
    pub fn covers(&self, changed: i64) -> bool {
        self.before.is_some_and(|b| changed <= b) || self.windows.iter().any(|&(from, to)| from <= changed && changed <= to)
    }
}

fn escape_name(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    for &b in name {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            _ => out.push(b),
        }
    }
    out
}

fn unescape_name(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.iter();
    while let Some(&b) = bytes.next() {
        match (b, bytes.as_slice().first()) {
            (b'\\', Some(b'n')) => {
                out.push(b'\n');
                bytes.next();
            }
            (b'\\', Some(b'\\')) => {
                out.push(b'\\');
                bytes.next();
            }
            _ => out.push(b),
        }
    }
    out
}

/// The `round-progress` file: one line per fact, `U <seconds> - <name>` (checked
/// or uploaded up to then) or `D <from> <to> <name>` (downloaded then), names
/// with `\` and newlines escaped.
pub fn format_round(covers: &BTreeMap<OsString, Cover>) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, cover) in covers {
        let name = escape_name(name.as_bytes());
        if let Some(before) = cover.before {
            out.extend_from_slice(format!("U {before} - ").as_bytes());
            out.extend_from_slice(&name);
            out.push(b'\n');
        }
        for (from, to) in &cover.windows {
            out.extend_from_slice(format!("D {from} {to} ").as_bytes());
            out.extend_from_slice(&name);
            out.push(b'\n');
        }
    }
    out
}

/// Reads what [`format_round`] wrote; lines it does not understand are skipped.
pub fn parse_round(text: &[u8]) -> BTreeMap<OsString, Cover> {
    let mut covers: BTreeMap<OsString, Cover> = BTreeMap::new();
    for line in text.split(|&b| b == b'\n') {
        let mut parts = line.splitn(4, |&b| b == b' ');
        let (Some(kind), Some(a), Some(b), Some(name)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let number = |t: &[u8]| std::str::from_utf8(t).ok().and_then(|t| t.parse::<i64>().ok());
        let name = OsString::from(OsStr::from_bytes(&unescape_name(name)));
        if name.is_empty() {
            continue;
        }
        match (kind, number(a), number(b)) {
            (b"U", Some(before), _) => {
                let cover = covers.entry(name).or_default();
                cover.before = cover.before.max(Some(before));
            }
            (b"D", Some(from), Some(to)) if from <= to => covers.entry(name).or_default().windows.push((from, to)),
            _ => {}
        }
    }
    covers
}

impl Params {
    pub fn new(run: State, synced_until: Option<i64>) -> Params {
        Params {
            syncing: run == State::Syncing,
            failed: run == State::Failed,
            paused: run == State::Paused,
            synced_until,
            round: None,
        }
    }

    pub fn with_round(mut self, round: Option<BTreeMap<OsString, Cover>>) -> Params {
        self.round = round;
        self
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

/// State of one item from the time it last changed (`max(mtime, ctime)`),
/// without knowing which top-level item it belongs to.
pub fn item_state(changed: i64, p: &Params, now: i64) -> State {
    entry_state(None, changed, p, now)
}

/// State of one item below the top-level item `top` (`None` for the synced
/// folder itself) from the time it last changed (`max(mtime, ctime)`).
pub fn entry_state(top: Option<&OsStr>, changed: i64, p: &Params, now: i64) -> State {
    let covered = || {
        let round = p.round.as_ref();
        top.and_then(|t| round?.get(t)).is_some_and(|cover| cover.covers(changed))
    };
    let pending = match (&p.round, p.synced_until) {
        // this round already checked, uploaded or downloaded it
        (Some(_), _) if covered() => false,
        // edited or added since the last completed sync
        (_, Some(until)) => changed > until,
        // never synced completely, and this round has not got to it yet
        (Some(_), None) => true,
        // an older engine's first download: what has stopped changing is complete
        (None, None) => p.syncing && now - changed < SETTLE_SECONDS,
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

/// `top`: the top-level item `path` is in (`None` for the synced folder).
fn scan_dir(
    path: &Path,
    top: Option<&OsStr>,
    own: &fs::Metadata,
    p: &Params,
    now: i64,
    out: &mut HashMap<PathBuf, State>,
) -> State {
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
            let child_top = Some(top.unwrap_or(name.as_os_str()));
            let state = if file_type.is_dir() {
                scan_dir(&child, child_top, &md, p, now, out)
            } else if file_type.is_file() {
                entry_state(child_top, changed_time(&md), p, now)
            } else {
                continue; // symlinks and special files are not synced
            };
            worst = worst.max(state);
        }
    }
    // The folder's own date matters when it is empty (a new empty folder still
    // has to be uploaded) and during the first sync (entries still arriving).
    // The synced folder's own date says nothing: its state is the run's.
    if (empty || p.synced_until.is_none()) && (top.is_some() || p.round.is_none()) {
        worst = worst.max(entry_state(top, changed_time(own), p, now));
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
    let content = scan_dir(root, None, &md, p, now, &mut out);
    // the synced folder itself also shows that a run is going on or has failed
    out.insert(root.to_path_buf(), content.max(p.run_state()));
    out
}

/// The top-level item of the synced folder `root` that `path` is in;
/// `None` for the synced folder itself (or a path outside it).
pub fn top_of<'a>(root: &Path, path: &'a Path) -> Option<&'a OsStr> {
    path.strip_prefix(root).ok()?.components().next().map(|c| c.as_os_str())
}

/// State of one file or folder inside the synced folder `root`, as the file
/// manager shows it (a folder from everything below it). `None` when it does
/// not exist or is never synced.
pub fn path_state(root: &Path, path: &Path, p: &Params, now: i64) -> Option<State> {
    let md = fs::symlink_metadata(path).ok()?;
    if path.file_name().is_some_and(|n| skipped_name(n.as_bytes())) {
        return None;
    }
    let top = top_of(root, path);
    if md.file_type().is_dir() {
        let mut below = HashMap::new();
        Some(scan_dir(path, top, &md, p, now, &mut below))
    } else if md.file_type().is_file() {
        Some(entry_state(top, changed_time(&md), p, now))
    } else {
        None
    }
}

/// How many files and empty folders below the synced folder `root` are not
/// green, leaving out the names `skip` says are never synced (they and
/// everything below them).
pub fn count_unsynced(root: &Path, p: &Params, now: i64, skip: &dyn Fn(&OsStr) -> bool) -> usize {
    let mut count = 0;
    let mut stack: Vec<(PathBuf, Option<OsString>)> = vec![(root.to_path_buf(), None)];
    while let Some((dir, top)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut empty = true;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.as_bytes() == b".directory" {
                continue;
            }
            empty = false;
            if skipped_name(name.as_bytes()) || skip(&name) {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(entry.path()) else { continue };
            let child_top = top.clone().unwrap_or_else(|| name.clone());
            if md.file_type().is_dir() {
                stack.push((entry.path(), Some(child_top)));
            } else if md.file_type().is_file()
                && entry_state(Some(&child_top), changed_time(&md), p, now) != State::Synced
            {
                count += 1;
            }
        }
        if empty {
            if let (Some(top), Ok(md)) = (&top, fs::symlink_metadata(&dir)) {
                if entry_state(Some(top), changed_time(&md), p, now) != State::Synced {
                    count += 1;
                }
            }
        }
    }
    count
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

/// Name of the file holding an unfinished round's progress.
pub const ROUND_PROGRESS: &str = "round-progress";

/// One synced folder from the state files in `dir`.
pub fn read_root(dir: &Path) -> Option<Root> {
    let root = read_trimmed(&dir.join("root"))?;
    let path = PathBuf::from(root);
    if !path.is_absolute() {
        return None;
    }
    let run = State::parse(&read_trimmed(&dir.join("status"))?)?;
    let synced_until = read_trimmed(&dir.join("synced-until")).and_then(|t| t.parse::<f64>().ok()).map(|t| t as i64);
    let round = fs::read(dir.join(ROUND_PROGRESS)).ok().map(|text| parse_round(&text));
    Some(Root { path: clean(&path), params: Params::new(run, synced_until).with_round(round) })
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
        Answer::State(entry_state(top_of(&root.path, path), changed_time(&md), &root.params, now))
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
        assert_eq!(path_state(&dir, &dir.join("sub"), &synced, now()), Some(State::Synced));
        assert_eq!(path_state(&dir, &dir.join("sub/a.txt"), &synced, now()), Some(State::Synced));
        assert_eq!(path_state(&dir, &dir.join("x.part"), &synced, now()), None);
        assert_eq!(path_state(&dir, &dir.join("missing"), &synced, now()), None);
        let changed = params(State::Synced, Some(now() - 100));
        assert_eq!(path_state(&dir, &dir.join("sub"), &changed, now()), Some(State::Syncing));
        let stopped = params(State::Paused, Some(now() - 100));
        assert_eq!(path_state(&dir, &dir.join("sub/a.txt"), &stopped, now()), Some(State::Paused));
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

    fn cover(before: Option<i64>, windows: &[(i64, i64)]) -> Cover {
        Cover { before, windows: windows.to_vec() }
    }

    #[test]
    fn round_progress_file() {
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("Photos"), cover(Some(100), &[(10, 20), (30, 40)]));
        covers.insert(OsString::from("odd name\\with\nnewline and  spaces"), cover(None, &[(5, 6)]));
        covers.insert(OsString::from("only uploaded"), cover(Some(7), &[]));
        let text = format_round(&covers);
        assert_eq!(text.iter().filter(|&&b| b == b'\n').count(), 5);
        assert_eq!(parse_round(&text), covers);
        assert!(parse_round(b"junk\nD 9 1 backwards\nU x - bad\nU 5 -\n").is_empty());
        assert!(cover(Some(100), &[(150, 160)]).covers(100));
        assert!(!cover(Some(100), &[(150, 160)]).covers(101));
        assert!(cover(Some(100), &[(150, 160)]).covers(155));
        assert!(!cover(None, &[(150, 160)]).covers(161));
    }

    #[test]
    fn first_sync_shows_only_what_is_done() {
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("checked"), cover(Some(1000), &[]));
        covers.insert(OsString::from("downloaded"), cover(None, &[(900, 950)]));
        let syncing = params(State::Syncing, None).with_round(Some(covers.clone()));
        fn top(name: &str) -> Option<&OsStr> {
            Some(OsStr::new(name))
        }
        assert_eq!(entry_state(top("checked"), 1000, &syncing, 5000), State::Synced);
        assert_eq!(entry_state(top("checked"), 1001, &syncing, 5000), State::Syncing, "changed after the check");
        assert_eq!(entry_state(top("downloaded"), 920, &syncing, 5000), State::Synced);
        assert_eq!(entry_state(top("downloaded"), 800, &syncing, 5000), State::Syncing, "was here before, not checked yet");
        assert_eq!(entry_state(top("not yet"), 10, &syncing, 5000), State::Syncing, "settled long ago, but not checked");
        assert_eq!(entry_state(None, 10, &syncing, 5000), State::Syncing);
        let failed = params(State::Failed, None).with_round(Some(covers.clone()));
        assert_eq!(entry_state(top("not yet"), 10, &failed, 5000), State::Failed);
        assert_eq!(entry_state(top("checked"), 10, &failed, 5000), State::Synced);
        let stopped = params(State::Paused, None).with_round(Some(covers.clone()));
        assert_eq!(entry_state(top("not yet"), 10, &stopped, 5000), State::Paused);
        // after a completed sync, a later unfinished round only adds what it did
        let later = params(State::Syncing, Some(500)).with_round(Some(covers));
        assert_eq!(entry_state(top("not yet"), 400, &later, 5000), State::Synced);
        assert_eq!(entry_state(top("not yet"), 600, &later, 5000), State::Syncing);
        assert_eq!(entry_state(top("checked"), 600, &later, 5000), State::Synced);

        // folders: green only where the round is done
        let root = temp_dir("round");
        fs::create_dir_all(root.join("done/deep")).unwrap();
        fs::create_dir_all(root.join("waiting/deep")).unwrap();
        fs::write(root.join("done/deep/a.txt"), b"x").unwrap();
        fs::write(root.join("waiting/deep/a.txt"), b"x").unwrap();
        fs::write(root.join("top.txt"), b"x").unwrap();
        let t = now();
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("done"), cover(Some(t + 5), &[]));
        let p = params(State::Syncing, None).with_round(Some(covers));
        let scan = scan_tree(&root, &p, t);
        assert_eq!(scan[&root.join("done")], State::Synced);
        assert_eq!(scan[&root.join("done/deep")], State::Synced);
        assert_eq!(scan[&root.join("waiting")], State::Syncing);
        assert_eq!(scan[&root.join("waiting/deep")], State::Syncing);
        assert_eq!(scan[&root], State::Syncing);
        assert_eq!(path_state(&root, &root.join("done/deep/a.txt"), &p, t), Some(State::Synced));
        assert_eq!(path_state(&root, &root.join("top.txt"), &p, t), Some(State::Syncing));
        assert_eq!(path_state(&root, &root.join("waiting"), &p, t), Some(State::Syncing));
        let roots = vec![Root { path: root.clone(), params: p.clone() }];
        assert_eq!(query(&roots, None, &root.join("done/deep/a.txt"), t), Answer::State(State::Synced));
        assert_eq!(query(&roots, None, &root.join("waiting/deep/a.txt"), t), Answer::State(State::Syncing));
        // the same tree once the round is complete
        let p = params(State::Synced, Some(t + 5));
        let scan = scan_tree(&root, &p, t);
        assert!(scan.values().all(|&s| s == State::Synced));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn counting_what_is_not_synced() {
        let root = temp_dir("count");
        fs::create_dir_all(root.join("a/deep")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("node_modules/x")).unwrap();
        fs::write(root.join("a/deep/1.txt"), b"x").unwrap();
        fs::write(root.join("a/2.txt"), b"x").unwrap();
        fs::write(root.join("a/skip.part"), b"x").unwrap();
        fs::write(root.join("node_modules/x/3.js"), b"x").unwrap();
        fs::write(root.join("top.txt"), b"x").unwrap();
        let t = now();
        let skip = |name: &OsStr| name == "node_modules";
        assert_eq!(count_unsynced(&root, &params(State::Synced, Some(t + 10)), t, &skip), 0);
        // 1.txt, 2.txt, top.txt and the empty folder
        assert_eq!(count_unsynced(&root, &params(State::Synced, Some(t - 10)), t, &skip), 4);
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("a"), cover(Some(t + 10), &[]));
        let p = params(State::Syncing, None).with_round(Some(covers));
        assert_eq!(count_unsynced(&root, &p, t, &skip), 2, "top.txt and the empty folder");
        fs::remove_dir_all(&root).unwrap();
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
        fs::write(state.join("pairs/work/round-progress"), "U 1700000100 - Photos\n").unwrap();
        fs::create_dir_all(state.join("pairs/broken")).unwrap();
        fs::write(state.join("pairs/broken/root"), "relative/path\n").unwrap();
        fs::write(state.join("pairs/broken/status"), "synced\n").unwrap();

        let roots = read_roots(&state);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].path, PathBuf::from("/data/one"));
        assert_eq!(roots[0].params, params(State::Syncing, None));
        assert_eq!(roots[1].path, PathBuf::from("/data/two"));
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("Photos"), cover(Some(1_700_000_100), &[]));
        assert_eq!(roots[1].params, params(State::Failed, Some(1_700_000_000)).with_round(Some(covers)));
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
