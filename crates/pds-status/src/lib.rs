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
//! * `held-paths`    only while files wait for the person's decision: what is
//!   here and no longer on Drive, and neither removed nor uploaded until the
//!   person says which (one relative path a line)
//!
//! The first pair lives directly in the state directory (this is also the
//! layout of the original Python script); further pairs live in
//! `pairs/<id>/` below it.
//!
//! A file is judged by its own timestamps. A folder shows the worst state of
//! everything inside it (failed > syncing > synced). While syncing is
//! stopped, what is waiting to be uploaded shows `paused` instead of `syncing`.
//! What waits for the person's decision shows `paused` as well: nothing
//! happens to it until then.
//!
//! The synced folder itself shows one state for the folder as a whole
//! ([`whole_state`]). The same rule gives the tray icon, the window's status
//! line and the folder's entry in the file manager's Places their state, so
//! they all say the same.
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
    /// What waits for the person's decision (`held-paths`), relative to the
    /// synced folder: each path with everything below it.
    pub held: Vec<PathBuf>,
}

/// What an unfinished sync round has already brought in line with Drive for
/// one item, keyed by its path relative to the synced folder (a top-level
/// item is just its name; [`ROOT_KEY`] is the synced folder itself), in unix
/// seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cover {
    /// Checked or uploaded: everything at or below it changed at or before
    /// this is on Drive.
    pub before: Option<i64>,
    /// Downloads of it: files below it written within one of these came from Drive.
    pub windows: Vec<(i64, i64)>,
    /// A folder compared with Drive file by file: it is on Drive, and so are
    /// the files directly in it changed at or before this (not its subfolders,
    /// which have their own), except those marked `differs`.
    pub files_before: Option<i64>,
    /// A file the comparison found missing on Drive or different.
    pub differs: bool,
}

/// Key of the synced folder itself in the round's progress.
pub const ROOT_KEY: &str = ".";

impl Cover {
    /// Whether everything at or below this item changed at `changed` is on Drive.
    pub fn covers(&self, changed: i64) -> bool {
        self.before.is_some_and(|b| changed <= b) || self.windows.iter().any(|&(from, to)| from <= changed && changed <= to)
    }
}

/// Whether the round's progress says the item at `rel` (relative to the
/// synced folder), changed at `changed`, is on Drive.
fn round_covers(round: &BTreeMap<OsString, Cover>, rel: &Path, is_dir: bool, changed: i64) -> bool {
    let get = |path: &Path| round.get(path.as_os_str());
    // checked, uploaded or downloaded as part of a folder it is in (or itself)
    if rel.ancestors().filter(|a| !a.as_os_str().is_empty()).any(|a| get(a).is_some_and(|c| c.covers(changed))) {
        return true;
    }
    // compared with Drive file by file
    let checked = |dir: &Path| {
        let key = if dir.as_os_str().is_empty() { Path::new(ROOT_KEY) } else { dir };
        get(key).and_then(|c| c.files_before).is_some_and(|b| changed <= b)
    };
    if is_dir {
        checked(rel)
    } else {
        !get(rel).is_some_and(|c| c.differs) && rel.parent().is_some_and(checked)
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

/// The `round-progress` file: one line per fact about a relative path,
/// `U <seconds> - <path>` (checked or uploaded up to then, everything below),
/// `D <from> <to> <path>` (downloaded then), `F <seconds> - <folder>` (its own
/// files compared with Drive up to then) or `X - - <file>` (differs from
/// Drive); paths with `\` and newlines escaped.
pub fn format_round(covers: &BTreeMap<OsString, Cover>) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, cover) in covers {
        let name = escape_name(name.as_bytes());
        let mut line = |head: String| {
            out.extend_from_slice(head.as_bytes());
            out.extend_from_slice(&name);
            out.push(b'\n');
        };
        if let Some(before) = cover.before {
            line(format!("U {before} - "));
        }
        if let Some(before) = cover.files_before {
            line(format!("F {before} - "));
        }
        if cover.differs {
            line("X - - ".to_string());
        }
        for (from, to) in &cover.windows {
            line(format!("D {from} {to} "));
        }
    }
    out
}

