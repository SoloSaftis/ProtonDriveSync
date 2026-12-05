//! The sync engine: a Rust port of the original `proton-drive-sync` Python
//! script, extended with several folder pairs, a direction per pair, exclude
//! patterns and pause (ideas from VoxHash's proton-drive-desktop).
//!
//! Each run, per synced folder:
//!
//! 1. Download: fetch everything in the Drive folder that does not exist
//!    locally. Existing local files are never overwritten.
//! 2. Upload: send local files created or changed since the last good run.
//!    Changed files become a new revision on Drive; identical ones are skipped.
//!    Before the first good run, every local file counts as changed: they are
//!    first compared with Drive (name, size and SHA-1) and only what is
//!    missing or different is sent, because Drive does not know the SHA-1 of
//!    files uploaded long ago and the CLI would send all of those again.
//!
//! Not handled (the official CLI cannot do it): deletions and renames are not
//! propagated, and a file edited only on Drive is not pulled over an existing
//! local copy.
//!
//! Safety: an interrupted download leaves truncated files under their final
//! names. Uploading those would overwrite good remote copies. So a marker file
//! exists while downloading; after an unclean download the files that may be
//! incomplete are compared with Drive (size and SHA-1), mismatches are moved
//! to a quarantine folder in the state directory (kept 14 days), and nothing
//! is uploaded until a download pass has finished cleanly.
//!
//! Resuming: a sync round can take hours the first time (hundreds of GB), and
//! a pause, a logout or an update must not throw that work away. `round.json`
//! remembers, until a run finishes cleanly, which top-level Drive items were
//! fully downloaded (skipped by the next runs for up to 12 hours) and which
//! top-level local items were uploaded and up to when (their files changed
//! before that are not sent again). `round-progress` says the same for the
//! file manager's emblems (`pds_status::Cover`), so a folder turns green as
//! soon as its part of the round is done, and not before.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{self, Cancel, Cli, CliError, CliResult, TransferProgress};
use crate::config::{Config, Pair};
use crate::status::{format_round, skipped_name, Cover, State, ROOT_KEY, ROUND_PROGRESS};
use crate::util::{self, now_secs};
use crate::{desktop, history, notify, paths, recent};

/// Seconds between marker touches while downloading.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// After a killed run, files written this close to the last heartbeat get verified.
const SUSPECT_WINDOW: i64 = 180;
const QUARANTINE_DAYS: i64 = 14;
const RETRY_BACKOFF: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// What the engine is doing right now (`progress.json`), for the GUI.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub pair: String,
    /// `verify` | `download` | `upload`
    pub phase: String,
    /// The top-level item being transferred.
    pub item: String,
    /// The CLI's latest progress line, tidied up.
    pub detail: String,
    pub percent: Option<f64>,
    pub updated: i64,
}

impl Progress {
    pub fn load(state_dir: &Path) -> Option<Progress> {
        serde_json::from_str(&fs::read_to_string(state_dir.join("progress.json")).ok()?).ok()
    }
}

/// How one synced folder fared in a run.
#[derive(Debug, Clone, Default)]
pub struct PairOutcome {
    pub id: String,
    pub ok: bool,
    /// Top-level Drive items fetched.
    pub downloaded: u32,
    /// Local files sent.
    pub uploaded: u32,
    pub errors: Vec<String>,
    pub auth_expired: bool,
    /// Asked to stop before it finished (not an error).
    pub stopped: bool,
}

/// Exit status of `proton-drive-sync sync` when it was asked to stop before
/// it finished: not a failure, so the service's clean-up leaves the status.
pub const STOPPED_EXIT: u8 = 3;

#[derive(Debug)]
pub enum RunResult {
    /// Another run holds the lock.
    Busy,
    /// Paused in the settings (and the run was not forced).
    Paused,
    Done(Vec<PairOutcome>),
}

impl RunResult {
    /// False if any synced folder failed.
    pub fn success(&self) -> bool {
        match self {
            RunResult::Done(outcomes) => outcomes.iter().all(|o| o.ok),
            _ => true,
        }
    }

    /// True if the run was asked to stop before it finished.
    pub fn stopped(&self) -> bool {
        matches!(self, RunResult::Done(outcomes) if outcomes.iter().any(|o| o.stopped))
    }
}

/// A run that failed mid-download leaves this in the marker file: the items
/// whose files still have to be compared with Drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    /// Top-level name in the synced folder.
    name: String,
    /// Files changed at or after this time are suspect.
    since: i64,
}

pub struct Engine<'a> {
    pub cli: &'a Cli,
    pub cancel: &'a Cancel,
    /// Base state directory (see [`paths::state_dir`]).
    pub state_dir: PathBuf,
    /// Update the file manager's icons (off in tests).
    pub integrate: bool,
    pub log: &'a (dyn Fn(&str) + Sync),
}

/// An exclusive lock on the state directory; released when dropped.
pub struct RunLock {
    _file: File,
}

impl RunLock {
    fn try_acquire(state_dir: &Path) -> std::io::Result<Option<RunLock>> {
        use std::os::fd::AsRawFd;
        fs::create_dir_all(state_dir)?;
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(state_dir.join("lock"))?;
        // SAFETY: flock on a descriptor we own.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Ok(Some(RunLock { _file: file }))
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(err)
            }
        }
    }

    /// `None` if another run holds the lock. Tries for a second, in case
    /// something is only probing the lock.
    pub fn acquire(state_dir: &Path) -> std::io::Result<Option<RunLock>> {
        for _ in 0..5 {
            if let Some(lock) = RunLock::try_acquire(state_dir)? {
                return Ok(Some(lock));
            }
            thread::sleep(Duration::from_millis(200));
        }
        RunLock::try_acquire(state_dir)
    }
}

/// The processes `/proc/locks` lists as holding a `flock` lock on the inode.
fn flock_holders(locks: &str, inode: u64) -> Vec<i32> {
    let suffix = format!(":{inode}");
    locks
        .lines()
        .filter_map(|line| {
            // e.g. `12: FLOCK  ADVISORY  WRITE 6311 00:1f:4242 0 EOF`; waiters have `->` here
            let fields: Vec<&str> = line.split_whitespace().skip(1).take(5).collect();
            match fields[..] {
                ["FLOCK", _, _, pid, id] if id.ends_with(&suffix) => pid.parse().ok(),
                _ => None,
            }
        })
        .collect()
}

/// The processes holding the run lock.
fn run_lock_holders(state_dir: &Path) -> Vec<i32> {
    let Ok(md) = fs::metadata(state_dir.join("lock")) else { return Vec::new() };
    fs::read_to_string("/proc/locks").map(|locks| flock_holders(&locks, md.ino())).unwrap_or_default()
}

/// The program a process runs, by its first argument (`proton-drive-sync`
/// for a run, never the window `proton-drive-sync-gui`).
fn program_name(pid: i32) -> Option<String> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = cmdline.split(|&b| b == 0).next()?;
    let name = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(first)).file_name()?;
    Some(name.to_string_lossy().into_owned())
}

/// Direct children of a process.
fn children_of(pid: i32) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|child| {
            fs::read_to_string(format!("/proc/{child}/stat")).ok().is_some_and(|stat| {
                // `pid (name) state ppid ...`; the name may contain spaces and brackets
                stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<i32>().ok()) == Some(pid)
            })
        })
        .collect()
}

/// The runs in progress, other than this process.
fn sync_runs(state_dir: &Path) -> Vec<i32> {
    let me = std::process::id() as i32;
    run_lock_holders(state_dir)
        .into_iter()
        .filter(|&pid| pid != me && program_name(pid).as_deref() == Some("proton-drive-sync"))
        .collect()
}

fn wait_until_stopped(state_dir: &Path, patience: Duration) -> bool {
    let deadline = Instant::now() + patience;
    while is_running(state_dir) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
    true
}

/// Stops syncing, as Quit and Stop in the window do: every run in progress is
/// asked to stop (however it was started), one that has not stopped after
/// `patience` is killed with the Proton CLI it started, and every enabled
/// folder is marked `paused`, which the file manager shows. The caller saves
/// `paused = true` first, so the timer starts nothing new. An interrupted
/// download is checked at the start of the next run, as after a crash.
/// With `systemd`, a run the timer started is also stopped through systemd
/// (off in tests, which must never touch the real service).
/// Returns false if the folders could not be marked (a run would not stop).
pub fn stop_runs(config: &Config, state_dir: &Path, integrate: bool, patience: Duration, systemd: bool) -> bool {
    if systemd && crate::systemd::service_running() {
        let _ = crate::systemd::stop_service();
    }
    stop_pids(state_dir, &sync_runs(state_dir), patience);
    mark_paused(config, state_dir, integrate)
}

