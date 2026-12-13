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
//! Once a folder pair that syncs both ways has synced completely, another
//! pass takes the place of the download pass (see [`changes`]): it remembers
//! which local file is which item on Drive, and so it also syncs renames and
//! moves (both ways), what was deleted on Drive (the local copy goes to
//! the desktop's trash) and what was deleted here (Drive's copy goes to
//! Drive's trash). A pair that syncs one way only keeps the two passes
//! above.
//!
//! Not handled: a file edited only on Drive is not pulled over an existing
//! local copy (the official CLI cannot do it). Where the pass above does
//! not run (a pair that syncs one way, or with renames, moves and deletions
//! switched off), a file deleted here is not deleted on Drive: it is
//! fetched again.
//!
//! Safety: an interrupted download leaves truncated files under their final
//! names. Uploading those would overwrite good remote copies. So a marker file
//! exists while downloading; after an unclean download the files that may be
//! incomplete are compared with Drive (size and SHA-1), mismatches are moved
//! to a quarantine folder in the state directory (kept 14 days), and nothing
//! is uploaded until a download pass has finished cleanly.
//!
//! Speed: Drive keeps running totals for every folder (the bytes and the
//! number of items below it), and one request reads them. `drive-seen.json`
//! remembers the totals of the Drive folder and of each top-level folder in
//! it as they were when the local folder had everything in them. A run asks
//! for the totals first: where they are what they were, and nothing that is
//! on Drive was removed locally, Drive has nothing new and the folder is not
//! walked through. A rename or a move on Drive leaves the totals alone, so
//! every folder is still walked through once a day ([`FULL_WALK_SECS`]).
//! Where many Drive folders have to be looked at (the comparison before the
//! first complete sync, the check after an interrupted download), several
//! `proton-drive` processes run at a time, and a folder is reached by its id
//! rather than by its path.
//!
//! Resuming: a sync round can take hours the first time (hundreds of GB), and
//! a pause, a logout or an update must not throw that work away. `round.json`
//! remembers, until a run finishes cleanly, which top-level Drive items were
//! fully downloaded (skipped by the next runs for up to 12 hours) and which
//! top-level local items were uploaded and up to when (their files changed
//! before that are not sent again). `round-progress` says the same for the
//! file manager's emblems (`pds_status::Cover`), so a folder turns green as
//! soon as its part of the round is done, and not before.
//!
//! What a download wrote is not uploaded back. A downloaded file carries the
//! time it was written, like a file the person just saved, so the two are
//! told apart by what was there before: a download never touches a file
//! that exists (`round-before/` lists them for each download of the round),
//! so a file that was there and changed meanwhile was edited by the person
//! and goes up. What appeared while a folder was downloaded is looked up on
//! Drive right after (one listing for each folder that holds some): a file
//! Drive does not have, or has in another size in a version older than the
//! download, is the person's. Nothing is uploaded before that is known.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{self, Cancel, Cli, CliError, CliResult, Totals, TransferProgress};
use crate::config::{Config, Pair};
use crate::status::{format_round, skipped_name, Cover, State, ROOT_KEY, ROUND_PROGRESS};
use crate::util::{self, now_secs};
use crate::{desktop, events, history, links, notify, paths, recent, shown};

mod changes;

/// Seconds between marker touches while downloading.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// After a killed run, files written this close to the last heartbeat get verified.
const SUSPECT_WINDOW: i64 = 180;
const QUARANTINE_DAYS: i64 = 14;
/// How long a Drive folder whose totals stay the same is trusted without
/// walking through it. A rename or a move inside the folder, and an item
/// brought back from the trash, leave the totals as they were: only the walk
/// finds those.
pub const FULL_WALK_SECS: i64 = 24 * 3600;
/// The same, for a pair whose changes on Drive are told by the change
/// stream ([`events`]): the regular look is then only a safety net.
pub const EVENTS_WALK_SECS: i64 = 7 * 24 * 3600;
const RETRY_BACKOFF: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// What the engine is doing right now (`progress.json`), for the GUI.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub pair: String,
    /// `verify` | `check` | `download` | `upload`
    pub phase: String,
    /// The top-level item being transferred.
    pub item: String,
    /// The CLI's latest progress line, tidied up.
    pub detail: String,
    pub percent: Option<f64>,
    pub updated: i64,
}

/// A `check` step's detail while Drive is asked what changed since the last
/// sync (the folders' totals): a few requests, seconds unless Drive is slow.
pub const LOOKING_FOR_CHANGES: &str = "looking for changes";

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
    /// Files fetched from Drive one by one: new there, or gone here (a pair
    /// whose items are remembered, see [`changes`]).
    pub fetched: u32,
    /// Files and folders renamed or moved, here or on Drive, as the other
    /// side has them.
    pub renamed: u32,
    /// Local files moved to the trash because they were deleted on Drive.
    pub removed: u32,
    /// Files moved to Drive's trash because they were deleted here.
    pub trashed_on_drive: u32,
    /// Files that wait for the person's decision: neither removed nor
    /// uploaded until then.
    pub held: u32,
    /// How many of those this run found.
    pub held_new: u32,
    /// How many of the ones this run found were deleted here and are still
    /// on Drive (the others are here, and no longer on Drive).
    pub held_new_gone: u32,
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
    /// The settings the run started with.
    pub config: &'a Config,
    /// Base state directory (see [`paths::state_dir`]).
    pub state_dir: PathBuf,
    /// Update the file manager's icons (off in tests).
    pub integrate: bool,
    /// How many `proton-drive` processes look at Drive folders at once.
    pub parallel: usize,
    /// The most local files one sync moves to the trash on its own (see
    /// [`Config::removal_limit`]).
    pub removal_limit: u64,
    /// Sync deletions, renames and moves ([`Config::sync_moves_and_deletions`]).
    pub moves: bool,
    /// Where removed files go instead of the desktop's trash (the tests).
    pub trash_home: Option<PathBuf>,
    /// Tell what a sync would change, and change nothing (see [`preview`]).
    pub dry_run: bool,
    /// Tells which items changed on Drive ([`Config::events_path`]).
    pub events: Option<&'a events::Helper>,
    /// Started because something changed: the folders that are only due for
    /// their regular look are left to the timer's runs.
    pub quick: bool,
    pub log: &'a (dyn Fn(&str) + Sync),
}

/// Shows the synced folders' states in the file manager while a run goes
/// on (see [`shown`]). Owns what it needs, so a heartbeat thread can have one.
#[derive(Clone)]
pub(crate) struct Shower {
    config: Config,
    state_dir: PathBuf,
    cancel: Cancel,
    integrate: bool,
}

impl Shower {
    /// Records that the run is working on the folder `local` and shows what
    /// that means for the folders.
    pub(crate) fn syncing(&self, state: &Path, local: &Path) {
        desktop::write_state(state, local, State::Syncing);
        self.show();
    }

    /// Not once the run was asked to stop: whoever stopped it knows what to
    /// show (after Pause sync that is "paused", which these settings, read
    /// when the run started, do not say).
    pub(crate) fn show(&self) {
        if self.integrate && !self.cancel.is_cancelled() {
            shown::show(&self.config, &self.state_dir, true);
        }
    }
}

impl Engine<'_> {
    pub(crate) fn shower(&self) -> Shower {
        Shower { config: self.config.clone(), state_dir: self.state_dir.clone(), cancel: self.cancel.clone(), integrate: self.integrate }
    }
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

    /// This round's downloads of the top-level item `top` that were going on
    /// at `at` (nanoseconds), by the time each began.
    fn downloads_at<'a>(&'a self, top: &str, at: i128) -> impl Iterator<Item = i64> + 'a {
        let all = self.downloaded.get(top).into_iter().chain(self.earlier.get(top).into_iter().flatten());
        all.filter(move |&&(from, to)| (from as i128..=to as i128).contains(&at)).map(|&(from, _)| from)
    }

    /// True if the file or folder `rel` (relative to the local folder) below
    /// the top-level item `top`, changed at `at`, was written by one of this
    /// round's downloads of `top`: it changed while one was going on, it was
    /// not there before that one began (see [`Before`]), and it was not found
    /// to be missing on Drive afterwards.
    fn came_from_drive(&self, before: &Before, top: &str, rel: &Path, at: i128) -> bool {
        if rel.to_str().is_some_and(|rel| self.differs.contains(rel)) {
            return false;
        }
        self.downloads_at(top, at).any(|from| before.get(&(top.to_string(), from)).is_none_or(|there| !there.contains(&path_id(rel))))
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
const SEEN_FILE: &str = "drive-seen.json";
/// Beside the download marker: the paths that existed before the downloads began.
const BEFORE_FILE: &str = "download-before";
/// Beside the round: what was there before each of its downloads (see [`Before`]).
const BEFORE_DIR: &str = "round-before";

/// The regular files that were below a top-level item before a download of
/// it began, as [`path_id`]s, by the item's name and the time the download
/// began (as in [`Round::downloaded`]). A download never touches a file that
/// exists: whenever one of these changed, the download did not write it.
type Before = HashMap<(String, i64), HashSet<u64>>;

fn before_path(pair_state: &Path, top: &str, from: i64) -> PathBuf {
    pair_state.join(BEFORE_DIR).join(format!("{:016x}-{from}", path_id(Path::new(top))))
}

/// Marks a download of the round whose new files were sorted out: which of
/// them the person made (see [`PairRun::sort_out`]).
fn sorted_mark(pair_state: &Path, top: &str, from: i64) -> PathBuf {
    let mut name = before_path(pair_state, top, from).into_os_string();
    name.push(".sorted");
    PathBuf::from(name)
}

/// How much older than the start of a download a file's version on Drive
/// must be for the download to have fetched that very version for sure
/// (the two clocks need not agree; see [`made_here`]).
const REVISION_SLACK_SECS: i64 = 3600;

/// Whether a file of `size` bytes that appeared in a local folder while a
/// download into it was going on (begun at `began`, Unix seconds) was made
/// by the person, going by the Drive files with its name in that folder
/// (`same_name`). Yes, if there is none. If one has its size, or states
/// none, the download wrote it. If the sizes differ, the person changed
/// what the download wrote or put a file of their own there: but that is
/// only sure if Drive's version is older than the download, because a file
/// that changed on Drive after it was fetched looks the same from here, and
/// must not be replaced by the copy that was fetched.
fn made_here(size: u64, same_name: &[&Value], began: i64) -> bool {
    same_name.iter().all(|node| {
        let (claimed, _) = cli::node_claimed(node);
        claimed.is_some_and(|claimed| claimed != size) && cli::revision_time(node).is_some_and(|at| at < began - REVISION_SLACK_SECS)
    })
}

/// True if a folder holds nothing that is uploaded.
fn holds_nothing(dir: &Path) -> bool {
    fs::read_dir(dir).map(|mut inner| inner.all(|e| e.is_ok_and(|e| e.file_name() == ".directory"))).unwrap_or(false)
}

/// What is known about the time before each download of the round.
fn load_before(pair_state: &Path, round: &Round) -> Before {
    let earlier = round.earlier.iter().flat_map(|(top, windows)| windows.iter().map(move |window| (top, window)));
    round
        .downloaded
        .iter()
        .chain(earlier)
        .filter_map(|(top, &(from, _))| Some(((top.clone(), from), read_ids(&before_path(pair_state, top, from))?)))
        .collect()
}

/// A Drive folder that was in step with the local one (see [`Seen`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenItem {
    /// Drive's totals for it, read before it was last walked through, or
    /// after an upload into it that added exactly what was new.
    pub totals: Totals,
    /// When it was last walked through (Unix seconds).
    pub walked: i64,
    /// The local paths below it that are on Drive, as far as known
    /// ([`path_id`]s, sorted). If one of them is gone, Drive holds something
    /// the local folder lacks.
    #[serde(default)]
    pub paths: Vec<u64>,
}

