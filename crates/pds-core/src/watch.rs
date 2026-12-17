//! Starts a sync when something changes, instead of waiting for the timer.
//!
//! Two things are watched:
//!
//! * the synced folders here, through the kernel (inotify): a file that was
//!   written and closed, made, renamed, moved or deleted;
//! * Drive, through the events helper's `events watch` (see
//!   [`crate::events`]), if the settings name the helper: it asks Drive
//!   every 30 seconds, the rate Proton's own apps use, and prints a line
//!   for each change.
//!
//! Neither says what to do: a change only starts a sync, marked as a quick
//! one ([`events::QUICK_FILE`]), and the sync finds out what changed as it
//! always does. So nothing is lost when a change is missed here (a full
//! watch list, a helper that is down): the timer's next sync finds it.
//!
//! A sync changes the folders it syncs, and what it sends shows up in
//! Drive's stream, so each sync that did something is followed by one that
//! finds nothing to do. [`Pace`] keeps that from going in circles: syncs
//! start at least [`MIN_GAP`] apart, and further apart when each one seems
//! to set off the next.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use crate::config::Config;
use crate::events::{self, Helper, Line};
use crate::status::skipped_name;
use crate::{engine, paths};

/// A change is acted on once nothing more came for this long ...
pub const QUIET: Duration = Duration::from_secs(2);
/// ... or once this long has passed since the first one.
pub const MAX_WAIT: Duration = Duration::from_secs(10);
/// The least time from the start of one sync to the start of the next.
pub const MIN_GAP: Duration = Duration::from_secs(20);
/// The most that time grows to when syncs keep setting each other off.
pub const MAX_GAP: Duration = Duration::from_secs(600);
/// A change this soon after a sync ended (or during it) may be the sync's own.
const OWN_WINDOW: Duration = Duration::from_secs(5);
/// How many syncs in a row may follow one another closely before the gap grows.
const FREE_FOLLOW_UPS: u32 = 2;
/// How long a helper that stopped is left alone before it is started again.
const HELPER_RESTART: [Duration; 4] = [Duration::from_secs(30), Duration::from_secs(60), Duration::from_secs(300), Duration::from_secs(600)];

/// Decides when the next sync starts.
#[derive(Debug, Default)]
pub struct Pace {
    /// The first and the latest change that no sync has taken up yet.
    first: Option<Instant>,
    latest: Option<Instant>,
    started: Option<Instant>,
    ended: Option<Instant>,
    /// How many syncs in a row were started by a change that came during
    /// the sync before, or right after it.
    followed: u32,
}

impl Pace {
    pub fn changed(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.latest = Some(now);
    }

    /// Forgets the changes that wait (syncing is paused).
    pub fn drop_waiting(&mut self) {
        self.first = None;
        self.latest = None;
    }

    pub fn waiting(&self) -> bool {
        self.first.is_some()
    }

    fn gap(&self) -> Duration {
        let doubled = self.followed.saturating_sub(FREE_FOLLOW_UPS).min(8);
        (MIN_GAP * 2u32.pow(doubled)).min(MAX_GAP)
    }

    /// Whether a sync should start now. `running`: one is going on.
    pub fn due(&self, now: Instant, running: bool) -> bool {
        let (Some(first), Some(latest)) = (self.first, self.latest) else { return false };
        if running {
            return false;
        }
        let settled = now.duration_since(latest) >= QUIET || now.duration_since(first) >= MAX_WAIT;
        let apart = self.started.is_none_or(|at| now.duration_since(at) >= self.gap());
        settled && apart
    }

    /// A sync was started for the changes that waited.
    pub fn sync_started(&mut self, now: Instant) {
        let own = match (self.first, self.ended) {
            // (no end noted yet: the changes came while the sync before was still going on)
            (Some(_), None) => self.started.is_some(),
            (Some(first), Some(ended)) => first <= ended + OWN_WINDOW,
            (None, _) => false,
        };
        self.followed = if own { self.followed + 1 } else { 0 };
        self.first = None;
        self.latest = None;
        self.started = Some(now);
        self.ended = None;
    }

    /// The sync that was going on is over.
    pub fn sync_ended(&mut self, now: Instant) {
        if self.started.is_some() && self.ended.is_none() {
            self.ended = Some(now);
        }
    }
}