/// The `held-paths` file: one relative path a line, with `\` and newlines
/// escaped.
pub fn format_held<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(&escape_name(path.as_os_str().as_bytes()));
        out.push(b'\n');
    }
    out
}

/// Reads what [`format_held`] wrote. Only paths that lead to something inside
/// the synced folder are taken.
pub fn parse_held(text: &[u8]) -> Vec<PathBuf> {
    text.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| PathBuf::from(OsString::from(OsStr::from_bytes(&unescape_name(line)))))
        .filter(|path| path.components().all(|part| matches!(part, std::path::Component::Normal(_))))
        .collect()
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
            (b"F", Some(before), _) => {
                let cover = covers.entry(name).or_default();
                cover.files_before = cover.files_before.max(Some(before));
            }
            (b"X", _, _) => covers.entry(name).or_default().differs = true,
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
            held: Vec::new(),
        }
    }

    pub fn with_round(mut self, round: Option<BTreeMap<OsString, Cover>>) -> Params {
        self.round = round;
        self
    }

    pub fn with_held(mut self, held: Vec<PathBuf>) -> Params {
        self.held = held;
        self
    }

    /// Whether the item at `rel` (relative to the synced folder) waits for
    /// the person's decision: itself, or as part of a folder that does.
    pub fn holds(&self, rel: &Path) -> bool {
        self.held.iter().any(|held| rel.starts_with(held))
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

/// What the runs say about a synced folder (or about all of them together).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunFacts {
    /// The person has paused syncing.
    pub paused: bool,
    /// A sync is running now.
    pub running: bool,
    /// What the `status` file says; `None` when no sync ever ran.
    pub status: Option<State>,
    /// The last run was asked to stop before it finished (not a failure).
    pub stopped: bool,
}

/// What a look at the files in a synced folder says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Content {
    /// A sync has completed, the last one went well, and nothing here waits
    /// to be sent or for the person's decision.
    pub synced: bool,
    /// Like `synced`, except that files wait for the person's decision.
    pub only_held: bool,
}

/// What the runs alone say, before the files are looked at.
pub fn run_shown(run: &RunFacts) -> State {
    if run.paused {
        State::Paused
    } else if run.running {
        State::Syncing
    } else {
        match run.status {
            // resumed; the run has not reached this folder yet
            Some(State::Paused) => State::Syncing,
            Some(State::Failed) => State::Failed,
            // left as syncing by a run that ended early: stopped on request, or killed
            Some(State::Syncing) if run.stopped => State::Syncing,
            Some(State::Syncing) => State::Failed,
            Some(State::Synced) => State::Synced,
            // waiting for the first sync
            None => State::Syncing,
        }
    }
}