/// What was in step with Drive when the last runs looked (`drive-seen.json`),
/// so that a run walks only through the Drive folders that may hold
/// something new. Drive keeps running totals for every folder (see
/// [`Totals`]); a folder whose totals are what they were, and from which
/// nothing was removed locally, has nothing to fetch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Seen {
    /// The exclude patterns this was learned with; it is void with others.
    pub exclude: Vec<String>,
    /// Totals of the whole Drive folder when everything in it was in step.
    pub root: Option<Totals>,
    /// The top-level Drive folders that were in step, by name.
    pub items: BTreeMap<String, SeenItem>,
    /// The top-level Drive files.
    pub files: BTreeSet<String>,
}

impl Seen {
    pub fn load(pair_state: &Path) -> Option<Seen> {
        fs::read_to_string(pair_state.join(SEEN_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok())
    }

    fn save(&self, pair_state: &Path) {
        if let Ok(text) = serde_json::to_string(self) {
            let _ = util::write_atomic(&pair_state.join(SEEN_FILE), text.as_bytes());
        }
    }
}

/// Makes the next run walk through every Drive folder of the pair again.
pub fn forget_seen(state_dir: &Path, pair_id: &str) {
    let pair_state = pair_state_dir(state_dir, pair_id);
    let _ = fs::remove_file(pair_state.join(SEEN_FILE));
    if pair_state.join(links::LINKS_FILE).exists() {
        links::ask_full_look(&pair_state);
    }
}

/// A short, lasting fingerprint of a path relative to the local folder.
fn path_id(rel: &Path) -> u64 {
    use sha1::{Digest, Sha1};
    use std::os::unix::ffi::OsStrExt;
    let digest = Sha1::digest(rel.as_os_str().as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first)
}

/// The files and folders below `dir` that are synced, as sorted [`path_id`]s
/// of their paths relative to `base`. With `until` (nanoseconds): only those
/// that have not changed since then.
fn ids_below(base: &Path, dir: &Path, filter: &Filter, until: Option<i128>) -> Vec<u64> {
    let mut ids = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let Ok(kind) = entry.file_type() else { continue };
            let synced = if kind.is_dir() { !filter.excluded(&name.to_string_lossy()) } else { kind.is_file() && filter.wanted(&name) };
            if !synced {
                continue;
            }
            let unchanged = until.is_none_or(|until| entry.metadata().is_ok_and(|md| PairRun::changed_at(&md) <= until));
            if unchanged {
                if let Ok(rel) = path.strip_prefix(base) {
                    ids.push(path_id(rel));
                }
            }
            if kind.is_dir() {
                stack.push(path);
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Every regular file below `dir`, whatever its name, as sorted [`path_id`]s
/// of the paths relative to `base`.
fn file_ids(base: &Path, dir: &Path) -> Vec<u64> {
    let mut ids = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                if let Ok(rel) = entry.path().strip_prefix(base) {
                    ids.push(path_id(rel));
                }
            }
        }
    }
    ids.sort_unstable();
    ids
}

/// What is staged below the top-level folder `top`: files and folders, as
/// paths relative to the staging folder (the same as relative to the local
/// folder). The upload sends exactly these.
fn staged_below(staging: &Path, top: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![staging.join(top)];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue }; // (a top-level file has nothing below it)
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(rel) = path.strip_prefix(staging) {
                found.push(rel.to_path_buf());
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                stack.push(path);
            }
        }
    }
    found
}

/// True if the sorted list `have` holds every id of `need`.
fn holds_all(have: &[u64], need: &[u64]) -> bool {
    need.iter().all(|id| have.binary_search(id).is_ok())
}

fn write_ids(path: &Path, ids: &[u64]) -> std::io::Result<()> {
    let bytes: Vec<u8> = ids.iter().flat_map(|id| id.to_be_bytes()).collect();
    util::write_atomic(path, &bytes)
}

fn read_ids(path: &Path) -> Option<HashSet<u64>> {
    let bytes = fs::read(path).ok()?;
    let (ids, rest) = bytes.as_chunks::<8>();
    rest.is_empty().then(|| ids.iter().map(|id| u64::from_be_bytes(*id)).collect())
}

/// What Drive holds in one folder, as far as the comparison found out.
enum Listing {
    /// Its entries by name.
    Found(HashMap<String, Vec<Value>>),
    /// Not on Drive: everything below it is new.
    Missing,
    /// Could not be listed: what is below it is sent (Drive skips what it can).
    Unknown,
}

impl Listing {
    fn found(nodes: Vec<Value>) -> Listing {
        let mut by_name: HashMap<String, Vec<Value>> = HashMap::new();
        for node in nodes {
            if let Some(name) = cli::node_name(&node) {
                by_name.entry(name).or_default().push(node);
            }
        }
        Listing::Found(by_name)
    }
}

fn folder_node<'a>(entries: &'a HashMap<String, Vec<Value>>, name: &str) -> Option<&'a Value> {
    entries.get(name)?.iter().find(|n| cli::node_type(n) == "folder")
}

fn has_folder(entries: &HashMap<String, Vec<Value>>, name: &str) -> bool {
    folder_node(entries, name).is_some()
}

/// Lists one Drive folder by its path, for the comparison with Drive.
fn list_folder(cli: &Cli, cancel: &Cancel, log: &(dyn Fn(&str) + Sync), path: &str, shown: &Path) -> CliResult<Listing> {
    if cancel.is_cancelled() {
        return Err(CliError::Cancelled);
    }
    match retry(cancel, || cli.list(path)) {
        Ok(nodes) => Ok(Listing::found(nodes)),
        Err(CliError::Failed(text)) if cli::is_not_found(&text) => Ok(Listing::Missing),
        Err(err @ (CliError::Cancelled | CliError::NotLoggedIn | CliError::Io(_) | CliError::NotFound)) => Err(err),
        Err(err) => {
            log(&format!(
                "  could not compare {} with Drive ({}); its files count as not on Drive yet",
                shown.display(),
                util::truncate(&err.to_string(), 200)
            ));
            Ok(Listing::Unknown)
        }
    }
}

/// Drive's totals for a folder; `None` when they could not be read (the
/// folder then counts as changed).
fn read_totals(cli: &Cli, cancel: &Cancel, path: &str) -> CliResult<Option<Totals>> {
    if cancel.is_cancelled() {
        return Err(CliError::Cancelled);
    }
    match retry(cancel, || cli.totals(path)) {
        Ok(totals) => Ok(Some(totals)),
        Err(err @ (CliError::Cancelled | CliError::NotLoggedIn | CliError::Io(_) | CliError::NotFound)) => Err(err),
        Err(_) => Ok(None),
    }
}

/// Which names are synced: a pair's exclude patterns, and the file names
/// that never go to Drive.
#[derive(Debug, Clone, Default)]
struct Filter {
    excludes: Vec<glob::Pattern>,
}

impl Filter {
    fn excluded(&self, name: &str) -> bool {
        self.excludes.iter().any(|p| p.matches(name))
    }

    /// A file name that is uploaded.
    fn wanted(&self, name: &OsStr) -> bool {
        use std::os::unix::ffi::OsStrExt;
        !skipped_name(name.as_bytes()) && !self.excluded(&name.to_string_lossy())
    }
}

/// The folders directly in `dir` that are synced, with their names, sorted.
/// (Names that are not UTF-8 are left to the upload pass.)
fn subfolders(dir: &Path, filter: &Filter) -> Vec<(PathBuf, String)> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(PathBuf, String)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            (!filter.excluded(&name)).then(|| (e.path(), name))
        })
        .collect();
    found.sort();
    found
}

fn rel_join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// One local folder to compare with its Drive counterpart.
struct CheckJob {
    dir: PathBuf,
    /// Its path relative to the local folder; empty for the folder itself.
    rel: String,
    /// The Drive folder's id, when its parent's listing told it.
    uid: Option<String>,
}

/// What comparing the files directly in one folder found.
struct FolderFiles {
    same: usize,
    /// The files (relative paths) that are missing on Drive or different.
    differs: Vec<String>,
    /// False if a file could not be looked up (its name is not UTF-8).
    complete: bool,
}

/// How comparing one folder went.
struct CheckDone {
    rel: String,
    /// Just before the folder was listed (nanoseconds): a file changed after
    /// this may differ from the listing.
    at: i64,
    /// `None` when the folder is not on Drive or could not be listed.
    files: Option<FolderFiles>,
    /// Folders below it that need no look any more: they are not on Drive.
    pruned: usize,
}