/// Whether process `pid` runs exactly the program file `program`. Its own
/// program stays readable through `/proc` even after an update replaced the
/// file. `None` if either cannot be read.
fn same_program(pid: i32, program: &Path) -> Option<bool> {
    let running = fs::read(format!("/proc/{pid}/exe")).ok()?;
    let installed = fs::read(program).ok()?;
    Some(running == installed)
}

/// After an update: stops the runs that still use another build of this
/// program (the one the update replaced), so the new version takes over at
/// once instead of the old one going on for hours with its older rules. A
/// run of this same build is left alone. Each run is asked to stop, as Stop
/// in the window does (an interrupted transfer is picked up by the next
/// run); one still going after `patience` is killed with the Proton CLI it
/// started. Returns how many runs were stopped; the caller starts the new one.
pub fn stop_outdated_runs(state_dir: &Path, program: &Path, patience: Duration) -> usize {
    let outdated: Vec<i32> = sync_runs(state_dir).into_iter().filter(|&pid| same_program(pid, program) == Some(false)).collect();
    stop_pids(state_dir, &outdated, patience);
    outdated.len()
}

fn stop_pids(state_dir: &Path, pids: &[i32], patience: Duration) {
    if pids.is_empty() {
        return;
    }
    for &pid in pids {
        // SAFETY: signalling a process; a stale pid at worst yields ESRCH.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    if !wait_until_stopped(state_dir, patience) {
        for pid in sync_runs(state_dir).into_iter().filter(|pid| pids.contains(pid)) {
            for child in children_of(pid) {
                // the Proton CLI runs in its own session: stop its whole group
                // SAFETY: as above.
                unsafe {
                    if libc::killpg(child, libc::SIGKILL) != 0 {
                        libc::kill(child, libc::SIGKILL);
                    }
                }
            }
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        wait_until_stopped(state_dir, Duration::from_secs(5));
    }
}

/// Marks every enabled folder `paused` (syncing is stopped). Needs the run
/// lock, so it never changes the status under a running sync.
pub fn mark_paused(config: &Config, state_dir: &Path, integrate: bool) -> bool {
    let Ok(Some(_lock)) = RunLock::acquire(state_dir) else { return false };
    for pair in config.enabled_pairs() {
        let state = pair_state_dir(state_dir, &pair.id);
        if util::read_trimmed(&state.join("status")).as_deref() != Some(State::Paused.as_str()) {
            desktop::set_status(&state, &pair.local_path(), State::Paused, integrate);
        }
    }
    let _ = fs::remove_file(state_dir.join("progress.json"));
    true
}

/// Whether `/proc/locks` lists a `flock` lock on the inode. `None` if the
/// file cannot be read.
fn flock_held(inode: u64) -> Option<bool> {
    let locks = fs::read_to_string("/proc/locks").ok()?;
    let suffix = format!(":{inode}");
    Some(locks.lines().any(|line| {
        // e.g. `12: FLOCK  ADVISORY  WRITE 6311 00:1f:4242 0 EOF`
        let mut fields = line.split_whitespace().skip(1);
        fields.next() == Some("FLOCK") && fields.nth(3).is_some_and(|id| id.ends_with(&suffix))
    }))
}

/// True while a run is in progress. Looks the lock up in `/proc/locks`
/// rather than trying to take it, so that a run starting at that very moment
/// never finds the lock taken by an onlooker.
pub fn is_running(state_dir: &Path) -> bool {
    let Ok(md) = fs::metadata(state_dir.join("lock")) else { return false };
    match flock_held(md.ino()) {
        Some(held) => held,
        None => matches!(RunLock::try_acquire(state_dir), Ok(None)),
    }
}

/// The state directory of the pair `pair_id` below the base state directory.
pub fn pair_state_dir(base: &Path, pair_id: &str) -> PathBuf {
    if pair_id == "default" {
        base.to_path_buf()
    } else {
        base.join("pairs").join(pair_id)
    }
}

/// How long a download finished in an unfinished round is trusted.
pub const ROUND_MAX_SECS: i64 = 12 * 3600;

/// What an unfinished sync round has already done (`round.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Round {
    /// Unix time the round's first run started.
    pub started: i64,
    /// Top-level Drive items fully downloaded in this round: name → when its
    /// download began and ended (nanoseconds). Files below it written in that
    /// window came from Drive and are not uploaded back.
    pub downloaded: BTreeMap<String, (i64, i64)>,
    /// The round began as a first run (an empty local folder, never synced):
    /// everything local came from Drive.
    pub first_run: bool,
    /// Top-level local items uploaded or found to be on Drive already
    /// (name → nanoseconds): everything below it that changed before that
    /// time is on Drive.
    pub uploaded: BTreeMap<String, i64>,
    /// Downloads in this round's runs from before `ROUND_MAX_SECS` (fetched
    /// again since): what they wrote still came from Drive.
    pub earlier: BTreeMap<String, Vec<(i64, i64)>>,
    /// Local folders compared with Drive file by file before the downloads
    /// (path relative to the local folder, [`ROOT_KEY`] for the folder itself
    /// → nanoseconds when): the folder is on Drive, and so are the files
    /// directly in it that changed before then, except those in `differs`.
    pub checked: BTreeMap<String, i64>,
    /// Files (relative paths) that comparison found missing on Drive or different.
    pub differs: BTreeSet<String>,
}

impl Round {
    pub fn load(pair_state: &Path) -> Option<Round> {
        fs::read_to_string(pair_state.join(ROUND_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok())
    }

    /// The round to go on with at `now`: downloads of a round older than
    /// `ROUND_MAX_SECS` are checked again (they skip what exists, so this is
    /// cheap on the CLI's side); uploads stay true.
    fn resume(previous: Option<Round>, now: i64) -> Round {
        match previous {
            Some(round) if round.started <= now && now - round.started <= ROUND_MAX_SECS => round,
            Some(round) => {
                let mut earlier = round.earlier;
                for (name, window) in round.downloaded {
                    earlier.entry(name).or_default().push(window);
                }
                Round {
                    started: now,
                    uploaded: round.uploaded,
                    first_run: round.first_run,
                    earlier,
                    checked: round.checked,
                    differs: round.differs,
                    ..Round::default()
                }
            }
            None => Round { started: now, ..Round::default() },
        }
    }

    /// True if a file below `top` written at `at` (nanoseconds) was written
    /// by one of this round's downloads of it.
    fn came_from_drive(&self, top: &str, at: i128) -> bool {
        let inside = |&(from, to): &(i64, i64)| (from as i128..=to as i128).contains(&at);
        self.downloaded.get(top).is_some_and(inside) || self.earlier.get(top).is_some_and(|w| w.iter().any(inside))
    }

    /// The round's progress as the file manager's emblems read it, in whole
    /// seconds and rounded so that nothing is shown as synced too early: a
    /// file changed in the same second as a check or the end of a download
    /// may have changed just after it.
    pub fn covers(&self) -> BTreeMap<std::ffi::OsString, Cover> {
        const NS: i64 = 1_000_000_000;
        let mut covers: BTreeMap<std::ffi::OsString, Cover> = BTreeMap::new();
        for (name, &at) in &self.uploaded {
            covers.entry(name.into()).or_default().before = Some(at.div_euclid(NS) - 1);
        }
        let windows = self.downloaded.iter().map(|(n, w)| (n, std::slice::from_ref(w))).chain(self.earlier.iter().map(|(n, w)| (n, w.as_slice())));
        for (name, list) in windows {
            for &(from, to) in list {
                let (from, to) = (from.div_euclid(NS) + 1, to.div_euclid(NS) - 1);
                if from <= to {
                    covers.entry(name.into()).or_default().windows.push((from, to));
                }
            }
        }
        for (dir, &at) in &self.checked {
            covers.entry(dir.into()).or_default().files_before = Some(at.div_euclid(NS) - 1);
        }
        for file in &self.differs {
            covers.entry(file.into()).or_default().differs = true;
        }
        covers
    }

    /// True if the file `rel` (relative to the local folder), changed at `at`
    /// (nanoseconds), was found on Drive by this round's comparison.
    fn known_on_drive(&self, rel: &Path, at: i128) -> bool {
        let Some(parent) = rel.parent().and_then(Path::to_str) else { return false };
        let parent = if parent.is_empty() { ROOT_KEY } else { parent };
        rel.to_str().is_some_and(|r| !self.differs.contains(r))
            && self.checked.get(parent).is_some_and(|&when| at <= when as i128)
    }

    /// True if the folder `rel` (relative to the local folder), changed at
    /// `at`, was found on Drive by this round's comparison.
    fn folder_on_drive(&self, rel: &Path, at: i128) -> bool {
        rel.to_str().and_then(|r| self.checked.get(r)).is_some_and(|&when| at <= when as i128)
    }
}

const ROUND_FILE: &str = "round.json";

/// What Drive holds in one folder, as far as the comparison found out.
enum Listing {
    /// Its entries by name.
    Found(HashMap<String, Vec<Value>>),
    /// Not on Drive: everything below it is new.
    Missing,
    /// Could not be listed: what is below it is sent (Drive skips what it can).
    Unknown,
}

fn has_folder(entries: &HashMap<String, Vec<Value>>, name: &str) -> bool {
    entries.get(name).is_some_and(|nodes| nodes.iter().any(|n| cli::node_type(n) == "folder"))
}

/// Everything about one synced folder during a run.
struct PairRun<'a> {
    engine: &'a Engine<'a>,
    id: String,
    local: PathBuf,
    remote: String,
    direction: crate::config::Direction,
    state: PathBuf,
    excludes: Vec<glob::Pattern>,
    scan_time: Option<std::time::SystemTime>,
    outcome: PairOutcome,
    last_progress: Option<Instant>,
    /// Files this run downloaded: the upload pass sees them as new too (Drive
    /// skips them as identical), but they are not uploads.
    fetched: std::collections::HashSet<PathBuf>,
    /// What this unfinished round has done so far.
    round: Round,
    /// When `round` was last written.
    round_saved: Option<Instant>,
}