/// One synced folder to watch.
#[derive(Debug, Clone)]
pub struct Tree {
    pub root: PathBuf,
    pub excludes: Vec<glob::Pattern>,
}

impl Tree {
    /// The folders of the enabled pairs that send what changes here.
    pub fn of(config: &Config) -> Vec<Tree> {
        config
            .enabled_pairs()
            .filter(|pair| pair.direction.uploads())
            .map(|pair| Tree { root: pair.local_path(), excludes: pair.exclude.iter().filter_map(|text| glob::Pattern::new(text).ok()).collect() })
            .collect()
    }

    /// A name that is not synced: what changes under it starts no sync.
    fn ignores(&self, name: &OsStr) -> bool {
        skipped_name(name.as_bytes()) || self.excludes.iter().any(|pattern| pattern.matches(&name.to_string_lossy()))
    }
}

const WATCHED: u32 = libc::IN_CLOSE_WRITE | libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW | libc::IN_EXCL_UNLINK;

/// The kernel's watch on the synced folders and every folder below them.
pub struct Local {
    fd: OwnedFd,
    trees: Vec<Tree>,
    /// Watch → the tree it belongs to, and the folder.
    dirs: HashMap<i32, (usize, PathBuf)>,
    /// The kernel took no more watches: some folders are not watched.
    pub full: bool,
}

impl Local {
    pub fn new(trees: Vec<Tree>) -> io::Result<Local> {
        // SAFETY: a plain system call; the result is checked.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut local = Local { fd, trees, dirs: HashMap::new(), full: false };
        for tree in 0..local.trees.len() {
            let root = local.trees[tree].root.clone();
            local.add(tree, &root);
        }
        Ok(local)
    }

    /// How many folders are watched.
    pub fn watched(&self) -> usize {
        self.dirs.len()
    }

    /// Watches `dir` and the synced folders below it.
    fn add(&mut self, tree: usize, dir: &Path) {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else { continue };
            // SAFETY: `path` is a valid C string for the length of the call.
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), WATCHED) };
            if wd < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::ENOSPC) {
                    self.full = true;
                    return;
                }
                continue; // gone again, or not a folder
            }
            self.dirs.insert(wd, (tree, dir.clone()));
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) && !self.trees[tree].ignores(&entry.file_name()) {
                    stack.push(entry.path());
                }
            }
        }
    }

    /// Waits up to `timeout` and reads what the kernel reported. `true` if
    /// something that is synced changed.
    pub fn changed(&mut self, timeout: Duration) -> io::Result<bool> {
        let mut poll = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
        if ready <= 0 {
            return Ok(false);
        }
        let mut changed = false;
        let mut buffer = [0u8; 16 * 1024];
        loop {
            // SAFETY: the buffer is valid for its whole length.
            let got = unsafe { libc::read(self.fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
            if got < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(err),
                }
            }
            if got == 0 {
                break;
            }
            changed |= self.take(&buffer[..got as usize]);
        }
        Ok(changed)
    }

    /// Reads the events in `data`; `true` if one of them matters.
    fn take(&mut self, data: &[u8]) -> bool {
        const HEAD: usize = std::mem::size_of::<libc::inotify_event>();
        let mut changed = false;
        let mut at = 0;
        while at + HEAD <= data.len() {
            // SAFETY: `HEAD` bytes are there; the kernel wrote an event header at this offset.
            let event: libc::inotify_event = unsafe { std::ptr::read_unaligned(data[at..].as_ptr().cast()) };
            let end = at + HEAD + event.len as usize;
            if end > data.len() {
                break;
            }
            let raw = &data[at + HEAD..end];
            let name = OsStr::from_bytes(raw.split(|byte| *byte == 0).next().unwrap_or_default());
            at = end;
            if event.mask & libc::IN_Q_OVERFLOW != 0 {
                // the kernel dropped events: something changed, somewhere
                changed = true;
                continue;
            }
            if event.mask & libc::IN_IGNORED != 0 {
                self.dirs.remove(&event.wd);
                continue;
            }
            let Some((tree, dir)) = self.dirs.get(&event.wd).cloned() else { continue };
            if name.is_empty() || self.trees[tree].ignores(name) {
                continue;
            }
            changed = true;
            if event.mask & libc::IN_ISDIR != 0 && event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                // a new folder: what is put into it from now on is seen too
                self.add(tree, &dir.join(name));
            }
        }
        changed
    }
}