struct CheckQueue {
    /// The folders still to compare; the last one is taken next, so a folder
    /// is finished with everything below it before the next one is begun
    /// (and shows as synced that much earlier).
    jobs: Vec<CheckJob>,
    /// Folders being compared right now (they may add more).
    active: usize,
    stop: bool,
}

/// The folders at or below `dir` that still have to be compared with Drive,
/// nearest first: `dir` itself or, when it was compared earlier in this
/// round, the same for each folder in it.
fn jobs_at(round: &Round, filter: &Filter, dir: PathBuf, rel: String, uid: Option<String>) -> Vec<CheckJob> {
    if !round.checked.contains_key(&rel) {
        return vec![CheckJob { dir, rel, uid }];
    }
    subfolders(&dir, filter)
        .into_iter()
        .flat_map(|(path, name)| {
            let rel = rel_join(&rel, &name);
            jobs_at(round, filter, path, rel, None)
        })
        .collect()
}

/// How many folders at or below `dir` have not been compared with Drive yet.
fn unchecked_at(round: &Round, filter: &Filter, dir: &Path, rel: &str) -> usize {
    let below: usize = subfolders(dir, filter).iter().map(|(path, name)| unchecked_at(round, filter, path, &rel_join(rel, name))).sum();
    usize::from(!round.checked.contains_key(rel)) + below
}

/// What the threads that compare folders with Drive share.
struct CheckShared<'a> {
    cli: &'a Cli,
    cancel: &'a Cancel,
    log: &'a (dyn Fn(&str) + Sync),
    remote: &'a str,
    filter: &'a Filter,
    /// The round as it was when the comparison began.
    round: &'a Round,
    before: &'a Before,
}

impl CheckShared<'_> {
    /// Lists the Drive counterpart of a local folder: by its id when the
    /// parent's listing told it (one request, however deep the folder lies),
    /// else, or if that does not work, by its path.
    fn list(&self, job: &CheckJob) -> CliResult<Listing> {
        if self.cancel.is_cancelled() {
            return Err(CliError::Cancelled);
        }
        if let Some(uid) = &job.uid {
            match retry(self.cancel, || self.cli.list(&cli::uid_path(uid))) {
                Ok(nodes) => return Ok(Listing::found(nodes)),
                Err(err @ (CliError::Cancelled | CliError::NotLoggedIn | CliError::Io(_) | CliError::NotFound)) => return Err(err),
                // not reachable by its id (only the path says for sure that
                // a folder is not on Drive)
                Err(_) => {}
            }
        }
        let rel = Path::new(&job.rel);
        list_folder(self.cli, self.cancel, self.log, &cli::remote_path(self.remote, rel), rel)
    }

    /// Whether the folder `name` in the job's folder is compared as well. In
    /// the synced folder itself: the top-level items that are synced and
    /// were not uploaded in this round.
    fn goes_down(&self, job: &CheckJob, name: &str) -> bool {
        if job.rel.is_empty() {
            self.filter.wanted(OsStr::new(name)) && !self.round.uploaded.contains_key(name)
        } else {
            !self.filter.excluded(name)
        }
    }

    /// The folders in the job's folder that are compared as well, with their
    /// relative paths.
    fn below(&self, job: &CheckJob) -> Vec<(PathBuf, String)> {
        subfolders(&job.dir, self.filter)
            .into_iter()
            .filter(|(_, name)| self.goes_down(job, name))
            .map(|(path, name)| (path, rel_join(&job.rel, &name)))
            .collect()
    }

    /// Compares the files directly in one local folder with Drive (name,
    /// size, and SHA-1 when Drive states one), and names the folders below
    /// it that are compared next.
    fn check(&self, job: CheckJob) -> CliResult<(CheckDone, Vec<CheckJob>)> {
        // before listing: a file changed after this may differ from the listing
        let at = util::nanos(std::time::SystemTime::now()).clamp(0, i64::MAX as i128) as i64;
        let listing = self.list(&job)?;
        let mut next = Vec::new();
        let mut done = CheckDone { rel: job.rel.clone(), at, files: None, pruned: 0 };
        let entries = match listing {
            Listing::Found(entries) => entries,
            Listing::Missing => {
                // nothing below it is on Drive either: no need to ask
                done.pruned = self.below(&job).iter().map(|(path, rel)| unchecked_at(self.round, self.filter, path, rel)).sum();
                return Ok((done, next));
            }
            Listing::Unknown => {
                for (path, rel) in self.below(&job) {
                    next.extend(jobs_at(self.round, self.filter, path, rel, None));
                }
                return Ok((done, next));
            }
        };
        let Ok(local_entries) = fs::read_dir(&job.dir) else { return Ok((done, next)) };
        let top = job.rel.split('/').next().unwrap_or_default();
        let mut files = FolderFiles { same: 0, differs: Vec::new(), complete: true };
        for entry in local_entries.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let Ok(md) = path.symlink_metadata() else { continue };
            if md.is_dir() {
                let Some(name) = name.to_str().filter(|n| self.goes_down(&job, n)) else { continue };
                let rel = rel_join(&job.rel, name);
                match folder_node(&entries, name) {
                    Some(node) => next.extend(jobs_at(self.round, self.filter, path, rel, cli::node_uid(node).map(str::to_string))),
                    // not on Drive: nothing below it is listed
                    None => done.pruned += unchecked_at(self.round, self.filter, &path, &rel),
                }
                continue;
            }
            if !md.is_file() || !self.filter.wanted(&name) {
                continue;
            }
            let Some(name) = name.to_str() else {
                files.complete = false; // its listing name would be a guess
                continue;
            };
            let file_top = if job.rel.is_empty() { name } else { top };
            let rel = rel_join(&job.rel, name);
            if self.round.came_from_drive(self.before, file_top, Path::new(&rel), PairRun::changed_at(&md)) {
                files.same += 1; // written by this round's download
                continue;
            }
            let candidates: Vec<&Value> =
                entries.get(name).map(|nodes| nodes.iter().filter(|n| cli::node_type(n) == "file").collect()).unwrap_or_default();
            if !candidates.is_empty() && matches_any(&path, &candidates).unwrap_or(false) {
                files.same += 1;
            } else {
                files.differs.push(rel);
            }
        }
        done.files = Some(files);
        Ok((done, next))
    }
}

/// Runs `work` on every item, on up to `workers` threads at a time, and
/// hands each result to `each` on the calling thread as it comes in. Once
/// `each` has returned false, no further item is started and later results
/// are dropped.
fn in_parallel<T: Send, R: Send>(items: Vec<T>, workers: usize, work: impl Fn(T) -> R + Sync, mut each: impl FnMut(R) -> bool) {
    let workers = workers.clamp(1, items.len().max(1));
    let queue = Mutex::new(items.into_iter());
    let stop = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<R>();
    thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let (queue, stop, work) = (&queue, &stop, &work);
            scope.spawn(move || loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let item = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some(item) = item else { break };
                if tx.send(work(item)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for result in rx {
            if !stop.load(Ordering::SeqCst) && !each(result) {
                stop.store(true, Ordering::SeqCst);
            }
        }
    });
}

/// Everything about one synced folder during a run.
struct PairRun<'a> {
    engine: &'a Engine<'a>,
    id: String,
    local: PathBuf,
    remote: String,
    direction: crate::config::Direction,
    state: PathBuf,
    filter: Filter,
    /// The pair's exclude patterns, as written in the settings.
    exclude: Vec<String>,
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
    /// What this run's uploads that went well sent, by top-level item.
    sent: BTreeMap<String, Sent>,
    /// What was there before each download of this round.
    before: Before,
    /// The top-level folders in which this run found files the person made
    /// while they were downloaded.
    own_found: BTreeSet<String>,
    /// What the pass for renames, moves and deletions keeps for the run.
    changes: changes::Changes,
}

/// What one upload sent below a top-level item.
struct Sent {
    /// The files and folders that were staged, as sorted [`path_id`]s.
    ids: Vec<u64>,
    /// How many of them were not on Drive before, if that could be told
    /// (see [`PairRun::count_new`]).
    added: Option<u64>,
}

/// The most Drive folders [`PairRun::count_new`] lists for one upload.
const NEW_LISTINGS_MAX: usize = 64;

/// What a comparison with Drive found so far.
#[derive(Default)]
struct Tally {
    /// Local folders that are on Drive and were compared.
    folders: usize,
    same: usize,
    differ: usize,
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

    /// Records the run's state for this folder and shows what that means
    /// for the folders in the file manager.
    fn set_status(&self, state: State) {
        desktop::write_state(&self.state, &self.local, state);
        self.engine.shower().show();
    }

    fn excluded(&self, name: &str) -> bool {
        self.filter.excluded(name)
    }