impl PairRun<'_> {
    fn log(&self, msg: &str) {
        (self.engine.log)(msg);
    }

    fn error(&mut self, msg: String) {
        self.log(&format!("  {msg}"));
        self.outcome.errors.push(msg);
    }

    fn stamp(&self) -> PathBuf {
        self.state.join("last-success")
    }

    fn marker(&self) -> PathBuf {
        self.state.join("download-in-progress")
    }

    fn save_round(&mut self) {
        self.round_saved = Some(Instant::now());
        if let Ok(text) = serde_json::to_string(&self.round) {
            let _ = util::write_atomic(&self.state.join(ROUND_FILE), text.as_bytes());
        }
        let _ = util::write_atomic(&self.state.join(ROUND_PROGRESS), &format_round(&self.round.covers()));
    }

    /// Writes `round` unless it was written less than a second ago.
    fn save_round_soon(&mut self) {
        if self.round_saved.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            self.save_round();
        }
    }

    /// When a file or folder last changed (`max(mtime, ctime)`), in nanoseconds.
    fn changed_at(md: &fs::Metadata) -> i128 {
        let nanos = |secs: i64, nsec: i64| secs as i128 * 1_000_000_000 + nsec as i128;
        nanos(md.mtime(), md.mtime_nsec()).max(nanos(md.ctime(), md.ctime_nsec()))
    }

    /// The top-level item a path below the local folder belongs to.
    fn top_of(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.local).ok()?;
        rel.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned())
    }

    fn quarantine(&self) -> PathBuf {
        self.state.join("quarantine")
    }

    fn set_status(&self, state: State) {
        desktop::set_status(&self.state, &self.local, state, self.engine.integrate);
    }

    fn excluded(&self, name: &str) -> bool {
        self.excludes.iter().any(|p| p.matches(name))
    }

    /// A file name that is uploaded.
    fn wanted(&self, name: &std::ffi::OsStr) -> bool {
        use std::os::unix::ffi::OsStrExt;
        !skipped_name(name.as_bytes()) && !self.excluded(&name.to_string_lossy())
    }

    fn remote_of(&self, local_path: &Path) -> String {
        cli::remote_path(&self.remote, local_path.strip_prefix(&self.local).unwrap_or(Path::new("")))
    }

    /// Adds the files a download of the top-level item `name` wrote to the
    /// recent files (with "skip existing", every file created since it began).
    fn remember_downloads(&mut self, name: &str, since: i128) {
        let wanted = |n: &std::ffi::OsStr| self.wanted(n);
        let found = recent::created_since(&self.local.join(name), since, &wanted, usize::MAX);
        self.fetched.extend(found.iter().map(|(path, _, _)| path.clone()));
        let items = found
            .into_iter()
            .take(recent::RECENT_MAX)
            .map(|(path, size, time)| recent::Item { remote: self.remote_of(&path), path, uploaded: false, size, time })
            .collect();
        recent::record(&self.engine.state_dir, items);
    }

    /// Adds the changed files below the top-level item `top` (just uploaded)
    /// to the recent files.
    fn remember_uploads(&self, top: &str, files: &[PathBuf]) {
        let now = now_secs();
        let items = files
            .iter()
            .filter(|file| !self.fetched.contains(*file))
            .filter(|file| {
                let first = file.strip_prefix(&self.local).ok().and_then(|rel| rel.components().next());
                first.is_some_and(|c| c.as_os_str().to_string_lossy() == top)
            })
            .filter_map(|path| {
                let md = fs::metadata(path).ok()?;
                Some(recent::Item { path: path.clone(), remote: self.remote_of(path), uploaded: true, size: md.len(), time: now })
            })
            .collect();
        recent::record(&self.engine.state_dir, items);
    }

    fn write_progress(&mut self, phase: &str, item: &str, event: Option<&TransferProgress>) {
        // spinner updates arrive many times a second; one write a second is plenty
        if event.is_some() && self.last_progress.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        let detail = event.map(TransferProgress::status_text).unwrap_or_default();
        self.publish_progress(phase, item, detail, event.and_then(|e| e.percent));
    }

    fn publish_progress(&mut self, phase: &str, item: &str, detail: String, percent: Option<f64>) {
        self.last_progress = Some(Instant::now());
        let progress = Progress {
            pair: self.id.clone(),
            phase: phase.to_string(),
            item: item.to_string(),
            detail,
            percent,
            updated: now_secs(),
        };
        if let Ok(text) = serde_json::to_string(&progress) {
            let _ = util::write_atomic(&self.engine.state_dir.join("progress.json"), text.as_bytes());
        }
    }

    /// Runs one upload or download, appending its output to `log_name`.
    fn transfer(&mut self, phase: &str, item: &str, args: &[OsString], log_name: &str) -> CliResult<()> {
        let mut log_file = fs::OpenOptions::new().create(true).append(true).open(self.state.join(log_name)).ok();
        let engine = self.engine;
        self.write_progress(phase, item, None);
        let report = {
            let log: Option<&mut dyn Write> = log_file.as_mut().map(|f| f as &mut dyn Write);
            let mut publish = |event: &TransferProgress| self.write_progress(phase, item, Some(event));
            engine.cli.transfer(args, engine.cancel, log, &mut publish)?
        };
        for line in report.tail.iter().filter(|l| cli::parse_transfer_line(l).is_some_and(|p| !p.summary.is_empty())) {
            self.log(&format!("  {line}"));
        }
        match report.error() {
            None => Ok(()),
            Some(err) => Err(err),
        }
    }

    /// The names in the Drive folder that should exist locally.
    fn list_remote_top(&mut self) -> CliResult<Vec<String>> {
        let nodes = retry(self.engine.cancel, || self.engine.cli.list(&self.remote))?;
        let mut names = Vec::new();
        for node in &nodes {
            match cli::node_name(node) {
                Some(name) if self.excluded(&name) => {}
                Some(name) => names.push(name),
                None => {
                    let uid = node.get("uid").and_then(Value::as_str).unwrap_or("?");
                    self.log(&format!("  skipping remote item with undecryptable name ({}…)", util::truncate(uid, 16)));
                }
            }
        }
        Ok(names)
    }

    /// Regular files below `scope` changed at or after `since`, by folder.
    fn suspects(&self, scope: &Path, since: i64) -> BTreeMap<PathBuf, Vec<PathBuf>> {
        let mut found: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        let mut stack = vec![scope.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            if md.is_dir() {
                if let Ok(entries) = fs::read_dir(&path) {
                    stack.extend(entries.flatten().map(|e| e.path()));
                }
            } else if md.is_file() && md.mtime() >= since && path.file_name().is_some_and(|n| self.wanted(n)) {
                if let Some(parent) = path.parent() {
                    found.entry(parent.to_path_buf()).or_default().push(path);
                }
            }
        }
        found
    }

    /// After an unclean download: sets aside local files below `scope`, written
    /// at or after `since`, that do not match their copy on Drive. Returns
    /// false if a check could not be completed (then nothing may be uploaded).
    fn verify_suspects(&mut self, scope: &Path, since: i64) -> CliResult<bool> {
        let suspects = self.suspects(scope, since);
        let count: usize = suspects.values().map(Vec::len).sum();
        self.log(&format!("verifying {count} recently written file(s) after an interrupted download"));
        let mut complete = true;
        for (dir, files) in suspects {
            if self.engine.cancel.is_cancelled() {
                return Err(CliError::Cancelled);
            }
            self.write_progress("verify", &dir.strip_prefix(&self.local).unwrap_or(&dir).to_string_lossy(), None);
            let nodes = match self.engine.cli.list(&self.remote_of(&dir)) {
                Ok(nodes) => nodes,
                Err(CliError::Failed(text)) if cli::is_not_found(&text) => continue, // local-only folder
                Err(CliError::Cancelled) => return Err(CliError::Cancelled),
                Err(CliError::NotLoggedIn) => return Err(CliError::NotLoggedIn),
                Err(err) => {
                    let rel = dir.strip_prefix(&self.local).unwrap_or(&dir).display().to_string();
                    self.log(&format!("  could not check {rel}: {}", util::truncate(&err.to_string(), 200)));
                    complete = false;
                    continue;
                }
            };
            let mut by_name: HashMap<String, Vec<&Value>> = HashMap::new();
            for node in nodes.iter().filter(|n| cli::node_type(n) == "file") {
                if let Some(name) = cli::node_name(node) {
                    by_name.entry(name).or_default().push(node);
                }
            }
            for file in files {
                let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let Some(candidates) = by_name.get(&name) else { continue }; // local-only file
                match matches_any(&file, candidates) {
                    Ok(true) => {}
                    Ok(false) => self.set_aside(&file),
                    Err(err) => {
                        self.log(&format!("  could not read {}: {err}", file.display()));
                        complete = false;
                    }
                }
            }
        }
        Ok(complete)
    }

    /// Most likely a truncated download, but it could be a local edit made
    /// just before the interruption, so the file is moved, never deleted.
    fn set_aside(&mut self, file: &Path) {
        let rel = file.strip_prefix(&self.local).unwrap_or(file).to_path_buf();
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let dest = self.quarantine().join(stamp).join(&rel);
        self.log(&format!("  setting aside file that differs from Drive: {} -> {}", rel.display(), dest.display()));
        let moved = dest.parent().map_or(Ok(()), fs::create_dir_all).and_then(|()| move_file(file, &dest));
        if let Err(err) = moved {
            self.error(format!("could not set aside {}: {err}", rel.display()));
        }
    }

    fn prune_quarantine(&self) {
        let limit = now_secs() - QUARANTINE_DAYS * 86400;
        let Ok(entries) = fs::read_dir(self.quarantine()) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && util::mtime_secs(&path).is_some_and(|t| t < limit) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }

    /// Deals with the marker of an earlier unclean download. Returns true if
    /// the local folder is now known to be free of partial files.
    fn resolve_marker(&mut self) -> CliResult<bool> {
        let marker = self.marker();
        let Some(heartbeat) = util::mtime_secs(&marker) else { return Ok(true) };
        let pending: Vec<Pending> =
            fs::read_to_string(&marker).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let local = self.local.clone();
        // the run was killed: whatever was being written then is suspect
        let mut complete = self.verify_suspects(&local, heartbeat - SUSPECT_WINDOW)?;
        // items that failed while the run kept going: everything they wrote
        for item in &pending {
            complete &= self.verify_suspects(&local.join(&item.name), item.since)?;
        }
        if complete {
            let _ = fs::remove_file(&marker);
        }
        Ok(complete)
    }

    /// Returns true if the local folder is known to be free of partial files.
    fn download_pass(&mut self) -> CliResult<bool> {
        if !self.resolve_marker()? {
            return Ok(false);
        }
        let names = self.list_remote_top()?;
        if names.is_empty() {
            self.log("remote folder is empty, nothing to download");
            return Ok(true);
        }
        let marker = self.marker();
        util::touch(&marker).map_err(|e| CliError::Io(format!("cannot write {}: {e}", marker.display())))?;
        let _ = fs::remove_file(self.state.join("last-download.log"));
        self.log(&format!("download: {} -> {}", self.remote, self.local.display()));

        // heartbeat: keeps the marker's date close to "now" while downloading
        let (stop, stopped) = mpsc::channel::<()>();
        let heartbeat = {
            let (marker, state, local, integrate) =
                (marker.clone(), self.state.clone(), self.local.clone(), self.engine.integrate);
            thread::spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(HEARTBEAT) {
                    let _ = util::touch(&marker);
                    desktop::set_status(&state, &local, State::Syncing, integrate);
                }
            })
        };

        let mut failed: Vec<Pending> = Vec::new();
        let mut fatal: Option<CliError> = None;
        let done = names.iter().filter(|n| self.round.downloaded.contains_key(*n)).count();
        if done > 0 {
            self.log(&format!("  going on with this sync round: {done} of {} item(s) already downloaded", names.len()));
        }
        for name in &names {
            if self.round.downloaded.contains_key(name) {
                continue;
            }
            let since = now_secs() - 2;
            let started = util::nanos(std::time::SystemTime::now());
            let args: Vec<OsString> = vec![
                "filesystem".into(),
                "download".into(),
                "-f".into(),
                "skip".into(),
                "-d".into(),
                "merge".into(),
                cli::join_path(&self.remote, name).into(),
                self.local.clone().into_os_string(),
            ];
            match self.transfer("download", name, &args, "last-download.log") {
                Ok(()) => {
                    self.outcome.downloaded += 1;
                    self.remember_downloads(name, started);
                    let done = util::nanos(std::time::SystemTime::now());
                    let clamp = |n: i128| n.clamp(0, i64::MAX as i128) as i64;
                    self.round.downloaded.insert(name.clone(), (clamp(started), clamp(done)));
                    self.save_round();
                }
                Err(err @ (CliError::Cancelled | CliError::Io(_))) => {
                    fatal = Some(err);
                    break;
                }
                Err(err) => {
                    failed.push(Pending { name: name.clone(), since });
                    self.error(format!("download {name}: {}", util::truncate(&err.to_string(), 300)));
                    if err == CliError::NotLoggedIn {
                        self.outcome.auth_expired = true;
                        break;
                    }
                }
            }
        }
        drop(stop);
        let _ = heartbeat.join();
        let _ = util::touch(&marker);

        if let Some(err) = fatal {
            // like a killed run: the marker stays and the next run verifies
            let _ = write_pending(&marker, &failed);
            return Err(err);
        }
        if failed.is_empty() {
            let _ = fs::remove_file(&marker);
            return Ok(true);
        }
        self.log("download did not finish cleanly; checking the files it wrote, and retrying next run");
        let _ = write_pending(&marker, &failed);
        let local = self.local.clone();
        let mut complete = !self.outcome.auth_expired;
        if complete {
            for item in &failed {
                complete &= self.verify_suspects(&local.join(&item.name), item.since)?;
            }
        }
        if complete {
            let _ = fs::remove_file(&marker);
        }
        Ok(false)
    }

    /// Files and empty folders created or changed since `stamp`, in nanoseconds
    /// (`None` = everything), or since their top-level item was uploaded in
    /// this round, whichever is later.
    fn changed_since(&self, stamp: Option<i128>) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let changed = |path: &Path, md: &fs::Metadata| {
            let at = Self::changed_at(md);
            let top = self.top_of(path);
            let top = top.as_deref().unwrap_or_default();
            if self.round.came_from_drive(top, at) {
                return false; // written by this round's download of it
            }
            let uploaded = self.round.uploaded.get(top).copied().map(i128::from);
            match stamp.max(uploaded) {
                Some(since) => at >= since,
                None => true,
            }
        };
        let (mut files, mut dirs) = (Vec::new(), Vec::new());
        let mut stack = vec![self.local.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let Ok(md) = fs::symlink_metadata(&path) else { continue };
                if md.is_dir() {
                    if self.excluded(&name.to_string_lossy()) {
                        continue;
                    }
                    let empty = fs::read_dir(&path)
                        .map(|mut inner| inner.all(|e| e.is_ok_and(|e| e.file_name() == ".directory")))
                        .unwrap_or(false);
                    if empty && changed(&path, &md) {
                        dirs.push(path.clone());
                    }
                    stack.push(path);
                } else if md.is_file() && self.wanted(&name) && changed(&path, &md) {
                    files.push(path);
                }
            }
        }
        files.sort();
        dirs.sort();
        (files, dirs)
    }

    /// The top-level names in the local folder that are synced.
    fn local_tops(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.local) else { return Vec::new() };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || t.is_file()) && self.wanted(&e.file_name()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn upload_pass(&mut self, stamp: Option<i128>) -> CliResult<bool> {
        let (mut files, mut dirs) = self.changed_since(stamp);
        let scan = self.scan_time.map(|t| util::nanos(t).clamp(0, i64::MAX as i128) as i64);
        // never synced completely: what is already on Drive is not sent again
        let compare = stamp.is_none();
        // what the comparison before the downloads found on Drive, by top-level item
        let mut known: BTreeMap<String, usize> = BTreeMap::new();
        if compare {
            let on_drive = |path: &Path, folder: bool| {
                let (Ok(rel), Ok(md)) = (path.strip_prefix(&self.local), fs::symlink_metadata(path)) else { return false };
                let at = Self::changed_at(&md);
                if folder {
                    self.round.folder_on_drive(rel, at)
                } else {
                    self.round.known_on_drive(rel, at)
                }
            };
            files.retain(|file| {
                let keep = !on_drive(file, false);
                if !keep {
                    *known.entry(self.top_of(file).unwrap_or_default()).or_default() += 1;
                }
                keep
            });
            dirs.retain(|dir| !on_drive(dir, true));
        }
        let mut by_top: BTreeMap<String, (Vec<PathBuf>, Vec<PathBuf>)> = BTreeMap::new();
        for file in files {
            by_top.entry(self.top_of(&file).unwrap_or_default()).or_default().0.push(file);
        }
        for dir in dirs {
            by_top.entry(self.top_of(&dir).unwrap_or_default()).or_default().1.push(dir);
        }
        // what has nothing to send is in line with Drive as of the scan
        if let Some(scan) = scan {
            for name in self.local_tops() {
                if !by_top.contains_key(&name) {
                    self.round.uploaded.insert(name, scan);
                }
            }
            self.save_round();
        }
        if by_top.is_empty() {
            match known.values().sum::<usize>() {
                0 => self.log("upload: no local changes"),
                same => self.log(&format!("upload: nothing to send, {same} local file(s) are on Drive already")),
            }
            return Ok(true);
        }
        let (file_count, dir_count) =
            by_top.values().fold((0, 0), |(f, d), (files, dirs)| (f + files.len(), d + dirs.len()));
        self.log(&format!("upload: {file_count} changed file(s), {dir_count} changed folder(s) -> {}", self.remote));
        if compare {
            self.log("  not synced completely yet: comparing with Drive first, so files already there are not sent again");
        }
        let staging = self.state.join("staging");
        let _ = fs::remove_file(self.state.join("last-upload.log"));
        let mut clean = true;
        for (top, (files, dirs)) in by_top {
            if self.engine.cancel.is_cancelled() {
                return Err(CliError::Cancelled);
            }
            let (files, dirs) = if compare {
                let known = known.get(&top).copied().unwrap_or(0);
                self.not_on_drive(&top, known, files, dirs)?
            } else {
                (files, dirs)
            };
            if files.is_empty() && dirs.is_empty() {
                if let Some(scan) = scan {
                    self.round.uploaded.insert(top, scan);
                    self.save_round();
                }
                continue;
            }
            let _ = fs::remove_dir_all(&staging);
            let result = self.upload_staged(&staging, &files, &dirs);
            let _ = fs::remove_dir_all(&staging);
            match result? {
                true => self.outcome.uploaded += files.len() as u32,
                false => clean = false,
            }
            if self.outcome.auth_expired {
                break;
            }
        }
        if !clean {
            self.log("upload did not finish cleanly; changes will be retried next run");
        }
        Ok(clean)
    }

    /// Lists one Drive folder for the comparison with Drive.
    fn list_drive_folder(&self, dir: &Path) -> CliResult<Listing> {
        if self.engine.cancel.is_cancelled() {
            return Err(CliError::Cancelled);
        }
        match retry(self.engine.cancel, || self.engine.cli.list(&self.remote_of(dir))) {
            Ok(nodes) => {
                let mut by_name: HashMap<String, Vec<Value>> = HashMap::new();
                for node in nodes {
                    if let Some(name) = cli::node_name(&node) {
                        by_name.entry(name).or_default().push(node);
                    }
                }
                Ok(Listing::Found(by_name))
            }
            Err(CliError::Failed(text)) if cli::is_not_found(&text) => Ok(Listing::Missing),
            Err(err @ (CliError::Cancelled | CliError::NotLoggedIn | CliError::Io(_) | CliError::NotFound)) => Err(err),
            Err(err) => {
                let rel = dir.strip_prefix(&self.local).unwrap_or(dir).display().to_string();
                self.log(&format!(
                    "  could not compare {rel} with Drive ({}); its files count as not on Drive yet",
                    util::truncate(&err.to_string(), 200)
                ));
                Ok(Listing::Unknown)
            }
        }
    }

    /// What Drive holds in the local folder `dir`'s counterpart, listing each
    /// Drive folder at most once: a folder whose parent does not have it is
    /// not listed at all.
    fn listing<'b>(&self, dir: &Path, cache: &'b mut HashMap<PathBuf, Listing>) -> CliResult<&'b Listing> {
        // the folders from the nearest one already looked at down to `dir`
        let mut chain = Vec::new();
        let mut current = dir.to_path_buf();
        while !cache.contains_key(&current) {
            chain.push(current.clone());
            match current.parent() {
                Some(parent) if current != self.local && parent.starts_with(&self.local) => current = parent.to_path_buf(),
                _ => break,
            }
        }
        for path in chain.into_iter().rev() {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let parent = if path == self.local { None } else { path.parent().and_then(|p| cache.get(p)) };
            let listing = match parent {
                Some(Listing::Missing) => Listing::Missing,
                Some(Listing::Found(entries)) if !has_folder(entries, &name) => Listing::Missing,
                _ => self.list_drive_folder(&path)?,
            };
            cache.insert(path, listing);
        }
        Ok(cache.get(dir).unwrap_or(&Listing::Unknown))
    }

    /// Before the first complete sync: of the changed files and empty folders
    /// below the top-level item `top`, the ones that are not on Drive yet or
    /// differ from it (by size, or by SHA-1 when Drive states one). `known`:
    /// how many more files below it [`Self::check_pass`] found on Drive.
    fn not_on_drive(
        &mut self,
        top: &str,
        known: usize,
        files: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
    ) -> CliResult<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut cache: HashMap<PathBuf, Listing> = HashMap::new();
        let mut by_dir: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for file in files {
            let parent = file.parent().unwrap_or(&self.local).to_path_buf();
            by_dir.entry(parent).or_default().push(file);
        }
        let folders = by_dir.len() + dirs.len();
        let (mut send_files, mut send_dirs, mut same) = (Vec::new(), Vec::new(), known);
        for (done, (dir, files)) in by_dir.into_iter().enumerate() {
            if self.last_progress.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                self.publish_progress("check", top, format!("folder {} of {folders}", done + 1), Some(done as f64 * 100.0 / folders as f64));
            }
            let listing = self.listing(&dir, &mut cache)?;
            let Listing::Found(entries) = listing else {
                send_files.extend(files);
                continue;
            };
            for file in files {
                let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let candidates: Vec<&Value> =
                    entries.get(&name).map(|nodes| nodes.iter().filter(|n| cli::node_type(n) == "file").collect()).unwrap_or_default();
                // unreadable or gone since the scan: the upload reports it
                if !candidates.is_empty() && matches_any(&file, &candidates).unwrap_or(false) {
                    same += 1;
                } else {
                    send_files.push(file);
                }
            }
        }
        for dir in dirs {
            let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else { continue };
            let name = name.to_string_lossy().into_owned();
            match self.listing(parent, &mut cache)? {
                Listing::Found(entries) if has_folder(entries, &name) => {}
                _ => send_dirs.push(dir),
            }
        }
        self.log(&format!(
            "  {top}: {same} file(s) already on Drive, {} file(s) and {} empty folder(s) to upload",
            send_files.len(),
            send_dirs.len()
        ));
        Ok((send_files, send_dirs))
    }

    /// Before the first complete sync, before downloading: compares the local
    /// folders with Drive one at a time (name, size and SHA-1), so what is
    /// already there shows as synced right away instead of only after every
    /// download, and the upload pass does not compare it again. Folders
    /// compared earlier in this round and top-level items uploaded in it are
    /// skipped.
    fn check_pass(&mut self) -> CliResult<()> {
        if self.local_tops().is_empty() {
            return Ok(());
        }
        let mut cache: HashMap<PathBuf, Listing> = HashMap::new();
        let (mut folders, mut same, mut differ) = (0usize, 0usize, 0usize);
        let mut count = |done: Option<(usize, usize)>| {
            if let Some((s, d)) = done {
                folders += 1;
                same += s;
                differ += d;
            }
        };
        // the files at the top of the synced folder
        if !self.round.checked.contains_key(ROOT_KEY) {
            let item = self.local.file_name().unwrap_or_default().to_string_lossy().into_owned();
            self.publish_progress("check", &item, "folder 1 of 1".to_string(), Some(0.0));
            let local = self.local.clone();
            count(self.check_folder(&local, "", &mut cache)?);
            self.save_round();
        }
        for top in self.local_tops() {
            let path = self.local.join(&top);
            if self.round.uploaded.contains_key(&top) || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            // the folders below it, parents first (names that are not UTF-8 are left to the upload pass)
            let mut dirs = Vec::new();
            let mut stack = vec![path];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = fs::read_dir(&dir) else { continue };
                let mut below: Vec<PathBuf> = entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .filter(|e| e.file_name().to_str().is_some_and(|n| !self.excluded(n)))
                    .map(|e| e.path())
                    .collect();
                below.sort_by(|a, b| b.cmp(a));
                stack.extend(below);
                dirs.push(dir);
            }
            dirs.retain(|d| d.strip_prefix(&self.local).ok().and_then(Path::to_str).is_some_and(|r| !self.round.checked.contains_key(r)));
            let total = dirs.len();
            for (done, dir) in dirs.into_iter().enumerate() {
                if self.last_progress.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                    let percent = done as f64 * 100.0 / total as f64;
                    self.publish_progress("check", &top, format!("folder {} of {total}", done + 1), Some(percent));
                }
                let rel = dir.strip_prefix(&self.local).ok().and_then(Path::to_str).unwrap_or_default().to_string();
                count(self.check_folder(&dir, &rel, &mut cache)?);
                self.save_round_soon();
            }
            cache.clear();
            self.save_round();
        }
        if folders > 0 {
            self.log(&format!(
                "compared {folders} local folder(s) with Drive: {same} file(s) already there, {differ} not yet or different"
            ));
        }
        Ok(())
    }

    /// Compares the files directly in the local folder `dir` (`rel` relative
    /// to the local folder, empty for the folder itself) with its Drive
    /// counterpart and records the result in the round. `None` when it is not
    /// on Drive or could not be compared; otherwise how many files were found
    /// on Drive and how many not.
    fn check_folder(&mut self, dir: &Path, rel: &str, cache: &mut HashMap<PathBuf, Listing>) -> CliResult<Option<(usize, usize)>> {
        // before listing: a file changed after this may differ from the listing
        let at = util::nanos(std::time::SystemTime::now()).clamp(0, i64::MAX as i128) as i64;
        let top = rel.split('/').next().unwrap_or_default().to_string();
        let Listing::Found(entries) = self.listing(dir, cache)? else { return Ok(None) };
        let Ok(local_entries) = fs::read_dir(dir) else { return Ok(None) };
        let (mut same, mut differs, mut complete) = (0usize, Vec::new(), true);
        for entry in local_entries.flatten() {
            let name = entry.file_name();
            let Ok(md) = entry.path().symlink_metadata() else { continue };
            if !md.is_file() || !self.wanted(&name) {
                continue;
            }
            let Some(name) = name.to_str() else {
                complete = false; // its listing name would be a guess
                continue;
            };
            let file_rel = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
            let file_top = if rel.is_empty() { name } else { top.as_str() };
            if self.round.came_from_drive(file_top, Self::changed_at(&md)) {
                same += 1; // written by this round's download
                continue;
            }
            let candidates: Vec<&Value> =
                entries.get(name).map(|nodes| nodes.iter().filter(|n| cli::node_type(n) == "file").collect()).unwrap_or_default();
            if !candidates.is_empty() && matches_any(&entry.path(), &candidates).unwrap_or(false) {
                same += 1;
            } else {
                differs.push(file_rel);
            }
        }
        // only the subfolders are needed from now on
        if let Some(Listing::Found(entries)) = cache.get_mut(dir) {
            entries.retain(|_, nodes| {
                nodes.retain(|n| cli::node_type(n) == "folder");
                !nodes.is_empty()
            });
        }
        let differ = differs.len();
        self.round.differs.extend(differs);
        if complete {
            let key = if rel.is_empty() { ROOT_KEY } else { rel };
            self.round.checked.insert(key.to_string(), at);
        }
        Ok(Some((same, differ)))
    }

    /// Stages only the changed items in a mirror tree, so one CLI call per
    /// top-level item can merge them into Drive (called for one top-level
    /// item at a time). Reflink copies are instant
    /// on btrfs and leave the originals' timestamps untouched.
    fn upload_staged(&mut self, staging: &Path, files: &[PathBuf], dirs: &[PathBuf]) -> CliResult<bool> {
        let io_err = |what: &Path, e: std::io::Error| CliError::Io(format!("{}: {e}", what.display()));
        fs::create_dir_all(staging).map_err(|e| io_err(staging, e))?;
        let mut clean = true;
        for dir in dirs {
            let dest = staging.join(dir.strip_prefix(&self.local).unwrap_or(dir));
            fs::create_dir_all(&dest).map_err(|e| io_err(&dest, e))?;
        }
        for file in files {
            let rel = file.strip_prefix(&self.local).unwrap_or(file);
            let dest = staging.join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
            }
            let copied = Command::new("cp")
                .args(["--reflink=auto", "--preserve=timestamps", "--"])
                .arg(file)
                .arg(&dest)
                .stdin(Stdio::null())
                .output();
            match copied {
                Ok(out) if out.status.success() => {}
                // deleted since the scan: nothing to upload
                _ if fs::symlink_metadata(file).is_err() => {}
                Ok(out) => {
                    let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    self.error(format!("could not stage {}: {}", rel.display(), util::truncate(&why, 200)));
                    clean = false;
                }
                Err(e) => return Err(CliError::Io(format!("cp: {e}"))),
            }
        }
        let mut top: Vec<PathBuf> = fs::read_dir(staging).map_err(|e| io_err(staging, e))?.flatten().map(|e| e.path()).collect();
        top.sort();
        for item in top {
            let name = item.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let args: Vec<OsString> = vec![
                "filesystem".into(),
                "upload".into(),
                "-f".into(),
                "create-new-revision".into(),
                "-d".into(),
                "merge".into(),
                item.into_os_string(),
                self.remote.clone().into(),
            ];
            // an upload can simply be repeated: identical files are skipped
            let mut attempt = 0;
            let result = loop {
                match self.transfer("upload", &name, &args, "last-upload.log") {
                    Err(CliError::Failed(text)) if cli::is_transient(&text) && attempt < RETRY_BACKOFF.len() => {
                        self.log(&format!("  upload {name}: {}; trying again", util::truncate(&text, 200)));
                        thread::sleep(RETRY_BACKOFF[attempt]);
                        attempt += 1;
                    }
                    other => break other,
                }
            };
            match result {
                Ok(()) => {
                    self.remember_uploads(&name, files);
                    // what this run staged is on Drive: not sent again in this round
                    // (unless some of it could not be staged)
                    if let Some(scan) = self.scan_time.filter(|_| clean) {
                        self.round.uploaded.insert(name.clone(), util::nanos(scan).min(i64::MAX as i128) as i64);
                        self.save_round();
                    }
                }
                Err(err @ (CliError::Cancelled | CliError::Io(_))) => return Err(err),
                Err(err) => {
                    self.error(format!("upload {name}: {}", util::truncate(&err.to_string(), 300)));
                    clean = false;
                    if err == CliError::NotLoggedIn {
                        self.outcome.auth_expired = true;
                        break;
                    }
                }
            }
        }
        Ok(clean)
    }

    /// Creates the Drive folder of a new pair if it does not exist yet (its
    /// parent must exist).
    fn ensure_remote(&mut self) -> CliResult<()> {
        if self.remote == crate::config::REMOTE_ROOT {
            return Ok(());
        }
        match retry(self.engine.cancel, || self.engine.cli.info(&self.remote)) {
            Ok(_) => Ok(()),
            Err(CliError::Failed(text)) if cli::is_not_found(&text) => {
                let Some((parent, name)) = cli::split_remote(&self.remote) else {
                    return Err(CliError::Failed(text));
                };
                self.log(&format!("creating the Drive folder {}", self.remote));
                self.engine.cli.mkdir(&parent, &name)
            }
            Err(err) => Err(err),
        }
    }

    fn sync(&mut self, first_run: bool) -> CliResult<bool> {
        self.ensure_remote()?;
        if self.direction.uploads() && !self.stamp().exists() {
            self.check_pass()?;
        }
        let clean = if self.direction.downloads() { self.download_pass()? } else { self.resolve_marker()? };
        if !clean {
            return Ok(false);
        }
        // everything local up to now is on Drive once this run succeeds
        self.scan_time = Some(std::time::SystemTime::now());
        if !self.direction.uploads() {
            return Ok(true);
        }
        if first_run && self.direction.downloads() {
            // what the downloads wrote is not sent back (see `changed_since`)
            self.log("first run: everything local came from Drive; only what changed meanwhile is uploaded");
        }
        let stamp = util::mtime_nanos(&self.stamp());
        self.upload_pass(stamp)
    }

    fn run(mut self) -> PairOutcome {
        if let Err(e) = fs::create_dir_all(&self.state) {
            self.error(format!("cannot create {}: {e}", self.state.display()));
            return self.outcome;
        }
        self.prune_quarantine();
        // The state describes one local folder and one Drive folder. If the
        // pair now points somewhere else, "already uploaded" no longer holds.
        let recorded_local = util::read_trimmed(&self.state.join("root")).map(PathBuf::from);
        let recorded_remote = util::read_trimmed(&self.state.join("remote"));
        let moved = recorded_local.is_some_and(|l| l != self.local) || recorded_remote.is_some_and(|r| r != self.remote);
        if moved {
            self.log("this folder pair was changed; treating it as a new one");
            forget_state_files(&self.state);
        }
        let _ = util::write_atomic(&self.state.join("remote"), format!("{}\n", self.remote).as_bytes());
        let started_at = Instant::now();
        self.round = Round::resume(Round::load(&self.state), now_secs());
        self.save_round();
        let local_empty = fs::read_dir(&self.local).map(|mut d| d.next().is_none()).unwrap_or(true);
        let first_run = !self.stamp().exists() && (local_empty || self.round.first_run);
        if first_run && !self.round.first_run {
            self.round.first_run = true;
            self.save_round();
        }
        if let Err(e) = fs::create_dir_all(&self.local) {
            self.error(format!("cannot create {}: {e}", self.local.display()));
            self.set_status(State::Failed);
            return self.outcome;
        }
        self.set_status(State::Syncing);

        let ok = match self.sync(first_run) {
            Ok(clean) => clean && self.outcome.errors.is_empty(),
            Err(CliError::Cancelled) => false,
            Err(err) => {
                self.outcome.auth_expired |= err == CliError::NotLoggedIn;
                self.error(err.to_string());
                false
            }
        };
        // Asked to stop: not a failure. The folder stays "syncing" (what is
        // not on Drive yet shows as waiting) until the next run goes on, or
        // "paused" when syncing was paused (`stop_runs` marks it).
        self.outcome.stopped = !ok && self.engine.cancel.is_cancelled();
        if self.outcome.stopped {
            self.log("  stopped before it finished; the next sync goes on from here");
            self.outcome.ok = false;
            return self.outcome;
        }
        let scan_time = self.scan_time.filter(|_| ok);
        if let Some(scan_time) = scan_time {
            let secs = util::nanos(scan_time) / 1_000_000_000;
            let _ = util::write_atomic(&self.state.join("synced-until"), format!("{secs}\n").as_bytes());
            // the round is complete; the next run checks everything again
            let _ = fs::remove_file(self.state.join(ROUND_FILE));
            let _ = fs::remove_file(self.state.join(ROUND_PROGRESS));
        }
        self.set_status(if ok { State::Synced } else { State::Failed });
        if let Some(scan_time) = scan_time {
            // The next run uploads what changed after this run looked at the
            // local folder. (Not "after this run started": everything it
            // downloaded would then count as changed.)
            let _ = util::touch_time(&self.stamp(), scan_time);
            self.log(&format!("sync finished in {}s", started_at.elapsed().as_secs()));
        }
        self.outcome.ok = ok;
        self.outcome
    }
}