/// What makes the watcher look at the settings again.
fn settings_stamp() -> Option<SystemTime> {
    fs::metadata(paths::config_file()).and_then(|md| md.modified()).ok()
}

/// Whether two versions of the settings ask for the same watching: the
/// same folders, the same helper.
fn same_to_watch(a: &Config, b: &Config) -> bool {
    a.watch == b.watch && a.events_path == b.events_path && a.pairs == b.pairs
}

enum Signal {
    Local,
    Drive,
}

/// Why [`run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// It was asked to stop.
    Stopped,
    /// The settings changed: call it again with the new ones.
    SettingsChanged,
}

/// Keeps the helper's `events watch` running and passes on its changes,
/// until `stop`.
fn follow_drive(helper: &Helper, state_dir: &Path, tx: &mpsc::Sender<Signal>, stop: &AtomicBool, child_pid: &AtomicI32, log: &(dyn Fn(&str) + Sync)) {
    let mut failures = 0usize;
    while !stop.load(Ordering::SeqCst) {
        let spawned: io::Result<Child> = Command::new(helper.program()).args(["events", "watch"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                log(&format!("the events helper could not be started: {e}"));
                return;
            }
        };
        child_pid.store(child.id() as i32, Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            // (asked to stop while it was being started: whoever asked did not see it yet)
            let _ = child.kill();
        }
        // (what it says on its error output is kept short: it repeats itself while Drive cannot be reached)
        let errors = child.stderr.take().map(|pipe| {
            std::thread::spawn(move || {
                let mut last = String::new();
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    last = line;
                }
                last
            })
        });
        let started = Instant::now();
        let mut removed = false;
        let mut said = String::new();
        // What changed while no helper was watching is not printed by this
        // one: once it has reached Drive, a sync is started to ask for it.
        let mut caught_up = false;
        if let Some(pipe) = child.stdout.take() {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                match events::parse_line(&line) {
                    Line::Change => {
                        if !caught_up {
                            events::note_signed_out(state_dir, false);
                        }
                        caught_up = true;
                        let _ = tx.send(Signal::Drive);
                    }
                    Line::Position if !caught_up => {
                        events::note_signed_out(state_dir, false);
                        caught_up = true;
                        let _ = tx.send(Signal::Drive);
                    }
                    Line::Position => {}
                    Line::Removed => removed = true,
                    Line::Other => said = line,
                }
            }
        }
        let _ = child.wait();
        child_pid.store(0, Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let last_error = errors.and_then(|thread| thread.join().ok()).unwrap_or_default();
        let why = if last_error.trim().is_empty() { said } else { last_error };
        if removed {
            log("the events helper no longer sees the Drive folder: changes on Drive are found by the timer's syncs");
            return;
        }
        // Ended with the watcher (a stop of the service reaches both at the
        // same moment, and the watcher notices its own a little later):
        // nothing to say, nothing to start again.
        for _ in 0..15 {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // a helper that ran for a while and then stopped starts over with the short wait
        if started.elapsed() > Duration::from_secs(600) {
            failures = 0;
        }
        let wait = HELPER_RESTART[failures.min(HELPER_RESTART.len() - 1)];
        failures += 1;
        if crate::cli::is_auth_failure(&why) {
            events::note_signed_out(state_dir, true);
            log(&format!("the events helper is not signed in: changes on Drive are found by the timer's syncs (asked again in {} s)", wait.as_secs()));
        } else {
            log(&format!("the events helper stopped ({}); started again in {} s", crate::util::truncate(why.trim(), 200), wait.as_secs()));
        }
        let until = Instant::now() + wait;
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// Watches until `stop` is set or the settings change. `start` starts a
/// sync in the background (it must not wait for it).
pub fn run(config: &Config, state_dir: &Path, start: &(dyn Fn() -> Result<(), String> + Sync), stop: &AtomicBool, log: &(dyn Fn(&str) + Sync)) -> Ended {
    let mut stamp = settings_stamp();
    // (switched off in the settings: it only waits for them to change)
    let trees = if config.watch { Tree::of(config) } else { Vec::new() };
    let helper = Helper::find(&config.events_path).filter(|_| config.watch);
    if !config.watch {
        log("syncing at once when something changes is off in the settings");
    }
    let (tx, rx) = mpsc::channel::<Signal>();
    let child_pid = AtomicI32::new(0);
    // set when this call is over, whatever the reason: the threads below end then
    let halt = AtomicBool::new(false);

    std::thread::scope(|scope| {
        // the synced folders here
        let (local_tx, halt_ref) = (tx.clone(), &halt);
        scope.spawn(move || {
            let mut local = match Local::new(trees) {
                Ok(local) => local,
                Err(e) => {
                    log(&format!("the synced folders cannot be watched ({e}): what changes here is found by the timer's syncs"));
                    return;
                }
            };
            if local.watched() > 0 {
                log(&format!("watching {} folder(s) here", local.watched()));
            }
            if local.full {
                log("the system watches no more folders than that (fs.inotify.max_user_watches): what changes in the others is found by the timer's syncs");
            }
            while !halt_ref.load(Ordering::SeqCst) {
                match local.changed(Duration::from_millis(500)) {
                    Ok(true) => {
                        let _ = local_tx.send(Signal::Local);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        log(&format!("watching the synced folders stopped: {e}"));
                        return;
                    }
                }
            }
        });
        // Drive
        match &helper {
            Some(helper) => {
                log("following Drive's change stream");
                let (drive_tx, pid, halt_ref) = (tx.clone(), &child_pid, &halt);
                scope.spawn(move || follow_drive(helper, state_dir, &drive_tx, halt_ref, pid, log));
            }
            None if config.watch => log("no events helper is set: changes on Drive are found by the timer's syncs"),
            None => {}
        }

        let mut pace = Pace::default();
        let mut was_running = false;
        let mut checked = Instant::now();
        let ended = loop {
            if stop.load(Ordering::SeqCst) {
                break Ended::Stopped;
            }
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(_) => {
                    pace.changed(Instant::now());
                    // (take what else is there, so a burst is one change)
                    while rx.try_recv().is_ok() {}
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // (cannot happen: this function holds a sender)
                Err(mpsc::RecvTimeoutError::Disconnected) => break Ended::Stopped,
            }
            let now = Instant::now();
            let running = engine::is_running(state_dir);
            if was_running && !running {
                pace.sync_ended(now);
            }
            was_running = running;
            if pace.due(now, running) {
                if Config::load().paused {
                    // (Resume starts a sync itself)
                    pace.drop_waiting();
                } else {
                    let _ = fs::write(state_dir.join(events::QUICK_FILE), "");
                    match start() {
                        Ok(()) => {
                            pace.sync_started(now);
                            was_running = true;
                        }
                        Err(e) => {
                            log(&format!("could not start a sync: {e}"));
                            let _ = fs::remove_file(state_dir.join(events::QUICK_FILE));
                            pace.sync_started(now);
                        }
                    }
                }
            }
            if now.duration_since(checked) >= Duration::from_secs(5) {
                checked = now;
                let stamp_now = settings_stamp();
                if stamp_now != stamp {
                    stamp = stamp_now;
                    // (the settings file is written for many things, a pause and the storage plan among them)
                    if !same_to_watch(config, &Config::load()) {
                        break Ended::SettingsChanged;
                    }
                }
            }
        };
        halt.store(true, Ordering::SeqCst);
        let child = child_pid.load(Ordering::SeqCst);
        if child > 0 {
            // SAFETY: a plain system call; a stale pid at worst yields ESRCH.
            unsafe { libc::kill(child, libc::SIGTERM) };
        }
        ended
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_or_another_setting_does_not_start_the_watching_over() {
        let config = Config::default();
        let mut other = config.clone();
        other.paused = !other.paused;
        other.interval_minutes += 5;
        assert!(same_to_watch(&config, &other));
        other.events_path = "/somewhere/helper".into();
        assert!(!same_to_watch(&config, &other));
        let mut off = config.clone();
        off.watch = !off.watch;
        assert!(!same_to_watch(&config, &off));
        let mut fewer = config.clone();
        fewer.pairs.clear();
        assert_eq!(same_to_watch(&config, &fewer), config.pairs.is_empty());
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_change_starts_a_sync_once_it_is_quiet() {
        let t0 = Instant::now();
        let mut pace = Pace::default();
        assert!(!pace.due(t0, false));
        pace.changed(t0);
        assert!(!pace.due(t0 + secs(1), false), "more may follow");
        assert!(pace.due(t0 + QUIET, false));
        // changes that keep coming do not put it off for ever
        for n in 1..=9 {
            pace.changed(t0 + secs(n));
        }
        assert!(!pace.due(t0 + secs(9) + Duration::from_millis(500), false));
        assert!(pace.due(t0 + MAX_WAIT, false));
        // never while a sync runs
        assert!(!pace.due(t0 + MAX_WAIT, true));
        pace.sync_started(t0 + MAX_WAIT);
        assert!(!pace.waiting() && !pace.due(t0 + secs(60), false));
    }

    #[test]
    fn syncs_start_apart_and_further_apart_when_they_set_each_other_off() {
        let t0 = Instant::now();
        let mut pace = Pace::default();
        pace.changed(t0);
        pace.sync_started(t0 + QUIET);
        let mut started = t0 + QUIET;
        // a change during that sync: the next one waits for the gap
        pace.changed(started + secs(3));
        pace.sync_ended(started + secs(8));
        assert!(!pace.due(started + secs(10), false));
        assert!(pace.due(started + MIN_GAP, false));
        // each sync is followed by a change right after it: the gap grows, up to its limit
        let mut gaps = Vec::new();
        for _ in 0..12 {
            let mut at = started;
            while !pace.due(at, false) {
                at += secs(1);
            }
            gaps.push(at.duration_since(started).as_secs());
            pace.sync_started(at);
            started = at;
            pace.sync_ended(at + secs(5));
            pace.changed(at + secs(6));
        }
        assert_eq!(&gaps[..6], [20, 20, 20, 40, 80, 160], "{gaps:?}");
        assert_eq!(*gaps.last().unwrap(), MAX_GAP.as_secs(), "{gaps:?}");
        // a change that comes on its own, long after, is taken up at once again
        pace.sync_started(started + secs(1000));
        pace.sync_ended(started + secs(1010));
        let later = started + secs(5000);
        pace.changed(later);
        assert!(pace.due(later + QUIET, false));
        pace.sync_started(later + QUIET);
        pace.sync_ended(later + secs(10));
        pace.changed(later + secs(100));
        assert!(pace.due(later + secs(100) + QUIET, false), "the gap is the short one again");
        // paused: what waits is dropped
        pace.changed(later + secs(200));
        pace.drop_waiting();
        assert!(!pace.waiting());
    }

    #[test]
    fn what_changes_in_a_synced_folder_is_noticed() {
        let root = std::env::temp_dir().join(format!("pds-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Docs/deep")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        let tree = Tree { root: root.clone(), excludes: vec![glob::Pattern::new("node_modules").unwrap()] };
        let mut local = Local::new(vec![tree]).unwrap();
        assert_eq!(local.watched(), 3, "the folder, Docs and Docs/deep; not what is excluded");
        let wait = Duration::from_millis(300);
        assert!(!local.changed(wait).unwrap());

        fs::write(root.join("Docs/deep/a.txt"), "a").unwrap();
        assert!(local.changed(wait).unwrap());
        // names that are never synced, and what is excluded, start nothing
        fs::write(root.join("Docs/.directory"), "x").unwrap();
        fs::write(root.join("Docs/half.part"), "x").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        fs::create_dir_all(root.join("Docs/node_modules")).unwrap();
        assert!(!local.changed(wait).unwrap());
        assert_eq!(local.watched(), 3);
        // a new folder is watched from then on
        fs::create_dir_all(root.join("Docs/new")).unwrap();
        assert!(local.changed(wait).unwrap());
        assert_eq!(local.watched(), 4);
        fs::write(root.join("Docs/new/b.txt"), "b").unwrap();
        assert!(local.changed(wait).unwrap());
        // renames and deletions
        fs::rename(root.join("Docs/new/b.txt"), root.join("Docs/c.txt")).unwrap();
        assert!(local.changed(wait).unwrap());
        fs::remove_file(root.join("Docs/c.txt")).unwrap();
        assert!(local.changed(wait).unwrap());
        // a folder that is removed is no longer watched
        fs::remove_dir(root.join("Docs/new")).unwrap();
        assert!(local.changed(wait).unwrap());
        assert_eq!(local.watched(), 3);
        let _ = fs::remove_dir_all(&root);
    }
}