    /// A file name that is uploaded.
    fn wanted(&self, name: &OsStr) -> bool {
        self.filter.wanted(name)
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
            .map(|(path, size, time)| recent::Item { remote: self.remote_of(&path), path, uploaded: false, size, time, ..Default::default() })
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
                Some(recent::Item { path: path.clone(), remote: self.remote_of(path), uploaded: true, size: md.len(), time: now, ..Default::default() })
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
        if self.engine.dry_run {
            return; // (nothing is written)
        }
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

    /// The top-level items of the Drive folder that should exist locally:
    /// their names, and whether each is a folder.
    fn list_remote_top(&mut self) -> CliResult<Vec<(String, bool)>> {
        let nodes = retry(self.engine.cancel, || self.engine.cli.list(&self.remote))?;
        let mut items = Vec::new();
        for node in &nodes {
            match cli::node_name(node) {
                Some(name) if self.excluded(&name) => {}
                Some(name) => items.push((name, cli::node_type(node) == "folder")),
                None => {
                    let uid = node.get("uid").and_then(Value::as_str).unwrap_or("?");
                    self.log(&format!("  skipping remote item with undecryptable name ({}…)", util::truncate(uid, 16)));
                }
            }
        }
        Ok(items)
    }

    /// Regular files below `scope` that an interrupted download may have
    /// left incomplete, by folder: changed at or after `since`, and not there
    /// before the downloads began (`before`; a download never touches a file
    /// that exists, so a file someone edited meanwhile is not one of them).
    /// When that is not known, the files changed up to `until` count.
    fn suspects(&self, scope: &Path, since: i64, until: i64, before: Option<&HashSet<u64>>) -> BTreeMap<PathBuf, Vec<PathBuf>> {
        let mut found: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        let mut stack = vec![scope.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            if md.is_dir() {
                if let Ok(entries) = fs::read_dir(&path) {
                    stack.extend(entries.flatten().map(|e| e.path()));
                }
            } else if md.is_file() && md.mtime() >= since && path.file_name().is_some_and(|n| self.wanted(n)) {
                let written_by_it = match before {
                    Some(before) => path.strip_prefix(&self.local).is_ok_and(|rel| !before.contains(&path_id(rel))),
                    None => md.mtime() <= until,
                };
                if let Some(parent) = path.parent().filter(|_| written_by_it) {
                    found.entry(parent.to_path_buf()).or_default().push(path);
                }
            }
        }
        found
    }

    /// After an unclean download: sets aside the local files below `scope`
    /// that it may have left incomplete (see [`Self::suspects`]) and that do
    /// not match their copy on Drive. Several folders are looked up at a
    /// time. Returns false if a check could not be completed (then nothing
    /// may be uploaded).
    fn verify_suspects(&mut self, scope: &Path, since: i64, until: i64, before: Option<&HashSet<u64>>) -> CliResult<bool> {
        /// How the files of one folder compare with Drive.
        enum Verdict {
            /// The files that differ, and those that could not be read (with why).
            Compared(Vec<PathBuf>, Vec<(PathBuf, String)>),
            /// The folder could not be listed.
            Unknown(String),
            Fatal(CliError),
        }
        let suspects = self.suspects(scope, since, until, before);
        let count: usize = suspects.values().map(Vec::len).sum();
        self.log(&format!("verifying {count} recently written file(s) after an interrupted download"));
        let engine = self.engine;
        let (local, remote) = (self.local.clone(), self.remote.clone());
        let work = |(dir, files): (PathBuf, Vec<PathBuf>)| -> (PathBuf, Verdict) {
            if engine.cancel.is_cancelled() {
                return (dir, Verdict::Fatal(CliError::Cancelled));
            }
            let path = cli::remote_path(&remote, dir.strip_prefix(&local).unwrap_or(Path::new("")));
            let nodes = match retry(engine.cancel, || engine.cli.list(&path)) {
                Ok(nodes) => nodes,
                Err(CliError::Failed(text)) if cli::is_not_found(&text) => return (dir, Verdict::Compared(Vec::new(), Vec::new())), // local-only folder
                Err(err @ (CliError::Cancelled | CliError::NotLoggedIn)) => return (dir, Verdict::Fatal(err)),
                Err(err) => return (dir, Verdict::Unknown(util::truncate(&err.to_string(), 200))),
            };
            let mut by_name: HashMap<String, Vec<&Value>> = HashMap::new();
            for node in nodes.iter().filter(|n| cli::node_type(n) == "file") {
                if let Some(name) = cli::node_name(node) {
                    by_name.entry(name).or_default().push(node);
                }
            }
            let (mut differ, mut unreadable) = (Vec::new(), Vec::new());
            for file in files {
                let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let Some(candidates) = by_name.get(&name) else { continue }; // local-only file
                match matches_any(&file, candidates) {
                    Ok(true) => {}
                    Ok(false) => differ.push(file),
                    Err(err) => unreadable.push((file, err.to_string())),
                }
            }
            (dir, Verdict::Compared(differ, unreadable))
        };
        let (mut complete, mut fatal) = (true, None);
        in_parallel(suspects.into_iter().collect(), engine.parallel, work, |(dir, verdict)| {
            let rel = dir.strip_prefix(&self.local).unwrap_or(&dir).display().to_string();
            self.write_progress("verify", &rel, None);
            match verdict {
                Verdict::Compared(differ, unreadable) => {
                    for file in differ {
                        self.set_aside(&file);
                    }
                    for (file, why) in unreadable {
                        self.log(&format!("  could not read {}: {why}", file.display()));
                        complete = false;
                    }
                }
                Verdict::Unknown(why) => {
                    self.log(&format!("  could not check {rel}: {why}"));
                    complete = false;
                }
                Verdict::Fatal(err) => {
                    fatal = Some(err);
                    return false;
                }
            }
            true
        });
        match fatal {
            Some(err) => Err(err),
            None => Ok(complete),
        }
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
        let before_file = self.state.join(BEFORE_FILE);
        let Some(heartbeat) = util::mtime_secs(&marker) else {
            let _ = fs::remove_file(&before_file);
            return Ok(true);
        };
        let pending: Vec<Pending> =
            fs::read_to_string(&marker).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let before = read_ids(&before_file);
        // without the list of what was there before: the download cannot have
        // written anything long after its last sign of life
        let until = heartbeat + HEARTBEAT.as_secs() as i64 + SUSPECT_WINDOW;
        let local = self.local.clone();
        // the run was killed: whatever was being written then is suspect
        let mut complete = self.verify_suspects(&local, heartbeat - SUSPECT_WINDOW, until, before.as_ref())?;
        // items that failed while the run kept going: everything they wrote
        for item in &pending {
            complete &= self.verify_suspects(&local.join(&item.name), item.since, until, before.as_ref())?;
        }
        if complete {
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_file(&before_file);
        }
        Ok(complete)
    }

    /// Drive's totals for some top-level folders, read several at a time.
    fn totals_of(&mut self, names: &[String]) -> CliResult<HashMap<String, Option<Totals>>> {
        let engine = self.engine;
        let remote = self.remote.clone();
        let work = |name: String| {
            let totals = read_totals(engine.cli, engine.cancel, &cli::join_path(&remote, &name));
            (name, totals)
        };
        let (mut found, mut fatal) = (HashMap::new(), None);
        in_parallel(names.to_vec(), engine.parallel, work, |(name, totals)| match totals {
            Ok(totals) => {
                found.insert(name, totals);
                true
            }
            Err(err) => {
                fatal = Some(err);
                false
            }
        });
        match fatal {
            Some(err) => Err(err),
            None => Ok(found),
        }
    }

    /// The synced paths below the top-level item `name`, as [`path_id`]s.
    fn ids_of(&self, name: &str) -> Vec<u64> {
        ids_below(&self.local, &self.local.join(name), &self.filter, None)
    }

    /// What earlier runs found to be in step with Drive (nothing, if it was
    /// learned with other exclude patterns).
    fn load_seen(&self) -> Seen {
        Seen::load(&self.state)
            .filter(|seen| seen.exclude == self.exclude)
            .unwrap_or_else(|| Seen { exclude: self.exclude.clone(), ..Seen::default() })
    }

    /// Whether a Drive folder that was in step still is, as far as the local
    /// side tells: it was walked through not long ago, and nothing that is on
    /// Drive has gone from the local folder since (Drive would bring it back).
    fn kept(&self, name: &str, item: &SeenItem, now: i64) -> bool {
        (0..=FULL_WALK_SECS).contains(&(now - item.walked))
            && fs::symlink_metadata(self.local.join(name)).is_ok_and(|m| m.is_dir())
            && holds_all(&self.ids_of(name), &item.paths)
    }

    /// Fetches what Drive has and the local folder lacks. A Drive folder is
    /// walked through only if it may hold something new: its totals changed,
    /// something of it is gone locally, or the last walk is a day old.
    /// Returns true if the local folder is known to be free of partial files.
    fn download_pass(&mut self) -> CliResult<bool> {
        if !self.resolve_marker()? {
            return Ok(false);
        }
        let now = now_secs();
        let mut seen = self.load_seen();
        let local = self.local.clone();
        let here = move |name: &String| fs::symlink_metadata(local.join(name)).is_ok();
        let item = self.local.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.publish_progress("check", &item, LOOKING_FOR_CHANGES.to_string(), None);
        // the whole folder's totals, before anything below it is looked at
        let root = read_totals(self.engine.cli, self.engine.cancel, &self.remote)?;
        if root.is_some() && root == seen.root && seen.files.iter().all(&here) && seen.items.iter().all(|(name, item)| self.kept(name, item, now)) {
            self.log("download: nothing new on Drive since the last sync");
            return Ok(true);
        }
        let nodes = self.list_remote_top()?;
        let folders: Vec<String> = nodes.iter().filter(|(_, folder)| *folder).map(|(name, _)| name.clone()).collect();
        seen.items.retain(|name, _| folders.contains(name));
        seen.files = nodes.iter().filter(|(_, folder)| !folder).map(|(name, _)| name.clone()).collect();
        if nodes.is_empty() {
            self.log("remote folder is empty, nothing to download");
            seen.root = root;
            seen.save(&self.state);
            return Ok(true);
        }
        let totals = self.totals_of(&folders)?;
        let read = |name: &String| totals.get(name).copied().flatten();
        // The whole folder's totals stand for everything in it only if every
        // folder in it was looked at in this run and is in step.
        let all_in_step = |seen: &Seen| folders.iter().all(|name| seen.items.get(name).is_some_and(|item| Some(item.totals) == read(name)));
        // what has to be fetched or walked through
        let mut todo: Vec<(String, bool)> = Vec::new();
        let mut earlier = 0;
        for (name, folder) in &nodes {
            if self.round.downloaded.contains_key(name) {
                earlier += 1;
                continue;
            }
            let in_step = match (*folder, seen.items.get(name), read(name)) {
                (true, Some(item), Some(now_totals)) => item.totals == now_totals && self.kept(name, item, now),
                (true, _, _) => false,
                (false, _, _) => here(name),
            };
            if !in_step {
                todo.push((name.clone(), *folder));
            }
        }
        if todo.is_empty() {
            self.log("download: nothing new on Drive since the last sync");
            seen.root = root.filter(|_| all_in_step(&seen));
            seen.save(&self.state);
            return Ok(true);
        }
        let marker = self.marker();
        // a download never touches a file that exists: only what is not here
        // now can be left incomplete by it
        let before_file = self.state.join(BEFORE_FILE);
        let _ = write_ids(&before_file, &file_ids(&self.local, &self.local));
        util::touch(&marker).map_err(|e| CliError::Io(format!("cannot write {}: {e}", marker.display())))?;
        let _ = fs::remove_file(self.state.join("last-download.log"));
        self.log(&format!("download: {} -> {}", self.remote, self.local.display()));
        let unchanged = nodes.len() - todo.len() - earlier;
        if unchanged > 0 {
            self.log(&format!("  {unchanged} of {} item(s) on Drive hold nothing new and are skipped", nodes.len()));
        }

        // heartbeat: keeps the marker's date close to "now" while downloading
        let (stop, stopped) = mpsc::channel::<()>();
        let heartbeat = {
            let (marker, state, local, shower) = (marker.clone(), self.state.clone(), self.local.clone(), self.engine.shower());
            thread::spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(HEARTBEAT) {
                    let _ = util::touch(&marker);
                    shower.syncing(&state, &local);
                }
            })
        };