const STATE_FILES: [&str; 10] = [
    ROUND_FILE,
    ROUND_PROGRESS,
    "root",
    "remote",
    "status",
    "synced-until",
    "last-success",
    "download-in-progress",
    "last-download.log",
    "last-upload.log",
];

fn forget_state_files(pair_state: &Path) {
    for name in STATE_FILES {
        let _ = fs::remove_file(pair_state.join(name));
    }
    let _ = fs::remove_dir_all(pair_state.join("staging"));
}

/// Forgets what is known about a folder pair (after it was removed), so the
/// file manager stops showing emblems for it. Quarantined files are kept.
pub fn forget_pair_state(state_dir: &Path, pair_id: &str) {
    let dir = pair_state_dir(state_dir, pair_id);
    forget_state_files(&dir);
    if dir != state_dir {
        let _ = fs::remove_dir(&dir); // only if nothing (no quarantine) is left
    }
}

fn write_pending(marker: &Path, pending: &[Pending]) -> std::io::Result<()> {
    let text = serde_json::to_string(pending).map_err(std::io::Error::other)?;
    util::write_atomic(marker, text.as_bytes())
}

/// True if the local file has the size and SHA-1 of one of the Drive files
/// with its name. A Drive file that states neither cannot be compared and
/// counts as a match.
fn matches_any(file: &Path, candidates: &[&Value]) -> std::io::Result<bool> {
    let local_size = fs::metadata(file)?.len();
    let mut local_sha1: Option<String> = None;
    for node in candidates {
        let (size, sha1) = cli::node_claimed(node);
        if size.is_some_and(|s| s != local_size) {
            continue;
        }
        if let Some(sha1) = sha1 {
            if local_sha1.is_none() {
                local_sha1 = Some(util::sha1_of(file)?);
            }
            if local_sha1.as_deref() != Some(sha1.as_str()) {
                continue;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

/// Rename, or copy and delete when the destination is on another file system.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(from, to)?;
            fs::remove_file(from)
        }
    }
}

/// Repeats a read-only CLI call after a network hiccup.
fn retry<T>(cancel: &Cancel, mut call: impl FnMut() -> CliResult<T>) -> CliResult<T> {
    let mut attempt = 0;
    loop {
        match call() {
            Err(CliError::Failed(text)) if cli::is_transient(&text) && attempt < RETRY_BACKOFF.len() => {
                if cancel.is_cancelled() {
                    return Err(CliError::Cancelled);
                }
                thread::sleep(RETRY_BACKOFF[attempt]);
                attempt += 1;
            }
            other => return other,
        }
    }
}

impl Engine<'_> {
    /// Syncs one folder pair. The caller holds the run lock.
    pub fn run_pair(&self, pair: &Pair) -> PairOutcome {
        let mut excludes = Vec::new();
        for text in &pair.exclude {
            match glob::Pattern::new(text) {
                Ok(pattern) => excludes.push(pattern),
                Err(e) => (self.log)(&format!("ignoring exclude pattern “{text}”: {e}")),
            }
        }
        (self.log)(&format!("syncing {} with {}", pair.local_path().display(), pair.remote));
        PairRun {
            engine: self,
            id: pair.id.clone(),
            local: pair.local_path(),
            remote: pair.remote.clone(),
            direction: pair.direction,
            state: pair_state_dir(&self.state_dir, &pair.id),
            excludes,
            scan_time: None,
            outcome: PairOutcome { id: pair.id.clone(), ..PairOutcome::default() },
            last_progress: None,
            fetched: Default::default(),
            round: Round::default(),
            round_saved: None,
        }
        .run()
    }
}