/// The one state a synced folder shows as a whole: on the tray icon, in the
/// window, on the folder's entry in Places and on the folder itself.
/// `content`: `None` while the files have not been looked at yet.
///
/// The green check means "every file here is on Drive", also while a run
/// only asks Drive what is new there; the syncing mark means something here
/// or there is still on its way.
pub fn whole_state(run: &RunFacts, content: Option<&Content>) -> State {
    let shown = run_shown(run);
    let Some(content) = content else { return shown };
    match shown {
        State::Paused => State::Paused,
        _ if content.synced => State::Synced,
        // everything is synced, but files wait for the person's decision: nothing happens until then
        State::Synced if content.only_held => State::Paused,
        // the last run went well, but changes wait for the next one
        State::Synced => State::Syncing,
        other => other,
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
/// without knowing where in the synced folder it is.
pub fn item_state(changed: i64, p: &Params, now: i64) -> State {
    entry_state(None, false, changed, p, now)
}

/// State of the file or folder (`is_dir`) at `rel`, relative to the synced
/// folder (`None` for the synced folder itself), from the time it last
/// changed (`max(mtime, ctime)`).
pub fn entry_state(rel: Option<&Path>, is_dir: bool, changed: i64, p: &Params, now: i64) -> State {
    // not on Drive, and not going there until the person says so
    if rel.is_some_and(|rel| p.holds(rel)) {
        return State::Paused;
    }
    let covered = || match (&p.round, rel) {
        (Some(round), Some(rel)) => round_covers(round, rel, is_dir, changed),
        _ => false,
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

/// `rel`: `path` relative to the synced folder (`None` for the synced folder).
/// `waiting` is set when something at or below `path` is not on Drive yet
/// and is not held for the person's decision.
fn scan_dir(
    path: &Path,
    rel: Option<&Path>,
    own: &fs::Metadata,
    p: &Params,
    now: i64,
    out: &mut HashMap<PathBuf, State>,
    waiting: &mut bool,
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
            let child_rel = match rel {
                Some(rel) => rel.join(&name),
                None => PathBuf::from(&name),
            };
            let state = if file_type.is_dir() {
                scan_dir(&child, Some(&child_rel), &md, p, now, out, waiting)
            } else if file_type.is_file() {
                let state = entry_state(Some(&child_rel), false, changed_time(&md), p, now);
                *waiting |= state != State::Synced && !p.holds(&child_rel);
                state
            } else {
                continue; // symlinks and special files are not synced
            };
            worst = worst.max(state);
        }
    }
    // The folder's own date matters when it is empty (a new empty folder still
    // has to be uploaded) and during the first sync (entries still arriving).
    // The synced folder's own date says nothing: its state is the run's.
    if (empty || p.synced_until.is_none()) && (rel.is_some() || p.round.is_none()) {
        let state = entry_state(rel, true, changed_time(own), p, now);
        *waiting |= state != State::Synced && !rel.is_some_and(|rel| p.holds(rel));
        worst = worst.max(state);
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
    let mut waiting = false;
    let worst = scan_dir(root, None, &md, p, now, &mut out, &mut waiting);
    // The synced folder itself shows the folder as a whole, by the rule the
    // tray icon and the Places entry follow. All that is known here is the
    // state files: a run counts as going on while `status` says so.
    let run = RunFacts { paused: p.paused, running: p.syncing, status: Some(p.run_state()), stopped: true };
    let complete = p.synced_until.is_some() && !p.failed && !waiting;
    let content = Content { synced: complete && worst == State::Synced, only_held: complete && worst != State::Synced };
    out.insert(root.to_path_buf(), whole_state(&run, Some(&content)));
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
    let rel = path.strip_prefix(root).ok().filter(|r| !r.as_os_str().is_empty());
    if md.file_type().is_dir() {
        let mut below = HashMap::new();
        Some(scan_dir(path, rel, &md, p, now, &mut below, &mut false))
    } else if md.file_type().is_file() {
        Some(entry_state(rel, false, changed_time(&md), p, now))
    } else {
        None
    }
}

/// How many files and empty folders below the synced folder `root` are not
/// green, leaving out the names `skip` says are never synced (they and
/// everything below them) and what waits for the person's decision (it is
/// not going to be sent).
pub fn count_unsynced(root: &Path, p: &Params, now: i64, skip: &dyn Fn(&OsStr) -> bool) -> usize {
    unsynced_by_top(root, p, now, skip).values().sum()
}

/// What [`count_unsynced`] counts, for each top-level item of the synced
/// folder `root` (a folder with everything below it, or a file). Every
/// top-level item that is synced has an entry, 0 when all of it is green.
pub fn unsynced_by_top(root: &Path, p: &Params, now: i64, skip: &dyn Fn(&OsStr) -> bool) -> BTreeMap<OsString, usize> {
    let mut counts: BTreeMap<OsString, usize> = BTreeMap::new();
    // (folder, its path relative to `root`, the top-level item it is in)
    let mut stack: Vec<(PathBuf, Option<PathBuf>, Option<OsString>)> = vec![(root.to_path_buf(), None, None)];
    while let Some((dir, rel, top)) = stack.pop() {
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
            let child_rel = match &rel {
                Some(rel) => rel.join(&name),
                None => PathBuf::from(&name),
            };
            let top = top.clone().unwrap_or_else(|| name.clone());
            if p.holds(&child_rel) {
                counts.entry(top).or_default();
                continue;
            }
            if md.file_type().is_dir() {
                counts.entry(top.clone()).or_default();
                stack.push((entry.path(), Some(child_rel), Some(top)));
            } else if md.file_type().is_file() {
                let waits = entry_state(Some(&child_rel), false, changed_time(&md), p, now) != State::Synced;
                *counts.entry(top).or_default() += usize::from(waits);
            }
        }
        if empty {
            if let (Some(rel), Some(top), Ok(md)) = (&rel, &top, fs::symlink_metadata(&dir)) {
                if entry_state(Some(rel), true, changed_time(&md), p, now) != State::Synced {
                    *counts.entry(top.clone()).or_default() += 1;
                }
            }
        }
    }
    counts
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

/// Name of the file listing what waits for the person's decision.
pub const HELD_PATHS: &str = "held-paths";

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
    let held = fs::read(dir.join(HELD_PATHS)).map(|text| parse_held(&text)).unwrap_or_default();
    Some(Root { path: clean(&path), params: Params::new(run, synced_until).with_round(round).with_held(held) })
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
        let rel = path.strip_prefix(&root.path).ok().filter(|r| !r.as_os_str().is_empty());
        Answer::State(entry_state(rel, false, changed_time(&md), &root.params, now))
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
        Cover { before, windows: windows.to_vec(), ..Default::default() }
    }

    fn checked(before: i64) -> Cover {
        Cover { files_before: Some(before), ..Default::default() }
    }

    fn differs() -> Cover {
        Cover { differs: true, ..Default::default() }
    }

    #[test]
    fn round_progress_file() {
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("Photos"), cover(Some(100), &[(10, 20), (30, 40)]));
        covers.insert(OsString::from("odd name\\with\nnewline and  spaces"), cover(None, &[(5, 6)]));
        covers.insert(OsString::from("only uploaded"), cover(Some(7), &[]));
        covers.insert(OsString::from("."), checked(70));
        covers.insert(OsString::from("Photos/2024"), Cover { files_before: Some(80), differs: true, ..cover(None, &[]) });
        covers.insert(OsString::from("Photos/2024/new.jpg"), differs());
        let text = format_round(&covers);
        assert_eq!(text.iter().filter(|&&b| b == b'\n').count(), 9);
        assert_eq!(parse_round(&text), covers);
        assert!(parse_round(b"F x - bad\nX - -\nF 5 -\n").is_empty());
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
        fn top(name: &str) -> Option<&Path> {
            Some(Path::new(name))
        }
        let file = |rel, changed, p| entry_state(top(rel), false, changed, p, 5000);
        assert_eq!(file("checked", 1000, &syncing), State::Synced);
        assert_eq!(file("checked", 1001, &syncing), State::Syncing, "changed after the check");
        assert_eq!(file("checked/deep/a.jpg", 1000, &syncing), State::Synced, "everything below a top-level folder");
        assert_eq!(file("downloaded", 920, &syncing), State::Synced);
        assert_eq!(file("downloaded", 800, &syncing), State::Syncing, "was here before, not checked yet");
        assert_eq!(file("not yet", 10, &syncing), State::Syncing, "settled long ago, but not checked");
        assert_eq!(entry_state(None, true, 10, &syncing, 5000), State::Syncing);
        let failed = params(State::Failed, None).with_round(Some(covers.clone()));
        assert_eq!(file("not yet", 10, &failed), State::Failed);
        assert_eq!(file("checked", 10, &failed), State::Synced);
        let stopped = params(State::Paused, None).with_round(Some(covers.clone()));
        assert_eq!(file("not yet", 10, &stopped), State::Paused);
        // after a completed sync, a later unfinished round only adds what it did
        let later = params(State::Syncing, Some(500)).with_round(Some(covers.clone()));
        assert_eq!(file("not yet", 400, &later), State::Synced);
        assert_eq!(file("not yet", 600, &later), State::Syncing);
        assert_eq!(file("checked", 600, &later), State::Synced);

        // folders compared with Drive one by one, before the downloads finish
        covers.insert(OsString::from("Photos/2024"), checked(1000));
        covers.insert(OsString::from("Photos/2024/new.jpg"), differs());
        covers.insert(OsString::from("."), checked(1000));
        let syncing = params(State::Syncing, None).with_round(Some(covers));
        assert_eq!(file("Photos/2024/a.jpg", 990, &syncing), State::Synced, "the same file is on Drive");
        assert_eq!(file("Photos/2024/a.jpg", 1001, &syncing), State::Syncing, "changed after the check");
        assert_eq!(file("Photos/2024/new.jpg", 990, &syncing), State::Syncing, "not on Drive yet");
        assert_eq!(file("Photos/2024/deep/a.jpg", 990, &syncing), State::Syncing, "only the folder's own files");
        assert_eq!(file("Photos/a.jpg", 990, &syncing), State::Syncing, "its parent is not checked");
        assert_eq!(entry_state(top("Photos/2024"), true, 990, &syncing, 5000), State::Synced, "an empty checked folder");
        assert_eq!(entry_state(top("Photos"), true, 990, &syncing, 5000), State::Syncing);
        assert_eq!(file("notes.txt", 990, &syncing), State::Synced, "a file at the top, checked with the synced folder");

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
        // folders compared with Drive turn green before their top-level folder is done
        let mut covers = p.round.clone().unwrap();
        covers.insert(OsString::from("waiting/deep"), checked(t + 5));
        let p = params(State::Syncing, None).with_round(Some(covers.clone()));
        let scan = scan_tree(&root, &p, t);
        assert_eq!(scan[&root.join("waiting/deep")], State::Synced);
        assert_eq!(scan[&root.join("waiting")], State::Syncing, "not compared itself yet");
        covers.insert(OsString::from("waiting"), checked(t + 5));
        covers.insert(OsString::from(ROOT_KEY), checked(t + 5));
        let p = params(State::Syncing, None).with_round(Some(covers));
        let scan = scan_tree(&root, &p, t);
        assert_eq!(scan[&root.join("waiting")], State::Synced);
        assert_eq!(path_state(&root, &root.join("top.txt"), &p, t), Some(State::Synced));
        assert_eq!(scan[&root], State::Syncing, "the synced folder shows the run");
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
        // the same, for each top-level item: what is skipped has no entry
        let by_top: Vec<(String, usize)> = unsynced_by_top(&root, &p, t, &skip).into_iter().map(|(name, n)| (name.to_string_lossy().into_owned(), n)).collect();
        assert_eq!(by_top, [("a".to_string(), 0), ("empty".to_string(), 1), ("top.txt".to_string(), 1)]);
        let before = params(State::Synced, Some(t - 10));
        let by_top = unsynced_by_top(&root, &before, t, &skip);
        assert_eq!(by_top.get(OsStr::new("a")), Some(&2), "1.txt deep inside and 2.txt");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn what_waits_for_a_decision_is_not_green_and_not_counted() {
        let root = temp_dir("held");
        fs::create_dir_all(root.join("a/deep")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("a/deep/gone.txt"), b"x").unwrap();
        fs::write(root.join("a/deep/there.txt"), b"x").unwrap();
        fs::write(root.join("b/file.txt"), b"x").unwrap();
        fs::write(root.join("top.txt"), b"x").unwrap();
        let t = now();
        let skip = |_: &OsStr| false;

        // everything is older than the last complete sync, and one file is no longer on Drive
        let p = params(State::Synced, Some(t + 10)).with_held(vec![PathBuf::from("a/deep/gone.txt")]);
        assert_eq!(path_state(&root, &root.join("a/deep/gone.txt"), &p, t), Some(State::Paused));
        assert_eq!(path_state(&root, &root.join("a/deep/there.txt"), &p, t), Some(State::Synced));
        let scan = scan_tree(&root, &p, t);
        // the folders it is in show it, the others do not
        for (dir, state) in [("", State::Paused), ("a", State::Paused), ("a/deep", State::Paused), ("b", State::Synced)] {
            assert_eq!(scan[&root.join(dir)], state, "{dir}");
        }
        let roots = vec![Root { path: root.clone(), params: p.clone() }];
        assert_eq!(query(&roots, None, &root.join("a/deep/gone.txt"), t), Answer::State(State::Paused));
        assert_eq!(query(&roots, None, &root.join("top.txt"), t), Answer::State(State::Synced));
        // it is not waiting to be sent: it does not count as such, changed or not
        assert_eq!(count_unsynced(&root, &p, t, &skip), 0);
        let changed = params(State::Synced, Some(t - 10)).with_held(vec![PathBuf::from("a/deep/gone.txt")]);
        assert_eq!(count_unsynced(&root, &changed, t, &skip), 3);
        assert_eq!(unsynced_by_top(&root, &changed, t, &skip).get(OsStr::new("a")), Some(&1));

        // a folder that waits stands for everything in it
        let p = params(State::Synced, Some(t - 10)).with_held(vec![PathBuf::from("a")]);
        assert_eq!(path_state(&root, &root.join("a/deep/there.txt"), &p, t), Some(State::Paused));
        assert!(!p.holds(Path::new("ab")) && p.holds(Path::new("a")) && p.holds(Path::new("a/deep")));
        let by_top = unsynced_by_top(&root, &p, t, &skip);
        assert_eq!((by_top.get(OsStr::new("a")), by_top.get(OsStr::new("b"))), (Some(&0), Some(&1)));

        // the file the engine writes
        let state = temp_dir("held-state");
        fs::write(state.join("root"), format!("{}\n", root.display())).unwrap();
        fs::write(state.join("status"), "synced\n").unwrap();
        let odd = Path::new("a/new\nline \\ name.txt");
        fs::write(state.join(HELD_PATHS), format_held([Path::new("a/deep/gone.txt"), odd])).unwrap();
        assert_eq!(read_root(&state).unwrap().params.held, [PathBuf::from("a/deep/gone.txt"), odd.to_path_buf()]);
        // (nothing that leads out of the synced folder, or to all of it)
        assert_eq!(parse_held(b"../x\n/abs\n\n./y\nok/fine\n"), [PathBuf::from("ok/fine")]);
        fs::remove_file(state.join(HELD_PATHS)).unwrap();
        assert!(read_root(&state).unwrap().params.held.is_empty());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&state).unwrap();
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
    fn the_whole_folder_rule() {
        let facts = |paused, running, status, stopped| RunFacts { paused, running, status, stopped };
        let synced = Content { synced: true, only_held: false };
        let held = Content { synced: false, only_held: true };
        let waiting = Content::default();
        let idle = |status| facts(false, false, Some(status), false);

        // paused wins over everything, also while the run is still stopping
        for running in [false, true] {
            for content in [None, Some(&synced), Some(&held), Some(&waiting)] {
                assert_eq!(whole_state(&facts(true, running, Some(State::Syncing), false), content), State::Paused);
            }
        }
        // a run that only asks Drive what is new leaves the green check
        let running = facts(false, true, Some(State::Syncing), false);
        assert_eq!(whole_state(&running, Some(&synced)), State::Synced);
        assert_eq!(whole_state(&running, Some(&waiting)), State::Syncing);
        assert_eq!(whole_state(&running, Some(&held)), State::Syncing);
        assert_eq!(whole_state(&running, None), State::Syncing, "not looked at yet");
        // after a good run
        assert_eq!(whole_state(&idle(State::Synced), Some(&synced)), State::Synced);
        assert_eq!(whole_state(&idle(State::Synced), Some(&waiting)), State::Syncing, "a change waits for the next run");
        assert_eq!(whole_state(&idle(State::Synced), Some(&held)), State::Paused, "the person's decision is needed");
        assert_eq!(whole_state(&idle(State::Synced), None), State::Synced);
        // after a failed one (the files then never count as synced)
        assert_eq!(whole_state(&idle(State::Failed), Some(&waiting)), State::Failed);
        assert_eq!(whole_state(&idle(State::Failed), Some(&held)), State::Failed);
        // a run that ended early: stopped on request, or killed
        assert_eq!(whole_state(&facts(false, false, Some(State::Syncing), true), Some(&waiting)), State::Syncing);
        assert_eq!(whole_state(&facts(false, false, Some(State::Syncing), false), Some(&waiting)), State::Failed);
        assert_eq!(whole_state(&facts(false, false, Some(State::Syncing), false), Some(&synced)), State::Synced);
        // resumed, and before the first sync
        assert_eq!(whole_state(&idle(State::Paused), Some(&waiting)), State::Syncing);
        assert_eq!(whole_state(&facts(false, false, None, false), Some(&waiting)), State::Syncing);
    }

    #[test]
    fn the_synced_folder_shows_the_folder_as_a_whole() {
        let root = temp_dir("root");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/file.txt"), b"x").unwrap();
        fs::write(root.join("top.txt"), b"x").unwrap();
        let t = now();
        let whole = |p: &Params| scan_tree(&root, p, t)[&root];

        // everything here is on Drive: green, also while a run asks Drive what is new
        assert_eq!(whole(&params(State::Synced, Some(t + 10))), State::Synced);
        let scan = scan_tree(&root, &params(State::Syncing, Some(t + 10)), t);
        assert_eq!((scan[&root.join("a")], scan[&root]), (State::Synced, State::Synced));
        // ... but not after a failed run, and not while syncing is paused
        let scan = scan_tree(&root, &params(State::Failed, Some(t + 10)), t);
        assert_eq!((scan[&root.join("a")], scan[&root]), (State::Synced, State::Failed));
        assert_eq!(whole(&params(State::Paused, Some(t + 10))), State::Paused);
        // ... and not before the first sync has finished, whatever is done already
        let mut covers = BTreeMap::new();
        covers.insert(OsString::from("a"), checked(t + 10));
        covers.insert(OsString::from("top.txt"), checked(t + 10));
        let first = params(State::Syncing, None).with_round(Some(covers));
        let scan = scan_tree(&root, &first, t);
        assert_eq!((scan[&root.join("a")], scan[&root]), (State::Synced, State::Syncing));

        // something changed since the last sync
        assert_eq!(whole(&params(State::Synced, Some(t - 10))), State::Syncing);
        assert_eq!(whole(&params(State::Syncing, Some(t - 10))), State::Syncing);
        assert_eq!(whole(&params(State::Failed, Some(t - 10))), State::Failed);

        // a file waits for the person's decision and everything else is on Drive
        let held = vec![PathBuf::from("a/file.txt")];
        assert_eq!(whole(&params(State::Synced, Some(t + 10)).with_held(held.clone())), State::Paused);
        assert_eq!(whole(&params(State::Syncing, Some(t + 10)).with_held(held.clone())), State::Syncing, "a run is going on");
        // ... and something else waits to be sent: that is what the folder shows
        let scan = scan_tree(&root, &params(State::Synced, Some(t - 10)).with_held(held), t);
        assert_eq!((scan[&root.join("a")], scan[&root]), (State::Paused, State::Syncing));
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