        let mut failed: Vec<Pending> = Vec::new();
        let mut fatal: Option<CliError> = None;
        // Drive could not be asked what a download wrote (the download went well)
        let mut unsorted: Option<CliError> = None;
        if earlier > 0 {
            self.log(&format!("  going on with this sync round: {earlier} of {} item(s) already downloaded", nodes.len()));
        }
        let clamp = |n: i128| n.clamp(0, i64::MAX as i128) as i64;
        let _ = fs::create_dir_all(self.state.join(BEFORE_DIR));
        for (name, folder) in &todo {
            let since = now_secs() - 2;
            let started = util::nanos(std::time::SystemTime::now());
            let before_walk = folder.then(|| self.ids_of(name));
            // the files that are here now are not written by this download
            let there = file_ids(&self.local, &self.local.join(name));
            let list = before_path(&self.state, name, clamp(started));
            if let Err(e) = write_ids(&list, &there) {
                fatal = Some(CliError::Io(format!("cannot write {}: {e}", list.display())));
                break;
            }
            let there: HashSet<u64> = there.into_iter().collect();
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
                    self.round.downloaded.insert(name.clone(), (clamp(started), clamp(done)));
                    self.before.insert((name.clone(), clamp(started)), there);
                    self.save_round();
                    // what the person made in it meanwhile is not Drive's (what
                    // cannot be asked now is asked again before the uploads)
                    if self.direction.uploads() {
                        if let Err(err) = self.sort_out_downloads(Some(name)) {
                            unsorted = Some(err);
                            break;
                        }
                    }
                    if let Some(before_walk) = before_walk {
                        match read(name) {
                            Some(totals) => {
                                // on Drive for sure: what was in step and is
                                // still here, and what this walk fetched
                                let known = seen.items.get(name).map(|item| item.paths.clone()).unwrap_or_default();
                                let own = self.differing_ids(name);
                                let paths = self
                                    .ids_of(name)
                                    .into_iter()
                                    .filter(|id| known.binary_search(id).is_ok() || (before_walk.binary_search(id).is_err() && !own.contains(id)))
                                    .collect();
                                seen.items.insert(name.clone(), SeenItem { totals, walked: now_secs(), paths });
                            }
                            None => {
                                seen.items.remove(name);
                            }
                        }
                        seen.root = None;
                        seen.save(&self.state);
                    }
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

        if fatal.is_none() && !failed.is_empty() {
            fatal = unsorted.take();
        }
        if let Some(err) = fatal {
            // like a killed run: the marker stays and the next run verifies
            let _ = write_pending(&marker, &failed);
            return Err(err);
        }
        if failed.is_empty() {
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_file(&before_file);
            seen.root = root.filter(|_| all_in_step(&seen));
            seen.save(&self.state);
            return match unsorted {
                Some(err) => Err(err),
                None => Ok(true),
            };
        }
        self.log("download did not finish cleanly; checking the files it wrote, and retrying next run");
        let _ = write_pending(&marker, &failed);
        let local = self.local.clone();
        let before = read_ids(&before_file);
        let mut complete = !self.outcome.auth_expired;
        if complete {
            for item in &failed {
                complete &= self.verify_suspects(&local.join(&item.name), item.since, i64::MAX, before.as_ref())?;
            }
        }
        if complete {
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_file(&before_file);
        }
        Ok(false)
    }

    /// The paths below the top-level item `top` that this round found to be
    /// missing on Drive or different there, as [`path_id`]s.
    fn differing_ids(&self, top: &str) -> HashSet<u64> {
        self.round.differs.iter().map(Path::new).filter(|rel| rel.starts_with(top)).map(path_id).collect()
    }

    /// Tells what this round's downloads wrote from what the person made in
    /// the same folders meanwhile (see [`Self::sort_out`]): for the downloads
    /// of `only`, or for all that are not sorted out yet. Returns false if
    /// Drive could not be asked about everything. Nothing may be uploaded
    /// then: what is not sorted out counts as downloaded, and the time up to
    /// which everything is on Drive must not move past it.
    fn sort_out_downloads(&mut self, only: Option<&str>) -> CliResult<bool> {
        let earlier = self.round.earlier.iter().flat_map(|(top, windows)| windows.iter().map(move |window| (top, window)));
        let todo: Vec<(String, i64, i64)> = self
            .round
            .downloaded
            .iter()
            .chain(earlier)
            .filter(|(top, _)| only.is_none_or(|only| only == top.as_str()))
            .map(|(top, &(from, to))| (top.clone(), from, to))
            .filter(|(top, from, _)| self.before.contains_key(&(top.clone(), *from)) && !sorted_mark(&self.state, top, *from).exists())
            .collect();
        let mut complete = true;
        for (top, from, to) in todo {
            complete &= self.sort_out(&top, from, to)?;
        }
        Ok(complete)
    }