/// One complete run over every enabled folder pair (or only `only`), with
/// history and notification. `force` runs even when paused.
pub fn run(
    config: &Config,
    state_dir: &Path,
    only: Option<&str>,
    force: bool,
    integrate: bool,
    cancel: &Cancel,
    log: &(dyn Fn(&str) + Sync),
) -> RunResult {
    if config.paused && !force {
        log("sync is paused");
        // the file manager shows that syncing is stopped (also after `pause` in a terminal)
        if !is_running(state_dir) {
            mark_paused(config, state_dir, integrate);
        }
        return RunResult::Paused;
    }
    let _lock = match RunLock::acquire(state_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            log("another sync is already running, exiting");
            return RunResult::Busy;
        }
        Err(e) => {
            let msg = format!("cannot lock {}: {e}", state_dir.display());
            log(&msg);
            return RunResult::Done(vec![PairOutcome { id: "lock".into(), errors: vec![msg], ..Default::default() }]);
        }
    };
    let started = Instant::now();
    let pairs: Vec<&Pair> = config.enabled_pairs().filter(|p| only.is_none_or(|id| p.id == id)).collect();
    // folders that were stopped are waiting for this run now
    for pair in &pairs {
        let state = pair_state_dir(state_dir, &pair.id);
        if util::read_trimmed(&state.join("status")).as_deref() == Some(State::Paused.as_str()) {
            desktop::set_status(&state, &pair.local_path(), State::Syncing, integrate);
        }
    }
    let fail_all = |msg: String| -> Vec<PairOutcome> {
        log(&msg);
        pairs
            .iter()
            .map(|pair| {
                let state = pair_state_dir(state_dir, &pair.id);
                desktop::set_status(&state, &pair.local_path(), State::Failed, integrate);
                PairOutcome { id: pair.id.clone(), errors: vec![msg.clone()], ..Default::default() }
            })
            .collect()
    };

    let outcomes = match (config.check_pairs(), Cli::find(&config.cli_path)) {
        (Err(msg), _) => fail_all(msg),
        (_, Err(err)) => fail_all(err.to_string()),
        (Ok(()), Ok(cli)) => {
            let engine = Engine { cli: &cli, cancel, state_dir: state_dir.to_path_buf(), integrate, log };
            let mut outcomes = Vec::new();
            for pair in &pairs {
                let outcome = engine.run_pair(pair);
                let stop = cancel.is_cancelled() || outcome.auth_expired;
                outcomes.push(outcome);
                if stop {
                    break;
                }
            }
            outcomes
        }
    };
    let _ = fs::remove_file(state_dir.join("progress.json"));

    let ok = outcomes.iter().all(|o| o.ok);
    let errors: Vec<String> = outcomes.iter().flat_map(|o| o.errors.iter().cloned()).collect();
    history::append(
        state_dir,
        history::Entry {
            finished: now_secs(),
            ok,
            seconds: started.elapsed().as_secs(),
            pairs: outcomes.len() as u32,
            downloaded: outcomes.iter().map(|o| o.downloaded).sum(),
            uploaded: outcomes.iter().map(|o| o.uploaded).sum(),
            errors: errors.clone(),
            stopped: outcomes.iter().any(|o| o.stopped),
        },
    );
    if ok {
        notify::clear(state_dir);
    } else if config.notifications && integrate && !cancel.is_cancelled() {
        notify::notify_failure(state_dir, &errors.join("\n"), outcomes.iter().any(|o| o.auth_expired));
    }
    RunResult::Done(outcomes)
}