    /// After a download of the top-level folder `top` (from `from` to `to`,
    /// nanoseconds): what appeared in it in that time came from Drive,
    /// unless the person made it. Each such file is looked up on Drive, with
    /// one listing for each folder that holds some, several at a time (see
    /// [`made_here`]); an empty folder is the person's if Drive has none of
    /// its name. What is the person's is noted in the round as not on Drive,
    /// and the upload pass sends it. Returns false if a folder could not be
    /// listed: the download then stays unsorted, for the next try.
    fn sort_out(&mut self, top: &str, from: i64, to: i64) -> CliResult<bool> {
        enum Verdict {
            /// The files and folders the person made.
            Own(Vec<PathBuf>),
            Unknown(String),
            Fatal(CliError),
        }
        let Some(there) = self.before.get(&(top.to_string(), from)) else { return Ok(true) };
        let window = from as i128..=to as i128;
        // what appeared in that time, by folder (with: is it a folder)
        let mut new: BTreeMap<PathBuf, Vec<(PathBuf, bool)>> = BTreeMap::new();
        let mut stack = vec![self.local.join(top)];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let (path, name) = (entry.path(), entry.file_name());
                let Ok(md) = fs::symlink_metadata(&path) else { continue };
                let Ok(rel) = path.strip_prefix(&self.local).map(Path::to_path_buf) else { continue };
                let appeared = window.contains(&Self::changed_at(&md)) && !rel.to_str().is_some_and(|rel| self.round.differs.contains(rel));
                if md.is_dir() {
                    if self.excluded(&name.to_string_lossy()) {
                        continue;
                    }
                    if appeared && holds_nothing(&path) {
                        new.entry(dir.clone()).or_default().push((path.clone(), true));
                    }
                    stack.push(path);
                } else if md.is_file() && appeared && self.wanted(&name) && !there.contains(&path_id(&rel)) {
                    new.entry(dir.clone()).or_default().push((path, false));
                }
            }
        }
        let (mut complete, mut own) = (true, Vec::new());
        if !new.is_empty() {
            self.publish_progress("check", top, "checking what was downloaded".to_string(), None);
            let engine = self.engine;
            let (local, remote) = (self.local.clone(), self.remote.clone());
            let began = from.div_euclid(1_000_000_000);
            let work = |(dir, entries): (PathBuf, Vec<(PathBuf, bool)>)| -> (PathBuf, Verdict) {
                if engine.cancel.is_cancelled() {
                    return (dir, Verdict::Fatal(CliError::Cancelled));
                }
                let path = cli::remote_path(&remote, dir.strip_prefix(&local).unwrap_or(Path::new("")));
                let nodes = match retry(engine.cancel, || engine.cli.list(&path)) {
                    Ok(nodes) => nodes,
                    // the folder is not on Drive: the person made it, and what is in it
                    Err(CliError::Failed(text)) if cli::is_not_found(&text) => Vec::new(),
                    Err(err @ (CliError::Cancelled | CliError::NotLoggedIn | CliError::Io(_) | CliError::NotFound)) => {
                        return (dir, Verdict::Fatal(err));
                    }
                    Err(err) => return (dir, Verdict::Unknown(util::truncate(&err.to_string(), 200))),
                };
                // Drive's files and folders in it, by name
                let mut by_name: HashMap<(bool, String), Vec<&Value>> = HashMap::new();
                for node in &nodes {
                    let folder = match cli::node_type(node) {
                        "folder" => true,
                        "file" => false,
                        _ => continue,
                    };
                    if let Some(name) = cli::node_name(node) {
                        by_name.entry((folder, name)).or_default().push(node);
                    }
                }
                let mut made = Vec::new();
                for (path, folder) in entries {
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let same_name = by_name.get(&(folder, name)).map(Vec::as_slice).unwrap_or_default();
                    let own = match folder {
                        true => same_name.is_empty(),
                        // (a file that is gone again or cannot be read: nothing to send)
                        false => fs::metadata(&path).is_ok_and(|md| made_here(md.len(), same_name, began)),
                    };
                    if own {
                        made.push(path);
                    }
                }
                (dir, Verdict::Own(made))
            };
            let mut fatal = None;
            in_parallel(new.into_iter().collect(), engine.parallel, work, |(dir, verdict)| match verdict {
                Verdict::Own(made) => {
                    own.extend(made);
                    true
                }
                Verdict::Unknown(why) => {
                    let rel = dir.strip_prefix(&self.local).unwrap_or(&dir).display().to_string();
                    self.log(&format!("  could not ask Drive what is in {rel}: {why}"));
                    complete = false;
                    true
                }
                Verdict::Fatal(err) => {
                    fatal = Some(err);
                    false
                }
            });
            if let Some(err) = fatal {
                return Err(err);
            }
        }
        if !own.is_empty() {
            self.log(&format!("  {top}: {} new item(s) here did not come from Drive; they are sent there", own.len()));
            for path in &own {
                if let Some(rel) = path.strip_prefix(&self.local).ok().and_then(Path::to_str) {
                    self.round.differs.insert(rel.to_string());
                }
                self.fetched.remove(path); // (listed as a download a moment ago)
            }
            self.own_found.insert(top.to_string());
        }
        if complete {
            let _ = util::touch(&sorted_mark(&self.state, top, from));
        }
        self.save_round();
        Ok(complete)
    }

    /// What the person made is not on Drive yet, whatever the walk through
    /// its folder noted.
    fn forget_own_paths(&mut self) {
        let tops = std::mem::take(&mut self.own_found);
        if tops.is_empty() {
            return;
        }
        let mut seen = self.load_seen();
        for top in &tops {
            let own = self.differing_ids(top);
            if let Some(item) = seen.items.get_mut(top) {
                item.paths.retain(|id| !own.contains(id));
            }
        }
        seen.save(&self.state);
    }

    /// After the uploads: notes what is in step with Drive now, so the next
    /// run need not walk through a Drive folder only because of what this
    /// run sent there. A folder's new totals are taken over only if Drive
    /// counts exactly as many more items in it as the upload added (see
    /// [`Self::count_new`]). Anything else means that someone else changed
    /// the folder too, or that it cannot be told: the next run walks through
    /// it. `clean`: nothing local is left to send.
    fn remember_in_step(&mut self, clean: bool) {
        let mut seen = self.load_seen();
        let sent = std::mem::take(&mut self.sent);
        if seen.items.is_empty() {
            return;
        }
        let provable: Vec<String> =
            sent.iter().filter(|(top, sent)| sent.added.is_some() && seen.items.contains_key(*top)).map(|(top, _)| top.clone()).collect();
        // (totals that cannot be read prove nothing)
        let totals = if provable.is_empty() { HashMap::new() } else { self.totals_of(&provable).unwrap_or_default() };
        for (top, sent) in &sent {
            let Some(item) = seen.items.get_mut(top) else { continue };
            match (totals.get(top).copied().flatten(), sent.added) {
                (Some(now), Some(added)) if now.items == item.totals.items + added => item.totals = now,
                (now, added) => {
                    let why = match (now, added) {
                        (Some(now), Some(added)) => format!("Drive counts {} item(s) where {} were expected", now.items, item.totals.items + added),
                        _ => "what the upload added could not be told".to_string(),
                    };
                    self.log(&format!("  {top}: {why}; the next sync looks through it on Drive"));
                    seen.items.remove(top);
                }
            }
        }
        if !sent.is_empty() {
            seen.root = None; // this run changed it: the next one asks folder by folder
        }
        // What is on Drive for sure now: what was sent and, below a folder
        // with nothing left to send, everything that was there when this run
        // looked at the local folder.
        let scan = self.scan_time.map(util::nanos);
        let names: Vec<String> = seen.items.keys().cloned().collect();
        for name in names {
            let mut paths = sent.get(&name).map(|sent| sent.ids.clone()).unwrap_or_default();
            if clean || sent.contains_key(&name) {
                paths.extend(ids_below(&self.local, &self.local.join(&name), &self.filter, scan));
            }
            if let Some(item) = seen.items.get_mut(&name) {
                paths.extend(&item.paths);
                paths.sort_unstable();
                paths.dedup();
                item.paths = paths;
            }
        }
        seen.save(&self.state);
    }

    /// How many of the staged files and folders (below one top-level folder,
    /// as paths relative to the local folder) are not on Drive yet: the
    /// upload adds exactly that many items there. `known`: the paths known
    /// to be on Drive. The others are looked up, with one listing for each
    /// Drive folder that holds some of them: a path counts as new only if
    /// the listing of its folder does not have it, or if its folder is new.
    /// `None` if that cannot be told, or would take too many listings.
    fn count_new(&self, staged: &[PathBuf], known: &[u64]) -> Option<u64> {
        // the paths to look up, by depth and folder
        let mut unknown: BTreeMap<(usize, PathBuf), Vec<String>> = BTreeMap::new();
        for rel in staged.iter().filter(|rel| known.binary_search(&path_id(rel)).is_err()) {
            let (folder, name) = (rel.parent()?, rel.file_name()?.to_str()?);
            unknown.entry((folder.components().count(), folder.to_path_buf())).or_default().push(name.to_string());
        }
        let engine = self.engine;
        let remote = self.remote.clone();
        let list = |(folder, names): (PathBuf, Vec<String>)| {
            let listed = match engine.cancel.is_cancelled() {
                true => None,
                false => retry(engine.cancel, || engine.cli.list(&cli::remote_path(&remote, &folder))).ok(),
            };
            (folder, names, listed)
        };
        let (mut new, mut new_paths, mut asked) = (0u64, HashSet::new(), 0usize);
        let depths: BTreeSet<usize> = unknown.keys().map(|(depth, _)| *depth).collect();
        for depth in depths {
            let mut ask = Vec::new();
            for ((_, folder), names) in unknown.iter().filter(|((at, _), _)| *at == depth) {
                if new_paths.contains(folder) {
                    // in a folder that is new: new as well
                    new += names.len() as u64;
                    new_paths.extend(names.iter().map(|name| folder.join(name)));
                } else {
                    ask.push((folder.clone(), names.clone()));
                }
            }
            asked += ask.len();
            if asked > NEW_LISTINGS_MAX {
                return None;
            }
            let mut told = true;
            in_parallel(ask, engine.parallel, list, |(folder, names, listed)| {
                // (an item whose name cannot be read could be one of these)
                let Some(nodes) = listed.filter(|nodes| nodes.iter().all(|node| cli::node_name(node).is_some())) else {
                    told = false;
                    return false;
                };
                let there: HashSet<String> = nodes.iter().filter_map(cli::node_name).collect();
                for name in names.into_iter().filter(|name| !there.contains(name)) {
                    new += 1;
                    new_paths.insert(folder.join(name));
                }
                true
            });
            if !told {
                return None;
            }
        }
        Some(new)
    }

    /// Files and empty folders created or changed since `stamp`, in nanoseconds
    /// (`None` = everything), or since their top-level item was uploaded in
    /// this round, whichever is later.
    fn changed_since(&self, stamp: Option<i128>) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let changed = |path: &Path, md: &fs::Metadata| {
            let at = Self::changed_at(md);
            let top = self.top_of(path);
            let top = top.as_deref().unwrap_or_default();
            let rel = path.strip_prefix(&self.local).unwrap_or(path);
            if self.round.came_from_drive(&self.before, top, rel, at) {
                return false; // written by this round's download of it
            }
            // (where the items are remembered one by one, that tells what is on Drive)
            if let Some(send) = self.link_says(rel, md) {
                return send;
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
                    if holds_nothing(&path) && changed(&path, &md) {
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
        // the Drive folders that are in step: what an upload adds to one is counted
        let in_step = (self.direction.downloads() && !self.linked()).then(|| self.load_seen());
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
            self.note_sending(&files);
            let result = match self.stage(&staging, &files, &dirs) {
                Ok(staged) => {
                    let below = staged_below(&staging, &top);
                    let added = match in_step.as_ref().and_then(|seen| seen.items.get(&top)) {
                        Some(item) if staged => self.count_new(&below, &item.paths),
                        _ => None,
                    };
                    let mut ids: Vec<u64> = below.iter().map(|rel| path_id(rel)).collect();
                    ids.sort_unstable();
                    self.send_staged(&staging, &files, staged).map(|sent| (sent, Sent { ids, added }))
                }
                Err(err) => Err(err),
            };
            let _ = fs::remove_dir_all(&staging);
            match result? {
                (true, sent) => {
                    self.outcome.uploaded += files.len() as u32;
                    self.sent.insert(top, sent);
                    self.linked_sent(&files, &dirs);
                }
                (false, _) => clean = false,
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
        let shown = dir.strip_prefix(&self.local).unwrap_or(dir);
        list_folder(self.engine.cli, self.engine.cancel, self.engine.log, &self.remote_of(dir), shown)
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
    /// folders with Drive (name, size and SHA-1), several at a time, so what
    /// is already there shows as synced right away instead of only after
    /// every download, and the upload pass does not compare it again. Folders
    /// compared earlier in this round and top-level items uploaded in it are
    /// skipped; so is everything below a folder that is not on Drive.
    fn check_pass(&mut self) -> CliResult<()> {
        let tops = self.local_tops();
        if tops.is_empty() {
            return Ok(());
        }
        let folder = self.local.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // The synced folder itself comes first (the files at its top): its
        // listing tells which top-level folders are on Drive. If it was
        // compared earlier in this round, the top-level folders start.
        let top_done = self.round.checked.contains_key(ROOT_KEY);
        let mut jobs = Vec::new();
        let mut total = usize::from(!top_done);
        if !top_done {
            jobs.push(CheckJob { dir: self.local.clone(), rel: String::new(), uid: None });
        }
        for top in tops {
            let path = self.local.join(&top);
            // (a name that is not UTF-8 is left to the upload pass)
            let named = path.file_name().and_then(OsStr::to_str).is_some_and(|name| name == top);
            if self.round.uploaded.contains_key(&top) || !named || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            total += unchecked_at(&self.round, &self.filter, &path, &top);
            if top_done {
                jobs.extend(jobs_at(&self.round, &self.filter, path, top, None));
            }
        }
        if jobs.is_empty() {
            return Ok(());
        }
        self.publish_progress("check", &folder, format!("folder 1 of {total}"), Some(0.0));
        let mut tally = Tally::default();
        let result = self.compare_folders(&folder, jobs, total, &mut tally);
        self.save_round();
        if tally.folders > 0 {
            self.log(&format!(
                "compared {} local folder(s) with Drive: {} file(s) already there, {} not yet or different",
                tally.folders, tally.same, tally.differ
            ));
        }
        result
    }

    /// Compares local folders with their Drive counterparts, several at a
    /// time, and records the results in the round: `jobs` (in this order) and
    /// the folders below them that are on Drive too. `total`: how many
    /// folders that is at most, for the progress shown under `folder`, the
    /// synced folder's name.
    fn compare_folders(&mut self, folder: &str, mut jobs: Vec<CheckJob>, total: usize, tally: &mut Tally) -> CliResult<()> {
        if jobs.is_empty() {
            return Ok(());
        }
        jobs.reverse(); // the last one is taken first
        let engine = self.engine;
        let (remote, filter, round) = (self.remote.clone(), self.filter.clone(), self.round.clone());
        let before = std::mem::take(&mut self.before); // (lent to the comparison, given back below)
        let shared =
            CheckShared { cli: engine.cli, cancel: engine.cancel, log: engine.log, remote: &remote, filter: &filter, round: &round, before: &before };
        let queue = Mutex::new(CheckQueue { jobs, active: 0, stop: false });
        let wake = Condvar::new();
        let (tx, rx) = mpsc::channel::<CliResult<CheckDone>>();
        let mut failed: Option<CliError> = None;
        let mut done = 0usize;
        thread::scope(|scope| {
            for _ in 0..engine.parallel.max(1) {
                let tx = tx.clone();
                let (shared, queue, wake) = (&shared, &queue, &wake);
                scope.spawn(move || loop {
                    let job = {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if q.stop {
                                return;
                            }
                            if let Some(job) = q.jobs.pop() {
                                q.active += 1;
                                break job;
                            }
                            if q.active == 0 {
                                return; // nothing left, and nobody who could add to it
                            }
                            q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    // (if it broke off, the others must not wait for it for ever)
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shared.check(job)))
                        .unwrap_or_else(|_| Err(CliError::Io("the comparison with Drive broke off unexpectedly".to_string())));
                    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.active -= 1;
                    let message = match result {
                        Ok((done, mut next)) => {
                            next.sort_by(|a, b| b.rel.cmp(&a.rel)); // by name, the first one last
                            q.jobs.extend(next);
                            Ok(done)
                        }
                        Err(err) => {
                            q.stop = true;
                            Err(err)
                        }
                    };
                    drop(q);
                    wake.notify_all();
                    if tx.send(message).is_err() {
                        return;
                    }
                });
            }
            drop(tx);
            for message in rx {
                let result = match message {
                    Ok(result) => result,
                    Err(err) => {
                        failed.get_or_insert(err);
                        continue;
                    }
                };
                done += 1 + result.pruned;
                if let Some(files) = result.files {
                    tally.folders += 1;
                    tally.same += files.same;
                    tally.differ += files.differs.len();
                    self.round.differs.extend(files.differs);
                    if files.complete {
                        let key = if result.rel.is_empty() { ROOT_KEY.to_string() } else { result.rel };
                        self.round.checked.insert(key, result.at);
                    }
                }
                if self.last_progress.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                    let shown = done.min(total).max(1);
                    self.publish_progress("check", folder, format!("folder {shown} of {}", total.max(shown)), Some(done as f64 * 100.0 / total.max(1) as f64));
                }
                self.save_round_soon();
            }
        });
        self.before = before;
        match failed {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Stages only the changed items in a mirror tree, so one CLI call per
    /// top-level item can merge them into Drive (called for one top-level
    /// item at a time). Reflink copies are instant on btrfs and leave the
    /// originals' timestamps untouched. Returns false if a file could not be
    /// staged.
    fn stage(&mut self, staging: &Path, files: &[PathBuf], dirs: &[PathBuf]) -> CliResult<bool> {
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
        Ok(clean)
    }

    /// Sends what [`Self::stage`] put in the mirror tree. `clean`: all of it
    /// could be staged. Returns true if everything is on Drive now.
    fn send_staged(&mut self, staging: &Path, files: &[PathBuf], mut clean: bool) -> CliResult<bool> {
        let io_err = |what: &Path, e: std::io::Error| CliError::Io(format!("{}: {e}", what.display()));
        let mut top: Vec<PathBuf> = fs::read_dir(staging).map_err(|e| io_err(staging, e))?.flatten().map(|e| e.path()).collect();
        top.sort();
        for item in top {
            let name = item.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let mut args: Vec<OsString> = vec![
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
            let mut previews = true;
            let result = loop {
                match self.transfer("upload", &name, &args, "last-upload.log") {
                    // The CLI makes a preview picture of every image and fails
                    // the files it cannot make one of. Once more without
                    // previews: what went up already is skipped, with its preview.
                    Err(CliError::Failed(text)) if previews && cli::is_thumbnail_failure(&text) => {
                        self.log(&format!("  upload {name}: no preview picture could be made of some files; sending those without one"));
                        args.insert(6, "-t".into());
                        previews = false;
                    }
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
        // A pair that syncs both ways and has synced completely: renames,
        // moves and deletions are synced as well (see `changes`).
        let follows = self.engine.moves && self.direction.downloads() && self.direction.uploads();
        if !follows {
            self.forget_linked();
        }
        let linked = match follows && self.stamp().exists() {
            true => self.linked_pass()?,
            false => None,
        };
        let clean = match linked {
            Some(clean) => clean,
            None if self.direction.downloads() => self.download_pass()?,
            None => self.resolve_marker()?,
        };
        if !clean {
            return Ok(false);
        }
        if self.direction.downloads() && self.direction.uploads() {
            // (here for the downloads an earlier run could not sort out)
            if !self.sort_out_downloads(None)? {
                self.error("Drive could not be asked about everything that was downloaded; nothing is uploaded until it can be, at the next sync".to_string());
                return Ok(false);
            }
            self.forget_own_paths();
        }
        // everything local up to now is on Drive once this run succeeds
        self.scan_time = Some(std::time::SystemTime::now());
        if !self.direction.uploads() {
            self.remember_in_step(true);
            return Ok(true);
        }
        if first_run && self.direction.downloads() {
            // what the downloads wrote is not sent back (see `changed_since`)
            self.log("first run: everything local came from Drive; only what changed meanwhile is uploaded");
        }
        let stamp = util::mtime_nanos(&self.stamp());
        let clean = self.upload_pass(stamp)?;
        if self.linked() {
            if !self.outcome.auth_expired {
                self.linked_after_upload()?;
            }
        } else if self.direction.downloads() && !self.outcome.auth_expired {
            self.remember_in_step(clean);
        }
        Ok(clean)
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
        let unfinished = Round::load(&self.state);
        if unfinished.is_none() {
            let _ = fs::remove_dir_all(self.state.join(BEFORE_DIR)); // (left by a round that is over)
        }
        self.round = Round::resume(unfinished, now_secs());
        self.before = load_before(&self.state, &self.round);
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
        self.count_changes();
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
            let _ = fs::remove_dir_all(self.state.join(BEFORE_DIR));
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

const STATE_FILES: [&str; 20] = [
    ROUND_FILE,
    ROUND_PROGRESS,
    SEEN_FILE,
    BEFORE_FILE,
    links::LINKS_FILE,
    links::HELD_FILE,
    crate::status::HELD_PATHS,
    links::DECISION_FILE,
    links::FULL_LOOK_FILE,
    changes::FETCHING_FILE,
    changes::NO_IDS_FILE,
    events::POSITION_FILE,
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
    let _ = fs::remove_dir_all(pair_state.join(BEFORE_DIR));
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
    fn pair_run(&self, pair: &Pair) -> PairRun<'_> {
        let mut excludes = Vec::new();
        for text in &pair.exclude {
            match glob::Pattern::new(text) {
                Ok(pattern) => excludes.push(pattern),
                Err(e) => (self.log)(&format!("ignoring exclude pattern “{text}”: {e}")),
            }
        }
        PairRun {
            engine: self,
            id: pair.id.clone(),
            local: pair.local_path(),
            remote: pair.remote.clone(),
            direction: pair.direction,
            state: pair_state_dir(&self.state_dir, &pair.id),
            filter: Filter { excludes },
            exclude: pair.exclude.clone(),
            scan_time: None,
            outcome: PairOutcome { id: pair.id.clone(), ..PairOutcome::default() },
            last_progress: None,
            fetched: Default::default(),
            round: Round::default(),
            round_saved: None,
            sent: BTreeMap::new(),
            before: Before::new(),
            own_found: BTreeSet::new(),
            changes: changes::Changes::default(),
        }
    }

    /// Syncs one folder pair. The caller holds the run lock.
    pub fn run_pair(&self, pair: &Pair) -> PairOutcome {
        (self.log)(&format!("syncing {} with {}", pair.local_path().display(), pair.remote));
        self.pair_run(pair).run()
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
    // (asked for by the watcher, see `events::watch`; the run that takes the mark is the quick one)
    let quick = fs::remove_file(state_dir.join(events::QUICK_FILE)).is_ok();
    let pairs: Vec<&Pair> = config.enabled_pairs().filter(|p| only.is_none_or(|id| p.id == id)).collect();
    // folders that were stopped are waiting for this run now
    let mut resumed = false;
    for pair in &pairs {
        let state = pair_state_dir(state_dir, &pair.id);
        if util::read_trimmed(&state.join("status")).as_deref() == Some(State::Paused.as_str()) {
            desktop::write_state(&state, &pair.local_path(), State::Syncing);
            resumed = true;
        }
    }
    if resumed && integrate {
        shown::show(config, state_dir, true);
    }
    // (what the folders show then is worked out when the run is over, below)
    let fail_all = |msg: String| -> Vec<PairOutcome> {
        log(&msg);
        pairs
            .iter()
            .map(|pair| {
                let state = pair_state_dir(state_dir, &pair.id);
                desktop::write_state(&state, &pair.local_path(), State::Failed);
                PairOutcome { id: pair.id.clone(), errors: vec![msg.clone()], ..Default::default() }
            })
            .collect()
    };

    let outcomes = match (config.check_pairs(), Cli::find(&config.cli_path)) {
        (Err(msg), _) => fail_all(msg),
        (_, Err(err)) => fail_all(err.to_string()),
        (Ok(()), Ok(cli)) => {
            let parallel = config.parallel_checks.clamp(1, crate::config::PARALLEL_CHECKS_MAX) as usize;
            let helper = events::Helper::find(&config.events_path);
            let engine = Engine {
                cli: &cli,
                cancel,
                config,
                state_dir: state_dir.to_path_buf(),
                integrate,
                parallel,
                removal_limit: u64::from(config.removal_limit),
                moves: config.sync_moves_and_deletions,
                trash_home: config.trash_home.clone(),
                dry_run: false,
                events: helper.as_ref(),
                quick,
                log,
            };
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
            fetched: outcomes.iter().map(|o| o.fetched).sum(),
            renamed: outcomes.iter().map(|o| o.renamed).sum(),
            removed: outcomes.iter().map(|o| o.removed).sum(),
            trashed_on_drive: outcomes.iter().map(|o| o.trashed_on_drive).sum(),
            held: outcomes.iter().map(|o| o.held).sum(),
        },
    );
    if ok {
        notify::clear(state_dir);
    } else if config.notifications && integrate && !cancel.is_cancelled() {
        notify::notify_failure(state_dir, &errors.join("\n"), outcomes.iter().any(|o| o.auth_expired));
    }
    // files that wait for a decision are said once, when they are found
    let held_new: u32 = outcomes.iter().map(|o| o.held_new).sum();
    let held_new_gone: u32 = outcomes.iter().map(|o| o.held_new_gone).sum();
    if held_new > 0 && config.notifications && integrate {
        notify::send(&notify::held_notice(held_new.saturating_sub(held_new_gone), held_new_gone));
    }
    // The run is over: the folders show how it went. (Not after it was asked
    // to stop: after Pause sync they show "paused", see `mark_paused`.)
    if integrate && !cancel.is_cancelled() {
        shown::show(config, state_dir, false);
    }
    RunResult::Done(outcomes)
}

/// Tells, in the log, what a sync of the folder pairs whose items are
/// remembered (see [`changes`]) would rename, move, remove, fetch and send
/// now, and changes nothing: neither here, nor on Drive, nor in what is
/// remembered. Looks at Drive like a sync does, so it takes as long, and it
/// waits for no running sync: `Busy` if there is one.
pub fn preview(config: &Config, state_dir: &Path, only: Option<&str>, cancel: &Cancel, log: &(dyn Fn(&str) + Sync)) -> RunResult {
    let _lock = match RunLock::acquire(state_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            log("a sync is running: try again when it is done");
            return RunResult::Busy;
        }
        Err(e) => {
            let msg = format!("cannot lock {}: {e}", state_dir.display());
            log(&msg);
            return RunResult::Done(vec![PairOutcome { id: "lock".into(), errors: vec![msg], ..Default::default() }]);
        }
    };
    let failed = |msg: String| {
        log(&msg);
        RunResult::Done(vec![PairOutcome { id: "preview".into(), errors: vec![msg], ..Default::default() }])
    };
    if let Err(msg) = config.check_pairs() {
        return failed(msg);
    }
    let cli = match Cli::find(&config.cli_path) {
        Ok(cli) => cli,
        Err(err) => return failed(err.to_string()),
    };
    let helper = events::Helper::find(&config.events_path);
    let engine = Engine {
        cli: &cli,
        cancel,
        config,
        state_dir: state_dir.to_path_buf(),
        integrate: false,
        parallel: config.parallel_checks.clamp(1, crate::config::PARALLEL_CHECKS_MAX) as usize,
        removal_limit: u64::from(config.removal_limit),
        moves: config.sync_moves_and_deletions,
        trash_home: config.trash_home.clone(),
        dry_run: true,
        events: helper.as_ref(),
        // (what the next sync would do: a quick one, if the watcher asked for it)
        quick: state_dir.join(events::QUICK_FILE).exists(),
        log,
    };
    let mut outcomes = Vec::new();
    for pair in config.enabled_pairs().filter(|p| only.is_none_or(|id| p.id == id)) {
        log(&format!("what a sync of {} with {} would do:", pair.local_path().display(), pair.remote));
        let outcome = engine.pair_run(pair).preview();
        let stop = cancel.is_cancelled() || outcome.auth_expired;
        outcomes.push(outcome);
        if stop {
            break;
        }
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
            desktop::write_state(&state, &pair.local_path(), result);
        }
    }
    let _ = fs::remove_file(state_dir.join("progress.json"));
    if integrate {
        shown::show(config, state_dir, false);
    }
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
    fn path_ids_tell_what_was_there() {
        let dir = util::test_dir("path-ids");
        for file in ["Top/a.txt", "Top/sub/b.txt", "Top/sub/draft.tmp", "Top/skip/c.txt", "Other/d.txt"] {
            fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
            fs::write(dir.join(file), "x").unwrap();
        }
        std::os::unix::fs::symlink("/etc/hostname", dir.join("Top/link")).unwrap();
        let filter = Filter { excludes: vec![glob::Pattern::new("skip").unwrap()] };
        let id = |rel: &str| path_id(Path::new(rel));
        let mut expected = vec![id("Top/a.txt"), id("Top/sub"), id("Top/sub/b.txt")];
        expected.sort_unstable();
        // what is synced below one top-level folder: no temporary file, no link, nothing excluded
        let ids = ids_below(&dir, &dir.join("Top"), &filter, None);
        assert_eq!(ids, expected);
        assert!(holds_all(&ids, &[id("Top/sub/b.txt"), id("Top/a.txt")]) && holds_all(&ids, &[]));
        assert!(!holds_all(&ids, &[id("Top/a.txt"), id("Top/gone.txt")]));
        // only what has not changed since a given moment
        assert!(ids_below(&dir, &dir.join("Top"), &filter, Some(0)).is_empty());
        assert_eq!(ids_below(&dir, &dir.join("Top"), &filter, Some(util::nanos(std::time::SystemTime::now()) + 1)), expected);
        // every file, whatever its name, for telling what a download wrote
        let mut all = vec![id("Top/a.txt"), id("Top/sub/b.txt"), id("Top/sub/draft.tmp"), id("Top/skip/c.txt"), id("Other/d.txt")];
        all.sort_unstable();
        assert_eq!(file_ids(&dir, &dir), all);
        let list = dir.join("ids");
        write_ids(&list, &all).unwrap();
        assert_eq!(read_ids(&list), Some(all.iter().copied().collect()));
        fs::write(&list, [1, 2, 3]).unwrap();
        assert_eq!(read_ids(&list), None, "a damaged list is not used");
        assert_eq!(read_ids(&dir.join("missing")), None);
        // what an upload sends: the files and the folders on the way to them
        let mut staged = staged_below(&dir, "Top");
        staged.sort();
        let rels: Vec<&str> = staged.iter().filter_map(|p| p.to_str()).collect();
        assert_eq!(rels, ["Top/a.txt", "Top/link", "Top/skip", "Top/skip/c.txt", "Top/sub", "Top/sub/b.txt", "Top/sub/draft.tmp"]);
        assert!(staged_below(&dir, "Top/a.txt").is_empty() && staged_below(&dir, "Nothing").is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn work_is_shared_out_and_can_be_stopped() {
        let mut got = Vec::new();
        in_parallel((1..=50).collect(), 4, |n: u32| n * 2, |n| {
            got.push(n);
            true
        });
        got.sort_unstable();
        assert_eq!(got, (1..=50).map(|n| n * 2).collect::<Vec<_>>());
        // once a result is refused, no further item is started
        let started = std::sync::atomic::AtomicUsize::new(0);
        let mut taken = 0;
        let work = |n: u32| {
            started.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(5));
            n
        };
        in_parallel((1..=400).collect(), 4, work, |_| {
            taken += 1;
            false
        });
        assert_eq!(taken, 1);
        assert!(started.load(Ordering::SeqCst) < 40, "{}", started.load(Ordering::SeqCst));
        in_parallel(Vec::<u32>::new(), 4, |n| n, |_| panic!("nothing to do"));
    }

    #[test]
    fn what_a_download_wrote_and_what_the_person_did() {
        let mut round = Round::default();
        round.downloaded.insert("A".into(), (100, 200));
        round.earlier.insert("A".into(), vec![(10, 20)]);
        let (old, new) = (Path::new("A/was-there.txt"), Path::new("A/sub/new.txt"));
        let mut before = Before::new();
        before.insert(("A".into(), 100), HashSet::from([path_id(old)]));
        // a file that appeared during the download came from Drive ...
        assert!(round.came_from_drive(&before, "A", new, 150));
        // ... one that was there before and changed meanwhile was edited here
        assert!(!round.came_from_drive(&before, "A", old, 150));
        // outside the download, nothing came from Drive
        assert!(!round.came_from_drive(&before, "A", new, 201) && !round.came_from_drive(&before, "A", new, 99));
        // a download whose "before" is not known (an older version made it): as it was
        assert!(round.came_from_drive(&before, "A", old, 15) && round.came_from_drive(&before, "A", new, 15));
        // what was found to be the person's own is not Drive's
        round.differs.insert("A/sub/new.txt".into());
        assert!(!round.came_from_drive(&before, "A", new, 150));
    }

    #[test]
    fn a_new_file_is_the_persons_unless_drive_has_it() {
        let began = 1_800_000_000;
        let at = |secs: i64| chrono::DateTime::from_timestamp(secs, 0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let node = |size: Option<u64>, time: Option<i64>| {
            let mut revision = serde_json::json!({});
            if let Some(size) = size {
                revision["claimedSize"] = size.into();
            }
            if let Some(time) = time {
                revision["creationTime"] = at(time).into();
            }
            serde_json::json!({"type": "file", "activeRevision": revision})
        };
        let long_ago = Some(began - REVISION_SLACK_SECS - 1);
        // Drive has no file of that name: the person made it
        assert!(made_here(5, &[], began));
        // the same size, or none stated: the download wrote it
        assert!(!made_here(5, &[&node(Some(5), long_ago)], began));
        assert!(!made_here(5, &[&node(None, long_ago)], began));
        // another size, and Drive's version is older than the download: changed here
        assert!(made_here(7, &[&node(Some(5), long_ago)], began));
        // another size, but Drive's version may be newer than what was fetched
        assert!(!made_here(7, &[&node(Some(5), Some(began - REVISION_SLACK_SECS))], began));
        assert!(!made_here(7, &[&node(Some(5), Some(began + 60))], began));
        assert!(!made_here(7, &[&node(Some(5), None)], began));
        // two Drive files of that name: one of them is the one that was fetched
        assert!(!made_here(7, &[&node(Some(5), long_ago), &node(Some(7), long_ago)], began));
        assert!(made_here(7, &[&node(Some(5), long_ago), &node(Some(6), long_ago)], began));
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
        let (none, file) = (Before::new(), Path::new("A/f"));
        assert!(old.came_from_drive(&none, "A", file, 2) && !old.came_from_drive(&none, "A", file, 3) && !old.came_from_drive(&none, "B", file, 2));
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