/// Called when the systemd service has stopped (`ExecStopPost`), so the
/// status is right even if the run was killed: a folder still marked as
/// syncing becomes `synced` or `failed`.
pub fn mark_result(config: &Config, state_dir: &Path, good: bool, integrate: bool) {
    // a run started some other way is still going: leave its status alone
    let Ok(Some(_lock)) = RunLock::acquire(state_dir) else { return };
    for pair in &config.pairs {
        let state = pair_state_dir(state_dir, &pair.id);
        if util::read_trimmed(&state.join("status")).as_deref() == Some("syncing") {
            let result = if good { State::Synced } else { State::Failed };
            desktop::set_status(&state, &pair.local_path(), result, integrate);
        }
    }
    let _ = fs::remove_file(state_dir.join("progress.json"));
}

/// The state directory of a pair below the default base directory.
pub fn default_pair_state_dir(pair_id: &str) -> PathBuf {
    pair_state_dir(&paths::state_dir(), pair_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_of_a_replaced_program_is_told_apart() {
        let dir = util::test_dir("same-program");
        let sleep = ["/usr/bin/sleep", "/bin/sleep"].into_iter().map(Path::new).find(|p| p.is_file()).expect("sleep");
        let program = dir.join("proton-drive-sync");
        fs::copy(sleep, &program).unwrap();
        // another test thread forking while the copy was open for writing
        // holds it open for a moment: exec then fails with "text file busy"
        const ETXTBSY: i32 = 26;
        let mut tries = 0;
        let mut child = loop {
            match Command::new(&program).arg("30").spawn() {
                Err(e) if e.raw_os_error() == Some(ETXTBSY) && tries < 100 => {
                    tries += 1;
                    thread::sleep(Duration::from_millis(20));
                }
                other => break other.unwrap(),
            }
        };
        let pid = child.id() as i32;
        assert_eq!(same_program(pid, &program), Some(true));
        assert_eq!(same_program(pid, &std::env::current_exe().unwrap()), Some(false));
        // an update renames a new build into place; the run keeps the old one
        let new = dir.join("new");
        fs::write(&new, b"another build").unwrap();
        fs::rename(&new, &program).unwrap();
        assert_eq!(same_program(pid, &program), Some(false));
        assert_eq!(same_program(pid, &dir.join("missing")), None);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(same_program(pid, &program), None);
        // nothing of this test is holding the run lock: nothing is stopped
        assert_eq!(stop_outdated_runs(&dir, &program, Duration::from_secs(1)), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rounds_resume_for_twelve_hours() {
        let fresh = Round::resume(None, 1000);
        assert_eq!((fresh.started, fresh.downloaded.len(), fresh.first_run), (1000, 0, false));
        let mut round = Round { started: 1000, first_run: true, ..Round::default() };
        round.downloaded.insert("A".into(), (1, 2));
        round.uploaded.insert("B".into(), 3);
        assert_eq!(Round::resume(Some(round.clone()), 1000 + ROUND_MAX_SECS), round, "still going on");
        let old = Round::resume(Some(round.clone()), 1001 + ROUND_MAX_SECS);
        assert!(old.downloaded.is_empty(), "downloads are checked again");
        assert_eq!(old.earlier.get("A"), Some(&vec![(1, 2)]), "what they wrote still came from Drive");
        assert!(old.came_from_drive("A", 2) && !old.came_from_drive("A", 3) && !old.came_from_drive("B", 2));
        assert_eq!((old.started, old.uploaded, old.first_run), (1001 + ROUND_MAX_SECS, round.uploaded.clone(), true));
        assert!(Round::resume(Some(round), 999).downloaded.is_empty(), "a clock set back starts over");
    }

    #[test]
    fn round_progress_never_shows_green_too_early() {
        const NS: i64 = 1_000_000_000;
        let mut round = Round::default();
        round.uploaded.insert("Up".into(), 500 * NS + 300_000_000);
        round.downloaded.insert("Down".into(), (100 * NS + 200_000_000, 110 * NS + 900_000_000));
        round.earlier.insert("Down".into(), vec![(50 * NS, 50 * NS + 10)]); // under a second: nothing sure
        round.checked.insert("Photos/2024".into(), 700 * NS + 1);
        round.checked.insert(ROOT_KEY.into(), 800 * NS);
        round.differs.insert("Photos/2024/new.jpg".into());
        let covers = round.covers();
        let get = |name: &str| covers[std::ffi::OsStr::new(name)].clone();
        assert_eq!(get("Up"), Cover { before: Some(499), ..Cover::default() });
        assert_eq!(get("Down"), Cover { windows: vec![(101, 109)], ..Cover::default() });
        assert_eq!(get("Photos/2024"), Cover { files_before: Some(699), ..Cover::default() });
        assert_eq!(get(ROOT_KEY), Cover { files_before: Some(799), ..Cover::default() });
        assert_eq!(get("Photos/2024/new.jpg"), Cover { differs: true, ..Cover::default() });
        let parsed = crate::status::parse_round(&format_round(&covers));
        assert_eq!(parsed, covers);

        // the upload pass trusts the same comparison, to the nanosecond
        let at = |n: i64| n as i128;
        assert!(round.known_on_drive(Path::new("Photos/2024/a.jpg"), at(700 * NS + 1)));
        assert!(!round.known_on_drive(Path::new("Photos/2024/a.jpg"), at(700 * NS + 2)), "changed after it");
        assert!(!round.known_on_drive(Path::new("Photos/2024/new.jpg"), 0));
        assert!(!round.known_on_drive(Path::new("Photos/2024/deep/a.jpg"), 0));
        assert!(round.known_on_drive(Path::new("top.txt"), at(800 * NS)));
        assert!(round.folder_on_drive(Path::new("Photos/2024"), 0));
        assert!(!round.folder_on_drive(Path::new("Photos"), 0));
        // and keeps it when a long round starts its downloads over
        let later = Round::resume(Some(Round { started: 1, ..round.clone() }), 2 + ROUND_MAX_SECS);
        assert_eq!((later.checked, later.differs), (round.checked, round.differs));
    }

    #[test]
    fn lock_holders_from_proc_locks() {
        let locks = "1: FLOCK  ADVISORY  WRITE 6311 00:1f:4242 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 7000 00:1f:4242 0 EOF\n\
                     2: POSIX  ADVISORY  WRITE 6400 00:1f:4242 0 EOF\n\
                     3: FLOCK  ADVISORY  WRITE 6500 00:1f:14242 0 EOF\n\
                     4: FLOCK  ADVISORY  READ 6600 fd:02:4242 0 EOF\n";
        assert_eq!(flock_holders(locks, 4242), vec![6311, 6600], "waiters, POSIX locks and other files are left out");
        assert!(flock_holders("", 4242).is_empty());
    }

    #[test]
    fn processes() {
        let me = std::process::id() as i32;
        assert!(program_name(me).is_some_and(|n| n != "proton-drive-sync"));
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        assert!(children_of(me).contains(&(child.id() as i32)), "other tests may have children of their own");
        assert_eq!(program_name(child.id() as i32).as_deref(), Some("sleep"));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_held_lock_is_found() {
        let dir = crate::util::test_dir("lock-holders");
        let held = RunLock::acquire(&dir).unwrap().unwrap();
        assert_eq!(run_lock_holders(&dir), vec![std::process::id() as i32]);
        assert!(sync_runs(&dir).is_empty(), "never this process, and only sync runs");
        drop(held);
        // another test thread starting a program at that moment shares the
        // lock until its exec, for a few milliseconds
        let free = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            run_lock_holders(&dir).is_empty()
        });
        assert!(free);
        fs::remove_dir_all(&dir).unwrap();
    }
}
