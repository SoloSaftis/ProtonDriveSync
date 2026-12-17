//! Deletions, renames and moves.
//!
//! Once a two-way folder pair has synced completely, the sync remembers
//! which local path is which item on Drive ([`crate::links`]), and this pass
//! takes the place of the download pass. Each run it
//!
//! 1. carries out what the person decided about removals that were held;
//! 2. looks through the local folder. What was renamed or moved here (the
//!    same file or folder under another path) is renamed or moved on Drive;
//! 3. looks at Drive. One request reads the totals of the whole Drive folder
//!    and one lists Drive's trash. Where the totals changed, the folders on
//!    the way to the change are listed. A rename or a move changes no total,
//!    so a part of all folders is listed in every run as well, each folder
//!    once a day; and so are the folders a file here waits to be sent to,
//!    with the folders above them, so that an upload never goes to a place
//!    Drive has just renamed;
//! 4. works out what changed on Drive, by the ids: an id listed under another
//!    name or in another folder was renamed or moved; an id that is in the
//!    trash, or that Drive no longer knows, was deleted; an id that is new
//!    is a new item;
//! 5. does the same here: renames and moves; moves to the desktop's trash
//!    what Drive deleted; fetches what is new;
//! 6. moves to Drive's trash what was deleted here.
//!
//! What may be removed here, and what never is:
//!
//! * Only a file that is exactly what Drive had (its size and date are the
//!   ones remembered) is removed, and only into the desktop's trash, never
//!   for good. A file that changed here after Drive's copy was deleted
//!   stays, and is sent to Drive again.
//! * Only when Drive itself says so for that very item: its id is in
//!   Drive's trash, or Drive answers "not found" for the id (and answers
//!   for an id that exists, in the same run), or the item lies in a folder
//!   of which that is true. That an item is missing from a listing is never
//!   enough.
//! * A file that is here and not on Drive, of which nothing is remembered
//!   (the first time its folder is looked at), is never removed on its own:
//!   it is held, and the person is asked. While it is held it is not
//!   uploaded either.
//! * When Drive deleted more files at once than the limit in the settings,
//!   none is removed until the person says so.
//! * Nothing is ever renamed onto something else: where a name is taken by
//!   something Drive does not have there, that item gets a name of its own
//!   first and is sent to Drive as a new one.
//!
//! What was deleted here goes to Drive's trash, and what never does:
//!
//! * Only into Drive's trash, from where it can be put back; nothing is
//!   ever deleted for good, and Drive's trash is never emptied.
//! * Only an item that is remembered, whose local path is gone, in a local
//!   folder that could be read and is the folder that was remembered (by
//!   its inode: a folder that was replaced, or whose disk is not connected,
//!   is another one). The synced folder itself is checked the same way
//!   before anything is done.
//! * Only what Drive still has as it was here: a file in the version that
//!   was here (where that is not known, a file of that size); a folder in
//!   which Drive has nothing but what was here, every file in the version
//!   that was here. Else Drive has something the person never saw here,
//!   and the item is fetched again instead. A folder goes as one item.
//! * When more files were deleted here at once than the limit in the
//!   settings, or the folder they were in is not the one remembered, none
//!   goes until the person says so; until then they are not fetched again
//!   either.
//! * With [`crate::config::Config::trash_on_drive`] off, what is gone from
//!   here and still on Drive is fetched again, as before.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{
    file_ids, in_parallel, load_before, read_ids, read_totals, retry, write_ids, write_pending, Filter, PairOutcome, PairRun, Pending, Round,
    BEFORE_FILE, EVENTS_WALK_SECS, FULL_WALK_SECS, HEARTBEAT, LOOKING_FOR_CHANGES, SEEN_FILE,
};
use crate::cli::{self, Cancel, Cli, CliError, CliResult, Totals};
use crate::links::{self, Decision, HeldItem, Links, Local, Node, Remote, Scan};
use crate::util::{self, now_secs};
use crate::{events, recent, trash};

/// Drive's trash, as the CLI addresses it.
const TRASH: &str = "/trash";
/// Beside the download marker: the files (paths relative to the local
/// folder) that the download going on right now writes. A run that was
/// killed leaves it behind, and the next one sets those files aside unless
/// they are remembered as whole: one of them may be cut short, and must
/// never be sent to Drive in place of the whole file.
pub(super) const FETCHING_FILE: &str = "fetching.json";
/// Written when Proton's program did not find an item by its id: this pass
/// is not tried again for a day (the older passes sync the pair).
pub(super) const NO_IDS_FILE: &str = "no-item-ids";
/// How many files one download call fetches.
const FETCH_AT_ONCE: usize = 50;
/// The most folders looked at after an upload to learn the ids of what was
/// sent (the others are looked at by the next sync).
const LEARN_MAX: usize = 200;
/// The folders that were not looked at for a day are spread over this many
/// runs, but at least [`ROTATION_MIN`] are looked at in one.
const ROTATION_PARTS: usize = 12;
const ROTATION_MIN: usize = 100;
/// With Drive's change stream in force that look is a safety net, and the
/// folders are looked at once a week: spread over this many runs, a regular
/// run stays short.
const EVENTS_ROTATION_PARTS: usize = 84;
/// With files waiting to be sent in (and below) more Drive folders than
/// this, every Drive folder is looked through before the upload, rather
/// than these one by one.
const CHANGED_MAX: usize = 2000;
/// How many lines of one kind a run writes to the log before it sums up.
const LOG_LINES: usize = 20;

/// An error after which nothing more can be asked in this run.
fn fatal(err: &CliError) -> bool {
    matches!(err, CliError::Cancelled | CliError::NotLoggedIn | CliError::Io(_) | CliError::NotFound)
}

fn short(err: &CliError) -> String {
    util::truncate(&err.to_string(), 200)
}

/// How far below a Drive folder a look goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// The folder itself.
    One,
    /// And the folders below it whose totals are not what they were when
    /// they were last in step.
    Changed,
    /// And every folder below it.
    All,
}

/// One Drive folder to look at.
#[derive(Debug, Clone)]
struct Job {
    /// Its id; empty when that is not known yet (it is then found by its path).
    uid: String,
    /// Where it is here; empty for the synced folder itself.
    path: String,
    reach: Reach,
    /// Ask Drive for the folder's totals before listing it.
    ask: bool,
    /// Leave the folder alone if its totals are these.
    unless: Option<Totals>,
}

/// What a look at one Drive folder found.
#[derive(Debug)]
struct Looked {
    uid: String,
    /// When it was listed (Unix seconds).
    at: i64,
    reach: Reach,
    /// Drive's totals for it, asked before it was listed.
    asked: Option<Totals>,
    children: Vec<Remote>,
    /// The totals of the folders in it that are never looked into (excluded
    /// ones, and names that cannot be read), by id.
    opaque: HashMap<String, Option<Totals>>,
}

enum Found {
    Folder(Looked),
    /// Its totals are what they were: nothing below it changed.
    Same,
    /// Drive does not have it (any more).
    Gone { uid: String, path: String },
    Failed { path: String, why: String },
}

/// Everything a run's look at Drive found.
#[derive(Default)]
struct Seen {
    folders: HashMap<String, Looked>,
    /// Folders Drive no longer has: their ids, and for one whose id was
    /// never known, where it is here.
    gone: Vec<(String, String)>,
    /// Folders that could not be looked at: where they are here.
    failed: Vec<String>,
}

impl Seen {
    /// The folders that were looked at, each after the folder it lies in.
    fn order(&self) -> Vec<String> {
        let below: HashSet<&str> = self
            .folders
            .values()
            .flat_map(|look| look.children.iter())
            .filter(|child| child.dir && self.folders.contains_key(&child.uid))
            .map(|child| child.uid.as_str())
            .collect();
        let mut tops: Vec<&str> = self.folders.keys().map(String::as_str).filter(|uid| !below.contains(uid)).collect();
        tops.sort_unstable();
        let mut queue: VecDeque<&str> = tops.into();
        let (mut order, mut taken) = (Vec::new(), HashSet::new());
        while let Some(uid) = queue.pop_front() {
            if !taken.insert(uid) {
                continue;
            }
            order.push(uid.to_string());
            let mut inner: Vec<&Remote> = self.folders[uid].children.iter().filter(|child| child.dir && self.folders.contains_key(&child.uid)).collect();
            inner.sort_by(|a, b| a.name.cmp(&b.name));
            queue.extend(inner.into_iter().map(|child| child.uid.as_str()));
        }
        order
    }

    /// The totals of a folder that was looked at with everything below it,
    /// from what the listings showed: the sum of what its files take, and
    /// the number of items. `None` if a part of it was not seen.
    fn summed(&self, uid: &str) -> Option<Totals> {
        let look = self.folders.get(uid).filter(|look| look.reach == Reach::All)?;
        let mut total = Totals { size: 0, items: 0 };
        for child in &look.children {
            total.items += 1;
            if child.dir {
                let below = match look.opaque.get(&child.uid) {
                    Some(totals) => (*totals)?,
                    None => self.summed(&child.uid)?,
                };
                total.size += below.size;
                total.items += below.items;
            } else {
                total.size += child.storage;
            }
        }
        Some(total)
    }
}

/// What the threads that look at Drive folders share.
struct LookShared<'a> {
    cli: &'a Cli,
    cancel: &'a Cancel,
    remote: &'a str,
    filter: &'a Filter,
    links: &'a Links,
    scan: &'a Scan,
}

struct LookQueue {
    /// The folders still to look at; the last one is taken next.
    jobs: Vec<Job>,
    /// Folders being looked at right now (they may add more).
    active: usize,
    stop: bool,
    /// How far the look goes that was queued for each folder (by id).
    queued: HashMap<String, Reach>,
}

/// Whether `job` still has to be done: not if its folder was queued before
/// for a look that goes as far or further. (A folder queued for a look at
/// itself, and then found on the way down from above, is looked at again:
/// that second look goes on below it.)
fn admits(queued: &mut HashMap<String, Reach>, job: &Job) -> bool {
    if job.uid.is_empty() {
        return true;
    }
    match queued.get(&job.uid) {
        Some(known) if *known >= job.reach => false,
        _ => {
            queued.insert(job.uid.clone(), job.reach);
            true
        }
    }
}

impl LookShared<'_> {
    fn look(&self, job: Job) -> CliResult<(Found, Vec<Job>)> {
        if self.cancel.is_cancelled() {
            return Err(CliError::Cancelled);
        }
        let none = Vec::new();
        // a folder whose id is not known yet is found by its path
        let mut uid = job.uid.clone();
        if uid.is_empty() && !job.path.is_empty() {
            match retry(self.cancel, || self.cli.info(&cli::remote_path(self.remote, Path::new(&job.path)))) {
                Ok(node) => match cli::node_uid(&node) {
                    Some(found) if cli::node_type(&node) == "folder" && !cli::node_trashed(&node) => uid = found.to_string(),
                    _ => return Ok((Found::Gone { uid, path: job.path }, none)),
                },
                Err(CliError::Failed(text)) if cli::is_missing_node(&text) => return Ok((Found::Gone { uid, path: job.path }, none)),
                Err(err) if fatal(&err) => return Err(err),
                Err(err) => return Ok((Found::Failed { path: job.path, why: short(&err) }, none)),
            }
        }
        // (the synced folder itself is reached by its path: its id is checked at the start of every run)
        let address = if job.path.is_empty() { self.remote.to_string() } else { cli::uid_path(&uid) };
        let mut asked = None;
        if job.ask || job.unless.is_some() {
            asked = read_totals(self.cli, self.cancel, &address)?;
            if asked.is_some() && asked == job.unless {
                return Ok((Found::Same, none));
            }
        }
        let at = now_secs();
        let nodes = match retry(self.cancel, || self.cli.list(&address)) {
            Ok(nodes) => nodes,
            Err(CliError::Failed(text)) if cli::is_missing_node(&text) => return Ok((Found::Gone { uid, path: job.path }, none)),
            Err(err) if fatal(&err) => return Err(err),
            Err(err) => return Ok((Found::Failed { path: job.path, why: short(&err) }, none)),
        };
        let mut children = Vec::with_capacity(nodes.len());
        for node in &nodes {
            match Remote::parse(node) {
                // (what is in the trash is not in the folder)
                Some(child) if child.trashed => {}
                Some(child) if child.parent.is_empty() || child.parent == uid => children.push(child),
                Some(_) => return Ok((Found::Failed { path: job.path, why: "Drive listed an item of another folder".into() }, none)),
                None => return Ok((Found::Failed { path: job.path, why: "Drive listed an item without an id".into() }, none)),
            }
        }
        // the folders below it that are looked at as well
        let mut next = Vec::new();
        let mut opaque = HashMap::new();
        for child in children.iter().filter(|child| child.dir) {
            let Some(name) = child.name.as_deref().filter(|name| links::valid_name(name) && !self.filter.excluded(name)) else {
                // never looked into: Drive's totals stand for what is in it
                if job.reach == Reach::All {
                    opaque.insert(child.uid.clone(), read_totals(self.cli, self.cancel, &cli::uid_path(&child.uid))?);
                }
                continue;
            };
            let known = self.links.path_of(&child.uid).filter(|path| !path.is_empty());
            // new on Drive, or gone from the local folder: everything below it is looked at
            let fresh = match known {
                None => true,
                Some(path) => !self.scan.unknown(path) && !self.scan.entries.get(path).is_some_and(|here| here.dir),
            };
            let path = known.map(str::to_string).unwrap_or_else(|| links::join(&job.path, name));
            let top = job.path.is_empty();
            match if fresh { Reach::All } else { job.reach } {
                Reach::All => next.push(Job { uid: child.uid.clone(), path, reach: Reach::All, ask: top, unless: None }),
                Reach::Changed => {
                    let unless = known.and_then(|path| self.links.tot(path));
                    next.push(Job { uid: child.uid.clone(), path, reach: Reach::Changed, ask: true, unless });
                }
                Reach::One => {}
            }
        }
        Ok((Found::Folder(Looked { uid, at, reach: job.reach, asked, children, opaque }), next))
    }
}

/// What Drive says about an item asked for by its id.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Where {
    /// Drive does not know the id (any more): deleted for good.
    Gone,
    /// In Drive's trash.
    Trashed,
    /// In the folder with the id `parent` (empty: in none), under `name`.
    At { parent: String, name: Option<String> },
    /// Drive could not be asked, or its answer makes no sense.
    Unknown(String),
}

fn ask_where(cli: &Cli, cancel: &Cancel, uid: &str) -> CliResult<Where> {
    if cancel.is_cancelled() {
        return Err(CliError::Cancelled);
    }
    Ok(match retry(cancel, || cli.info(&cli::uid_path(uid))) {
        Ok(node) => match Remote::parse(&node) {
            Some(found) if found.uid != uid => Where::Unknown("Drive answered with another item".into()),
            Some(found) if found.trashed => Where::Trashed,
            Some(found) => Where::At { parent: found.parent, name: found.name },
            None => Where::Unknown("Drive's answer has no id".into()),
        },
        Err(CliError::Failed(text)) if cli::is_missing_node(&text) => Where::Gone,
        Err(err) if fatal(&err) => return Err(err),
        Err(err) => Where::Unknown(short(&err)),
    })
}

/// What became of an item that Drive no longer shows where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fate {
    /// Not in the synced Drive folder any more; how, in words.
    Deleted(&'static str),
    /// In the synced folder with the id `parent`, under `name`.
    Moved { parent: String, name: String },
    /// In a folder that was not looked at yet, somewhere below the folder
    /// that is here at `below`.
    Deeper { below: String },
    Unknown(String),
}

const IN_TRASH: &str = "moved to Drive's trash";
const IN_TRASHED_FOLDER: &str = "in a folder that was moved to Drive's trash";
const DELETED: &str = "deleted on Drive";
const MOVED_OUT: &str = "moved out of the synced folder on Drive";

/// A change to carry out here so that a folder is what Drive has.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// The remembered item `uid` belongs in the folder `parent` under `name`.
    Place { uid: String, parent: String, name: String },
    /// A folder that is new on Drive.
    Create { uid: String, parent: String, name: String },
    /// A remembered folder that is gone from the local folder.
    Mkdir { uid: String },
}

/// A file to fetch: new on Drive, newer on Drive, or gone from the local folder.
#[derive(Debug, Clone)]
struct Fetch {
    uid: String,
    /// The id of the Drive folder it is in.
    parent: String,
    name: String,
    size: Option<u64>,
    sha1: Option<String>,
    rev: u64,
    /// Drive has a newer version of the file that is here: what is here
    /// makes way (see [`PairRun::make_way_for_newer`]).
    newer: bool,
}

impl Fetch {
    fn of(child: &Remote, parent: &str, name: &str) -> Fetch {
        Fetch { uid: child.uid.clone(), parent: parent.to_string(), name: name.to_string(), size: child.size, sha1: child.sha1.clone(), rev: child.rev, newer: false }
    }
}

/// The file a download just wrote at `path`, and whether it is the version
/// Drive listed (`item`): its size and, where Drive states one, its SHA-1.
/// `finished`: the download said it wrote everything (that has to do where
/// Drive states neither). `None` if no file is there. A file that is not the
/// listed version was cut short, or changed by the person already, or Drive
/// has a newer version than the listing showed.
fn arrived(path: &Path, item: &Fetch, finished: bool) -> Option<(Local, bool)> {
    let before = Local::at(path).filter(|here| !here.dir)?;
    let same = match &item.sha1 {
        _ if item.size.is_some_and(|size| size != before.size) => false,
        Some(sha1) => util::sha1_of(path).is_ok_and(|found| found.eq_ignore_ascii_case(sha1)),
        None => item.size.is_some() || finished,
    };
    // (changed while it was read: not what was read)
    let after = Local::at(path).filter(|here| !here.dir)?;
    Some((after, same && after == before))
}

/// What Drive's change stream ([`events`]) told a run.
struct Told {
    /// Where the stream is now: remembered once every folder it named was
    /// looked at.
    position: events::Position,
    /// The position is the one remembered: nothing to write.
    same: bool,
    /// The folders in which something changed: where they are here, and
    /// their ids.
    folders: Vec<(String, String)>,
    /// What changed before `position` is not told (the stream is read for
    /// the first time, or Drive no longer keeps that far back): every
    /// folder is looked at once more, when its turn comes.
    behind: bool,
    /// When the stream was asked (Unix seconds).
    at: i64,
}

/// What a run found to do.
#[derive(Default)]
struct Plan {
    /// Each after the steps for the folders above it.
    steps: Vec<Step>,
    fetch: Vec<Fetch>,
    /// Remembered items (where they are here) that the listing of their
    /// folder no longer shows, nor any other listing of this run.
    missing: BTreeSet<String>,
    /// What is held instead of removed.
    holds: Vec<HeldItem>,
    /// Folders that are new on Drive: id → where they will be here.
    planned: HashMap<String, String>,
    /// Folders (ids) that are not here: nothing in them is.
    absent: HashSet<String>,
    /// Folders (ids) whose listing told everything: every name could be read.
    clear: HashSet<String>,
    /// Folders (ids) in which not everything could be told or done. They are
    /// looked at again by the next sync.
    trouble: BTreeSet<String>,
    /// Folders (ids) an item was moved into or out of here, as on Drive:
    /// Drive's totals for them are not the ones remembered.
    worked: BTreeSet<String>,
    /// What was deleted here while Drive still has it as it was here: it
    /// goes to Drive's trash.
    gone: Vec<GoneHere>,
    /// Remembered items (where they were here) that are gone from here and
    /// that this run does not make or fetch again, with everything below
    /// them: they go to Drive's trash, or wait for the person's word.
    left: BTreeSet<String>,
}

/// A remembered item that was deleted here, and that Drive still has as it
/// was here.
#[derive(Debug, Clone)]
struct GoneHere {
    uid: String,
    /// Where it was here.
    path: String,
    dir: bool,
    /// How many files it stands for.
    files: u64,
    /// The person said yes to it.
    approved: bool,
    /// The folder it was in is not the one that was remembered: asked
    /// about, however few files it stands for.
    ask: bool,
}

/// Whether Drive has a deleted item as it was here.
enum AsItWas {
    Yes,
    /// Drive has something in it that was not here; what, in words.
    No(String),
    /// It could not be told this time; why.
    Unknown(String),
}

/// The remembered items Drive deleted, by id.
#[derive(Default)]
struct Removal {
    /// The topmost of them, each with how it was deleted.
    tops: Vec<(String, &'static str)>,
    /// Every one of them: the topmost and, for a folder, each item in it
    /// that Drive confirmed for itself.
    confirmed: HashSet<String>,
}

/// What is in a local folder that is to go.
#[derive(Default)]
struct Inside {
    /// The files that go, and the folders they are in (each after the one
    /// it lies in).
    files: Vec<String>,
    dirs: Vec<String>,
    /// Files that stay: changed here, new here, or never synced.
    stays: Vec<String>,
    /// Something else is in it (a link, a folder Drive did not delete).
    odd: bool,
}

fn look_inside(root: &Path, rel: &str, goes: &dyn Fn(&str, &Local) -> bool, dir_goes: &dyn Fn(&str) -> bool) -> std::io::Result<Inside> {
    let mut inside = Inside { dirs: vec![rel.to_string()], ..Inside::default() };
    let mut stack = vec![rel.to_string()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                inside.odd = true;
                continue;
            };
            let path = links::join(&dir, name);
            let md = fs::symlink_metadata(entry.path())?;
            if md.is_dir() {
                if dir_goes(&path) {
                    inside.dirs.push(path.clone());
                    stack.push(path);
                } else {
                    inside.odd = true;
                }
            } else if !md.is_file() {
                inside.odd = true;
            } else if goes(&path, &Local::of(&md)) {
                inside.files.push(path);
            } else if name != ".directory" {
                // (the folder's own view settings go or stay with the folder)
                inside.stays.push(path);
            }
        }
    }
    Ok(inside)
}

/// Another name for a file or folder whose own name Drive uses for
/// something else: `name (kept apart <when>)`, before the extension.
fn apart_name(name: &str, when: &str, again: u32, dir: bool) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if !dir && dot > 0 && name.len() - dot <= 12 => name.split_at(dot),
        _ => (name, ""),
    };
    let tag = if again == 0 { format!(" (kept apart {when})") } else { format!(" (kept apart {when} {again})") };
    let mut room = 255usize.saturating_sub(tag.len() + ext.len()).min(stem.len());
    while !stem.is_char_boundary(room) {
        room -= 1;
    }
    format!("{}{tag}{ext}", &stem[..room])
}

/// An item that was put aside for a moment (see [`PairRun::make_room`]).
struct Parked {
    uid: String,
    /// Where it was, and where it was put.
    was: String,
    at: String,
}

/// What carrying out the steps of a plan keeps track of.
#[derive(Default)]
struct Placing {
    /// The items still to be given their place, and how many steps each has
    /// left: what is in the way of one may be another of them.
    waiting: HashMap<String, usize>,
    parked: Vec<Parked>,
    /// The local paths that were changed since what is remembered was last
    /// written.
    touched: Vec<String>,
}

/// What this pass keeps for the rest of a run.
#[derive(Default)]
pub(super) struct Changes {
    /// What is remembered about the pair; `None` when this pass does not run.
    pub(super) links: Option<Links>,
    /// Paths the uploads of this run leave alone, with everything below
    /// them: what is there is not (or not for sure) at that place on Drive,
    /// and an upload goes by the path. A rename could not be carried out on
    /// either side, or Drive could not be asked.
    frozen: BTreeSet<String>,
    /// Remembered paths that were renamed here, while Drive could not be
    /// renamed yet: they are not fetched back.
    waiting_here: BTreeSet<String>,
    /// Held removals (the items' ids) the person said yes to.
    approved: BTreeSet<String>,
    /// Whether Drive answers for an id that exists (asked once a run).
    ids_ok: Option<bool>,
    /// Something was renamed, moved or made on Drive by this run.
    changed_drive: bool,
    /// How many log lines of each kind were written.
    notes: BTreeMap<&'static str, usize>,
    /// The files handed to the upload, as they were when that was decided.
    sending: HashMap<PathBuf, Local>,
    /// Files that were sent as a new version of an item Drive had already:
    /// after the upload it is checked that the item still was at that place.
    resent: BTreeSet<String>,
    /// What the uploads added below each folder (where it is here): Drive's
    /// totals for it before, and the number of new items.
    added: BTreeMap<String, (Option<Totals>, u64)>,
    /// When a dry run last said how far its look at Drive is.
    said: Option<Instant>,
    /// How many files this run found to hold.
    held_new: u64,
    /// How many of those were deleted here (and are still on Drive).
    held_new_gone: u64,
    adopted: usize,
    renamed_here: usize,
    renamed_on_drive: usize,
    trashed: usize,
    /// Files moved to Drive's trash because they were deleted here.
    trashed_on_drive: u64,
    kept: usize,
}

impl PairRun<'_> {
    fn local_of(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.local.clone()
        } else {
            self.local.join(rel)
        }
    }

    /// Writes a line to the log, unless many of its kind were written already.
    fn note(&mut self, kind: &'static str, msg: String) {
        let count = self.changes.notes.entry(kind).or_insert(0);
        *count += 1;
        if *count <= LOG_LINES {
            self.log(&format!("  {msg}"));
        }
    }

    /// Lists on the Activity page what this pass did with an item other
    /// than fetching or sending it. `to_drive`: carried over to Drive
    /// (else: done here, as on Drive). `was`: where it was before.
    fn acted(&self, action: recent::Action, to_drive: bool, path: &str, was: Option<&str>) {
        let abs = self.local_of(path);
        let size = match action {
            recent::Action::Trashed => 0,
            _ => Local::at(&abs).filter(|here| !here.dir).map_or(0, |here| here.size),
        };
        let item = recent::Item {
            remote: self.remote_of(&abs),
            path: abs,
            uploaded: to_drive,
            size,
            time: now_secs(),
            action,
            was: was.map(|was| self.local_of(was)).unwrap_or_default(),
        };
        recent::record(&self.engine.state_dir, vec![item]);
    }

    /// Renamed (the same folder) or moved.
    fn placed(&self, to_drive: bool, from: &str, to: &str) {
        let action = if links::parent_of(from) == links::parent_of(to) { recent::Action::Renamed } else { recent::Action::Moved };
        self.acted(action, to_drive, to, Some(from));
    }

    fn notes_done(&mut self) {
        for (kind, count) in std::mem::take(&mut self.changes.notes) {
            if count > LOG_LINES {
                self.log(&format!("  … and {} more ({kind})", count - LOG_LINES));
            }
        }
    }

    fn save_links(&self, links: &Links) -> CliResult<()> {
        if self.engine.dry_run {
            return Ok(());
        }
        links.save(&self.state).map_err(|e| CliError::Io(format!("cannot write {}: {e}", self.state.join(links::LINKS_FILE).display())))
    }

    /// Writes what is held, for the window and the command line. Before
    /// what is remembered: a file must never count as looked at while its
    /// being held is not on disk.
    fn save_held(&self, links: &Links) -> CliResult<()> {
        if self.engine.dry_run {
            return Ok(());
        }
        links.held_view().save(&self.state).map_err(|e| CliError::Io(format!("cannot write {}: {e}", self.state.join(links::HELD_FILE).display())))
    }

    /// The id of the Drive folder that is here at `path`, for the notes
    /// about folders; empty if it has none.
    fn folder_id(links: &Links, path: &str) -> String {
        links.folder_uid(path).unwrap_or_default().to_string()
    }

    /// The synced files at or below `rel`, as paths relative to the local folder.
    fn synced_files(&self, rel: &str) -> Vec<String> {
        let mut found = Vec::new();
        let top = self.local_of(rel);
        match fs::symlink_metadata(&top) {
            Ok(md) if md.is_file() => return vec![rel.to_string()],
            Ok(md) if md.is_dir() => {}
            _ => return found,
        }
        let mut stack = vec![rel.to_string()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(self.local_of(&dir)) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let (Some(text), Ok(md)) = (name.to_str(), fs::symlink_metadata(entry.path())) else { continue };
                if md.is_dir() {
                    if !self.filter.excluded(text) {
                        stack.push(links::join(&dir, text));
                    }
                } else if md.is_file() && self.filter.wanted(&name) {
                    found.push(links::join(&dir, text));
                }
            }
        }
        found
    }

    /// Syncs deletions, renames, moves and what is new on Drive (see the
    /// module text). Returns whether the local folder is known to be free of
    /// partial files afterwards; `None` if this pair cannot be synced this
    /// way, because Proton's program does not find items by their id: the
    /// older passes run instead.
    pub(super) fn linked_pass(&mut self) -> CliResult<Option<bool>> {
        let engine = self.engine;
        let no_ids = self.state.join(NO_IDS_FILE);
        if util::mtime_secs(&no_ids).is_some_and(|at| (0..FULL_WALK_SECS).contains(&(now_secs() - at))) && !self.state.join(links::LINKS_FILE).exists() {
            return Ok(None);
        }
        if engine.dry_run {
            if util::mtime_secs(&self.marker()).is_some() {
                return Err(CliError::Failed("an interrupted download has to be checked first: run a sync".into()));
            }
        } else if !self.resolve_marker()? {
            return Ok(Some(false));
        }
        let folder = self.local.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.publish_progress("check", &folder, LOOKING_FOR_CHANGES.to_string(), None);

        // The Drive folder itself, its totals and Drive's trash: three
        // requests, asked at the same time.
        enum First {
            Root(CliResult<Value>),
            Totals(CliResult<Option<Totals>>),
            Trash(CliResult<Vec<Value>>),
        }
        let remote = self.remote.clone();
        let (mut root, mut root_first, mut trash) = (None, None, None);
        let ask = |what: u8| match what {
            0 => First::Root(retry(engine.cancel, || engine.cli.info(&remote))),
            1 => First::Totals(read_totals(engine.cli, engine.cancel, &remote)),
            _ => First::Trash(retry(engine.cancel, || engine.cli.list(TRASH))),
        };
        in_parallel(vec![0u8, 1, 2], 3, ask, |answer| {
            match answer {
                First::Root(answer) => root = Some(answer),
                First::Totals(answer) => root_first = Some(answer),
                First::Trash(answer) => trash = Some(answer),
            }
            true
        });
        let (Some(root), Some(root_first), Some(trash)) = (root, root_first, trash) else {
            return Err(if engine.cancel.is_cancelled() { CliError::Cancelled } else { CliError::Io("Drive could not be asked".into()) });
        };
        let root = root?;
        let mut root_now = root_first?;
        let Some(root_uid) = cli::node_uid(&root).map(str::to_string) else {
            return Err(CliError::BadOutput("the Drive folder has no id".into()));
        };
        // (what is in the trash: each item's id, and the id of the folder it was in)
        let in_trash: Option<BTreeMap<String, String>> = match trash {
            Ok(nodes) => Some(nodes.iter().filter_map(|node| Some((cli::node_uid(node)?.to_string(), cli::node_parent(node).unwrap_or_default().to_string()))).collect()),
            Err(err) if fatal(&err) => return Err(err),
            Err(err) => {
                self.log(&format!("  Drive's trash could not be listed ({}); what was moved there is found later", short(&err)));
                None
            }
        };
        let trashed: Option<HashSet<String>> = in_trash.as_ref().map(|items| items.keys().cloned().collect());

        // what is remembered; nothing of it is used for another folder
        let Some(identity) = links::folder_identity(&self.local) else {
            return Err(CliError::Io(format!("cannot read {}", self.local.display())));
        };
        let again = |run: &mut Self, why: &str| {
            run.log(&format!("{why}: every Drive folder is looked through once more, and nothing is removed because of what was remembered before"));
            if !engine.dry_run {
                let _ = fs::remove_file(run.state.join(links::DECISION_FILE));
            }
            Links::new(&run.exclude, &root_uid, identity)
        };
        let mut links = match Links::load(&self.state) {
            None => {
                if !self.ids_work_at_all()? {
                    self.log("Proton's program does not find items by their id: deletions, renames and moves are not synced");
                    if !engine.dry_run {
                        let _ = util::touch(&no_ids);
                    }
                    return Ok(None);
                }
                let _ = fs::remove_file(&no_ids);
                self.log("looking through every Drive folder once, to remember which item is which; from then on renames, moves and deletions are synced");
                if !engine.dry_run {
                    let _ = fs::remove_file(self.state.join(links::DECISION_FILE));
                }
                Links::new(&self.exclude, &root_uid, identity)
            }
            Some(links) if links.exclude != self.exclude => again(self, "the names that are not synced were changed"),
            Some(links) if links.root_uid != root_uid => again(self, "the Drive folder is not the one that was synced before"),
            Some(links) if (links.local_fs, links.local_ino) != identity => {
                let empty = fs::read_dir(&self.local).map(|mut inner| inner.next().is_none()).unwrap_or(true);
                if empty && !links.nodes.is_empty() {
                    return Err(CliError::Failed(format!(
                        "{} is empty, and it is not the folder that was synced before (was it replaced, or is its disk not connected?). Nothing was changed. To sync into it anyway, remove this folder pair and add it again.",
                        self.local.display()
                    )));
                }
                again(self, "the local folder is not the one that was synced before")
            }
            Some(links) => links,
        };
        let stamp = util::mtime_nanos(&self.stamp()).map(|at| at.clamp(0, i64::MAX as i128) as i64).unwrap_or(0);

        if !engine.dry_run {
            self.set_aside_unfinished(Some(&links));
            // what the person answered about held items is noted on them, and kept
            if links.answer(&links::take_answers(&self.state)) > 0 {
                self.save_held(&links)?;
                self.save_links(&links)?;
            }
        }
        let filter = self.filter.clone();
        let mut scan = links::scan(&self.local, &|name| !filter.excluded(name), &|name| filter.wanted(name))
            .map_err(|e| CliError::Io(format!("cannot read {}: {e}", self.local.display())))?;
        self.follow_held(&mut links, &scan);
        self.apply_decisions(&mut links, &mut scan)?;
        // what was renamed or moved here comes first: Drive is then looked at as it is afterwards
        self.follow_local(&mut links, &scan, trashed.as_ref())?;
        self.save_held(&links)?;
        self.save_links(&links)?;
        if self.changes.changed_drive {
            root_now = read_totals(engine.cli, engine.cancel, &remote)?;
        }
        // What left Drive's trash since the last sync without being deleted
        // for good was put back: the folder it was in is looked at. (Putting
        // back changes no total, like a rename.)
        // what Drive's change stream names: those folders are looked at
        let told = self.drive_events(&links)?;
        let mut back: Vec<String> = match &in_trash {
            Some(now) => links.trash.iter().filter(|(uid, _)| !now.contains_key(*uid)).filter_map(|(_, parent)| links.path_of(parent).map(str::to_string)).collect(),
            None => Vec::new(),
        };

        let now = now_secs();
        let full = self.state.join(links::FULL_LOOK_FILE).exists();
        if let Some(told) = &told {
            back.extend(told.folders.iter().map(|(path, _)| path.clone()));
        }
        // (with the stream telling what changes, the regular look at each folder is a safety net only)
        let walk = if told.is_some() { EVENTS_WALK_SECS } else { FULL_WALK_SECS };
        // A quick run (the watcher asked for it) looks only where something
        // is known to have changed. With the stream telling where that is on
        // Drive, Drive's totals are left to the regular runs to compare.
        let told_where = told.as_ref().is_some_and(|told| !told.behind);
        let jobs = self.jobs(&links, &scan, root_now, full, now, &back, walk, !engine.quick, !(engine.quick && told_where));
        let first_time = links.root_seen == 0;
        let expected = if first_time || full { scan.entries.values().filter(|here| here.dir).count() + 1 } else { 0 };
        let (seen, broke_off) = self.look(&links, &scan, jobs, &folder, expected);
        if seen.failed.len() > LOG_LINES {
            self.error(format!("{} more folder(s) could not be looked at on Drive", seen.failed.len() - LOG_LINES));
        }
        // nothing is sent into a folder that could not be looked at: Drive may have renamed or moved it
        self.changes.frozen.extend(seen.failed.iter().cloned());
        let mut plan = self.plan(&mut links, &scan, &seen, stamp);
        if let Some(err) = broke_off {
            // What was seen of each folder is kept, so that a long first
            // look goes on where it stopped; nothing is changed here.
            if !engine.dry_run {
                self.keep_what_was_seen(&mut links, &seen, &mut plan, now)?;
            }
            return Err(err);
        }
        let removal = self.settle(&mut links, &seen, trashed.as_ref(), &mut plan)?;
        self.settle_gone(&mut plan);
        if engine.dry_run {
            self.report(&mut links, &plan, &removal, now);
            self.changes.links = Some(links);
            return Ok(Some(true));
        }
        self.place_all(&mut links, &mut plan, &removal)?;
        self.save_held(&links)?;
        self.save_links(&links)?;
        self.remove_all(&mut links, &mut plan, &removal);
        self.hold_all(&mut links, &mut plan, now);
        self.save_held(&links)?;
        self.save_links(&links)?;
        self.trash_gone(&mut links, &mut plan)?;
        self.save_held(&links)?;
        self.save_links(&links)?;
        let clean = self.fetch_all(&mut links, &mut plan)?;
        self.remember(&mut links, &seen, &plan, root_now, full);
        if let Some(now) = in_trash {
            // (an item that left the trash is remembered until the folder it was in could be looked at)
            let looked = |parent: &String| seen.folders.contains_key(parent) && !plan.trouble.contains(parent);
            let waiting: Vec<(String, String)> =
                links.trash.iter().filter(|(uid, parent)| !now.contains_key(*uid) && links.path_of(parent).is_some() && !looked(parent)).map(|(uid, parent)| (uid.clone(), parent.clone())).collect();
            links.trash = now.into_iter().filter(|(_, parent)| links.path_of(parent).is_some()).chain(waiting).collect();
        }
        let position = told.and_then(|told| self.dealt_with(&mut links, &seen, &plan, told, full));
        self.save_links(&links)?;
        if let Some(position) = position {
            // (after what was remembered: a position that is not written is only asked from again)
            if let Err(e) = position.save(&self.state) {
                self.log(&format!("  could not note where Drive's change stream is: {e}"));
            }
        }
        // (what the older passes remembered about the Drive folders is out of date from here on)
        let _ = fs::remove_file(self.state.join(SEEN_FILE));
        self.sum_up(&links, first_time);
        self.changes.links = Some(links);
        Ok(Some(clean))
    }

    /// Whether this run syncs the pair by what is remembered of its items.
    pub(super) fn linked(&self) -> bool {
        self.changes.links.is_some()
    }

    /// What a download that was killed was writing (see [`FETCHING_FILE`]):
    /// set aside, unless it is remembered as whole. Drive's copy is fetched
    /// again. (`links`: what is remembered, if anything is.)
    fn set_aside_unfinished(&mut self, links: Option<&Links>) {
        let list = self.state.join(FETCHING_FILE);
        let Ok(text) = fs::read_to_string(&list) else { return };
        let paths: Vec<String> = serde_json::from_str(&text).unwrap_or_default();
        for rel in paths.iter().filter(|rel| rel.split('/').all(links::valid_name)) {
            let abs = self.local_of(rel);
            let Some(here) = Local::at(&abs).filter(|here| !here.dir) else { continue };
            if links.and_then(|links| links.get(rel)).is_none_or(|node| node.dir || !node.untouched(&here)) {
                self.set_aside(&abs);
            }
        }
        let _ = fs::remove_file(&list);
    }

    /// The pair is synced without following renames, moves and deletions
    /// (that was switched off, or it syncs one way now): what was remembered
    /// for it is forgotten. Drive changes meanwhile without being followed,
    /// so nothing may be removed later because of what was remembered before:
    /// when it is switched on again, every Drive folder is looked through
    /// once more, and what is here and not on Drive is asked about.
    pub(super) fn forget_linked(&mut self) {
        let names = [links::LINKS_FILE, links::HELD_FILE, crate::status::HELD_PATHS, links::DECISION_FILE, links::FULL_LOOK_FILE, FETCHING_FILE];
        if !names.iter().any(|name| self.state.join(name).exists()) {
            return;
        }
        // (a file that a killed sync was fetching is not left to be sent cut short)
        let links = Links::load(&self.state);
        self.set_aside_unfinished(links.as_ref());
        for name in names {
            let _ = fs::remove_file(self.state.join(name));
        }
        self.log("renames, moves and deletions are not synced for this folder now (switched off in the settings, or it syncs one way): what was remembered for them is forgotten");
    }

    /// Puts what this pass did into the run's outcome.
    pub(super) fn count_changes(&mut self) {
        let c = &self.changes;
        self.outcome.renamed = (c.renamed_here + c.renamed_on_drive) as u32;
        self.outcome.removed = c.trashed as u32;
        self.outcome.trashed_on_drive = c.trashed_on_drive as u32;
        self.outcome.held_new = c.held_new as u32;
        self.outcome.held_new_gone = c.held_new_gone as u32;
        self.outcome.held = links::Held::load(&self.state).waiting().map(|item| item.files.max(1)).sum::<u64>() as u32;
    }

    /// A dry run (see [`super::preview`]): what a sync would do now.
    pub(super) fn preview(mut self) -> PairOutcome {
        if !(self.direction.downloads() && self.direction.uploads()) {
            self.log("  this folder pair syncs one way only: nothing is renamed, moved or removed for it");
            self.outcome.ok = true;
            return self.outcome;
        }
        if !self.engine.moves {
            self.log("  syncing renames, moves and deletions is switched off in the settings: nothing is renamed, moved or removed");
            self.outcome.ok = true;
            return self.outcome;
        }
        if !self.stamp().exists() {
            self.log("  not synced completely yet: renames, moves and deletions are synced once it is");
            self.outcome.ok = true;
            return self.outcome;
        }
        // (the round a sync would go on with, without writing it down)
        self.round = Round::resume(Round::load(&self.state), now_secs());
        self.before = load_before(&self.state, &self.round);
        match self.linked_pass() {
            Ok(Some(_)) => {
                let (files, dirs) = self.changed_since(util::mtime_nanos(&self.stamp()));
                self.log(&format!("  it would then send {} file(s) and {} empty folder(s) to Drive", files.len(), dirs.len()));
                for path in files.iter().chain(&dirs).take(LOG_LINES) {
                    self.log(&format!("    {}", path.strip_prefix(&self.local).unwrap_or(path).display()));
                }
                if files.len() + dirs.len() > LOG_LINES {
                    self.log(&format!("    … and {} more", files.len() + dirs.len() - LOG_LINES));
                }
                self.outcome.ok = self.outcome.errors.is_empty();
            }
            Ok(None) => {}
            Err(err) => {
                self.outcome.auth_expired = err == CliError::NotLoggedIn;
                self.outcome.stopped = self.engine.cancel.is_cancelled();
                self.error(err.to_string());
            }
        }
        self.outcome
    }

    /// Whether Proton's program finds an item by its id: asked once, before
    /// anything is remembered about a pair.
    fn ids_work_at_all(&mut self) -> CliResult<bool> {
        let engine = self.engine;
        let nodes = retry(engine.cancel, || engine.cli.list(&self.remote))?;
        let Some(uid) = nodes.iter().find_map(cli::node_uid) else { return Ok(true) };
        Ok(matches!(ask_where(engine.cli, engine.cancel, uid)?, Where::At { .. }))
    }

    /// Whether Drive answers, in this run, for an id that exists: only then
    /// does "not found" for another id mean that the item was deleted.
    fn ids_work(&mut self, links: &Links, seen: &Seen) -> CliResult<bool> {
        if let Some(known) = self.changes.ids_ok {
            return Ok(known);
        }
        let engine = self.engine;
        // an item a listing of this run showed is there for sure
        let mut sure: Vec<String> = seen.folders.values().flat_map(|look| look.children.iter()).map(|child| child.uid.clone()).take(3).collect();
        if sure.is_empty() {
            sure = links.children("").filter(|(_, node)| !node.uid.is_empty()).map(|(_, node)| node.uid.clone()).take(3).collect();
        }
        let mut ok = false;
        for uid in sure {
            if matches!(ask_where(engine.cli, engine.cancel, &uid)?, Where::At { .. }) {
                ok = true;
                break;
            }
        }
        if !ok {
            self.log("  Drive does not answer for the id of an item that is there: nothing is removed here in this sync");
        }
        self.changes.ids_ok = Some(ok);
        Ok(ok)
    }

    /// A file that is held because it is merely not on Drive, and that was
    /// renamed or moved here since, is still that file: it is held where it
    /// is now (it must never go to Drive because it got another name). One
    /// that is gone is held no longer.
    fn follow_held(&mut self, links: &mut Links, scan: &Scan) {
        let mut gone = Vec::new();
        for at in 0..links.held.len() {
            let item = &links.held[at];
            if item.proven || scan.unknown(&item.path) {
                continue;
            }
            if item.gone_here {
                // deleted here: asked about for as long as it is gone from here and remembered
                if scan.entries.contains_key(&item.path) || links.get(&item.path).is_none() {
                    gone.push(item.path.clone());
                }
                continue;
            }
            if let Some(here) = scan.entries.get(&item.path).filter(|here| !here.dir) {
                // (a program that saves a file anew gives it another inode: it is the file at that place)
                links.held[at].ino = here.ino;
                continue;
            }
            let free = |path: &str, here: &Local| !here.dir && links.get(path).is_none() && !links.holds(path);
            let only = |found: Vec<&String>| match found[..] {
                [one] => Some(one.clone()),
                _ => None,
            };
            // the same file by its inode, or else by its size and date
            let by_ino = only(scan.entries.iter().filter(|(path, here)| item.ino != 0 && here.ino == item.ino && free(path, here)).map(|(path, _)| path).collect());
            let found = by_ino.or_else(|| only(scan.entries.iter().filter(|(path, here)| (here.size, here.mtime) == (item.size, item.mtime) && free(path, here)).map(|(path, _)| path).collect()));
            match found {
                Some(path) => links.held[at].path = path,
                None => gone.push(item.path.clone()),
            }
        }
        for path in gone {
            links.release(&path);
        }
    }

    /// Carries out what the person decided about the removals that are held.
    fn apply_decisions(&mut self, links: &mut Links, scan: &mut Scan) -> CliResult<()> {
        if self.engine.dry_run {
            return Ok(());
        }
        // (what was deleted here is carried out with the look at its folder: see `gone_here`)
        let decided: Vec<HeldItem> = links.held.iter().filter(|item| item.decision.is_some() && !item.gone_here).cloned().collect();
        if decided.is_empty() {
            return Ok(());
        }
        // keep: it stays here and goes to Drive again
        for item in decided.iter().filter(|item| item.decision == Some(Decision::Keep)) {
            links.forget(&item.path); // (what was remembered was Drive's item, which is gone)
            for file in self.synced_files(&item.path) {
                links.resend.insert(file);
            }
            links.release(&item.path);
            self.changes.kept += 1;
            self.note("kept", format!("kept here, and sent to Drive again: {}", item.path));
        }
        // remove what Drive deleted: Drive is asked about each once more, with everything else it no longer shows
        for item in decided.iter().filter(|item| item.decision == Some(Decision::Remove) && item.proven) {
            match links.get(&item.path).map(|node| node.uid.clone()) {
                Some(uid) if !uid.is_empty() => {
                    self.changes.approved.insert(uid);
                }
                _ => links.release(&item.path),
            }
        }
        // remove what is merely not on Drive: only if that is still so, and the file is what it was
        let mut by_folder: BTreeMap<String, Vec<&HeldItem>> = BTreeMap::new();
        for item in decided.iter().filter(|item| item.decision == Some(Decision::Remove) && !item.proven) {
            by_folder.entry(links::parent_of(&item.path).to_string()).or_default().push(item);
        }
        let engine = self.engine;
        for (folder, items) in by_folder {
            let address = match links.folder_uid(&folder) {
                Some(uid) if !folder.is_empty() => cli::uid_path(uid),
                _ => cli::remote_path(&self.remote, Path::new(&folder)),
            };
            if engine.cancel.is_cancelled() {
                return Err(CliError::Cancelled);
            }
            // the names Drive has in that folder now (none, if it does not have the folder)
            let listed: Vec<Option<Remote>> = match retry(engine.cancel, || engine.cli.list(&address)) {
                Ok(nodes) => nodes.iter().map(Remote::parse).collect(),
                Err(CliError::Failed(text)) if cli::is_missing_node(&text) => Vec::new(),
                Err(err) if fatal(&err) => return Err(err),
                Err(err) => {
                    self.log(&format!("  could not ask Drive about {folder} ({}); what is held there waits for the next sync", short(&err)));
                    continue;
                }
            };
            // (an item that cannot be told apart could be the very file)
            if listed.iter().any(|child| child.as_ref().is_none_or(|child| child.name.is_none())) {
                self.log(&format!("  Drive has an item in {folder} whose name cannot be read; what is held there stays"));
                continue;
            }
            let on_drive: Vec<Remote> = listed.into_iter().flatten().filter(|child| !child.trashed).collect();
            for item in items {
                let name = links::name_of(&item.path);
                let abs = self.local_of(&item.path);
                let here = Local::at(&abs).filter(|here| !here.dir);
                if on_drive.iter().any(|child| child.name.as_deref() == Some(name)) {
                    // Drive has something of that name after all: nothing is
                    // removed. It stays held until the look at its folder,
                    // which this run takes up again, finds the two to be one.
                    if let Some(held) = links.held.iter_mut().find(|held| held.path == item.path) {
                        held.decision = None;
                    }
                    links.set_seen(&folder, 0);
                    self.note("kept", format!("{} is on Drive again: it stays here", item.path));
                    continue;
                }
                match here {
                    None => links.release(&item.path),
                    Some(here) if here.size == item.size && here.mtime == item.mtime => match trash::put_into(&abs, engine.trash_home.as_deref()) {
                        Ok(_) => {
                            links.release(&item.path);
                            links.resend.remove(&item.path);
                            scan.entries.remove(&item.path);
                            self.changes.trashed += 1;
                            self.note("removed", format!("moved to the trash (no longer on Drive): {}", item.path));
                            self.acted(recent::Action::Trashed, false, &item.path, None);
                            // a folder that was only here and is empty now goes as well
                            let mut dir = links::parent_of(&item.path).to_string();
                            while !dir.is_empty() && links.get(&dir).is_none() && fs::remove_dir(self.local_of(&dir)).is_ok() {
                                scan.entries.remove(&dir);
                                dir = links::parent_of(&dir).to_string();
                            }
                        }
                        Err(err) => self.error(format!("could not move {} to the trash: {err}", item.path)),
                    },
                    Some(here) => {
                        // it changed since the person was asked: asked again, about the file as it is now
                        if let Some(held) = links.held.iter_mut().find(|held| held.path == item.path) {
                            (held.size, held.mtime, held.ino, held.decision) = (here.size, here.mtime, here.ino, None);
                        }
                        self.note("kept", format!("{} changed since you were asked: it stays until you decide again", item.path));
                    }
                }
            }
        }
        self.save_held(links)?;
        self.save_links(links)
    }

    /// Renames and moves on Drive what was renamed or moved here.
    fn follow_local(&mut self, links: &mut Links, scan: &Scan, trashed: Option<&HashSet<String>>) -> CliResult<()> {
        let mut tried: HashSet<(String, String)> = HashSet::new();
        // (a folder first, then what was renamed inside it)
        for _ in 0..8 {
            let pairs: Vec<(String, String)> = links::local_moves(links, scan).into_iter().filter(|pair| !tried.contains(pair)).collect();
            if pairs.is_empty() {
                break;
            }
            for (old, new) in pairs {
                tried.insert((old.clone(), new.clone()));
                self.follow_one(links, scan, &old, &new, trashed)?;
            }
        }
        Ok(())
    }

    /// The item remembered at `old` is at `new` now: Drive follows.
    /// `trashed`: the ids of what is in Drive's trash, if that could be listed.
    fn follow_one(&mut self, links: &mut Links, scan: &Scan, old: &str, new: &str, trashed: Option<&HashSet<String>>) -> CliResult<()> {
        let engine = self.engine;
        let Some(node) = links.get(old).cloned() else { return Ok(()) };
        // not this time: it stays as it is on Drive, is not fetched back, and is not sent as something new
        let wait = |run: &mut Self| {
            run.changes.waiting_here.insert(old.to_string());
            run.changes.frozen.insert(new.to_string());
        };
        // remembered where it is now; a file that is still what Drive has stays that
        let rekey = |links: &mut Links| {
            if !links.rename(old, new) {
                return false;
            }
            if let (Some(node), Some(here)) = (links.get_mut(new), scan.entries.get(new)) {
                if !node.dir && node.same_content(here) {
                    node.changed = here.changed;
                }
                node.ino = here.ino;
            }
            true
        };
        if engine.dry_run {
            self.note("renamed on Drive", format!("would be renamed on Drive as here: {old} -> {new}"));
            wait(self);
            return Ok(());
        }
        let mut uid = node.uid.clone();
        if uid.is_empty() {
            // sent from here before its id was known: found by its path
            match retry(engine.cancel, || engine.cli.info(&cli::remote_path(&self.remote, Path::new(old)))) {
                Ok(found) => match cli::node_uid(&found) {
                    Some(found) => {
                        uid = found.to_string();
                        links.set_uid(old, &uid);
                    }
                    None => {
                        wait(self);
                        return Ok(());
                    }
                },
                Err(CliError::Failed(text)) if cli::is_missing_node(&text) => {
                    // Drive does not have it: what is here is sent as something new
                    links.forget(old);
                    return Ok(());
                }
                Err(err) if fatal(&err) => return Err(err),
                Err(_) => {
                    wait(self);
                    return Ok(());
                }
            }
        }
        let (parent, name) = match ask_where(engine.cli, engine.cancel, &uid)? {
            Where::At { parent, name: Some(name) } => (parent, name),
            Where::Gone | Where::Trashed => {
                // deleted on Drive and renamed here: it stays here, as something new
                links.forget(old);
                for file in self.synced_files(new) {
                    links.resend.insert(file);
                }
                self.note("kept", format!("{old} was deleted on Drive and renamed here to {new}: it stays, and is sent to Drive again"));
                return Ok(());
            }
            Where::At { name: None, .. } => {
                wait(self);
                return Ok(());
            }
            Where::Unknown(why) => {
                self.error(format!("could not ask Drive about {old}, which was renamed here to {new}: {why}"));
                wait(self);
                return Ok(());
            }
        };
        // Drive has it in a folder that is in Drive's trash (the folder itself, or one above it)
        let in_trashed_folder = trashed.is_some_and(|trashed| {
            let mut above = links.path_of(&parent).map(str::to_string);
            let mut found = trashed.contains(&parent);
            while let Some(path) = above.filter(|path| !found && !path.is_empty()) {
                found = links.get(&path).is_some_and(|node| trashed.contains(&node.uid));
                above = Some(links::parent_of(&path).to_string());
            }
            found
        });
        if in_trashed_folder {
            // deleted on Drive with its folder, and renamed here: it stays here, as something new
            links.forget(old);
            for file in self.synced_files(new) {
                links.resend.insert(file);
            }
            self.note("kept", format!("{old} is in a folder that was moved to Drive's trash, and was renamed here to {new}: it stays, and is sent to Drive again"));
            return Ok(());
        }
        let at = |links: &Links, path: &str| links.folder_uid(links::parent_of(path)) == Some(parent.as_str()) && name == links::name_of(path);
        if at(links, new) {
            rekey(links); // Drive has it there already
            return Ok(());
        }
        if !at(links, old) {
            // renamed or moved on Drive as well: Drive's place wins, when its folder there is looked at
            rekey(links);
            links.forget_totals(links::parent_of(new));
            self.note("renamed on Drive", format!("{old} was renamed here to {new}, and on Drive as well: Drive's name is taken over"));
            return Ok(());
        }
        // the folder it goes to
        let target = match links.folder_uid(links::parent_of(new)).map(str::to_string) {
            Some(target) => target,
            None => match self.make_drive_folder(links, scan, links::parent_of(new))? {
                Some(target) => target,
                None => {
                    wait(self);
                    return Ok(());
                }
            },
        };
        let address = cli::uid_path(&uid);
        if target != parent {
            let target_address = if links.root_uid == target { self.remote.clone() } else { cli::uid_path(&target) };
            match engine.cli.move_to(&address, &target_address) {
                Ok(()) => self.changes.changed_drive = true,
                Err(CliError::Failed(text)) if cli::is_name_taken(&text) => {
                    // Drive has another item of that name there: this one stays where it is on Drive
                    // and comes back from there; what is here goes up as something new
                    links.forget(old);
                    self.note("kept", format!("{old} was moved here to {new}, where Drive has another item of that name: Drive's copy stays where it was"));
                    return Ok(());
                }
                Err(err) if fatal(&err) => return Err(err),
                Err(err) => {
                    self.error(format!("could not move {old} to {new} on Drive: {}", short(&err)));
                    wait(self);
                    return Ok(());
                }
            }
        }
        if name != links::name_of(new) {
            match engine.cli.rename(&address, links::name_of(new)) {
                Ok(()) => self.changes.changed_drive = true,
                Err(err) if fatal(&err) => return Err(err),
                Err(err) => {
                    let taken = matches!(&err, CliError::Failed(text) if cli::is_name_taken(text));
                    if target == parent {
                        if taken {
                            // the new name is taken on Drive: Drive keeps the old one, and what is here goes up as something new
                            links.forget(old);
                            self.note("kept", format!("{old} was renamed here to {new}, a name Drive uses for another item: Drive's copy keeps its name"));
                            return Ok(());
                        }
                        self.error(format!("could not rename {old} to {new} on Drive: {}", short(&err)));
                        wait(self);
                        return Ok(());
                    }
                    // moved, but not renamed: Drive's name is taken over when its folder is looked at
                    self.note("renamed on Drive", format!("{old} was moved on Drive as here, but could not be renamed to {new} there ({})", short(&err)));
                }
            }
        }
        if rekey(links) {
            self.changes.renamed_on_drive += 1;
            self.note("renamed on Drive", format!("renamed on Drive as here: {old} -> {new}"));
            self.placed(true, old, new);
        }
        // (a move changes the totals of both folders; they are read again)
        links.forget_totals(links::parent_of(old));
        links.forget_totals(links::parent_of(new));
        Ok(())
    }

    /// Makes the Drive folder for the local folder `path`, which is new
    /// here, and the ones above it that Drive lacks. Returns its id, or
    /// `None` if that is left to the next sync.
    fn make_drive_folder(&mut self, links: &mut Links, scan: &Scan, path: &str) -> CliResult<Option<String>> {
        if let Some(uid) = links.folder_uid(path) {
            return Ok(Some(uid.to_string()));
        }
        let Some(here) = scan.entries.get(path).filter(|here| here.dir).copied() else { return Ok(None) };
        if path.is_empty() || links.get(path).is_some() {
            return Ok(None); // (sent from here, id not learned yet: the next look learns it)
        }
        let engine = self.engine;
        let Some(above) = self.make_drive_folder(links, scan, links::parent_of(path))? else { return Ok(None) };
        let address = if links.root_uid == above { self.remote.clone() } else { cli::uid_path(&above) };
        match engine.cli.make_folder(&address, links::name_of(path)) {
            Ok(node) => match cli::node_uid(&node) {
                // (made, though Drive did not tell its id: found when its folder is looked at)
                None => {
                    self.changes.changed_drive = true;
                    links.forget_totals(links::parent_of(path));
                    Ok(None)
                }
                Some(uid) => {
                    // made just now: Drive has nothing in it
                    self.changes.changed_drive = true;
                    links.insert(path, Node { seen: now_secs(), ..Node::folder(uid, Some(&here)) });
                    links.forget_totals(links::parent_of(path));
                    Ok(Some(uid.to_string()))
                }
            },
            Err(err) if fatal(&err) => Err(err),
            Err(err) => {
                // (a folder of that name is there already: it is taken over when its folder is looked at)
                self.log(&format!("  could not make the folder {path} on Drive ({}); tried again by the next sync", short(&err)));
                links.forget_totals(links::parent_of(path));
                Ok(None)
            }
        }
    }

    /// Asks the events helper what changed on Drive since the last sync
    /// that dealt with it. `None` when the stream is not used or cannot be
    /// read now: Drive is then looked at as without it.
    fn drive_events(&mut self, links: &Links) -> CliResult<Option<Told>> {
        let engine = self.engine;
        let Some(helper) = engine.events else { return Ok(None) };
        let at = now_secs();
        // (a position in another tree is one of another account)
        let known = events::Position::load(&self.state).filter(|known| events::in_scope(&links.root_uid, &known.scope));
        let batch = helper.list(known.as_ref().map(|known| known.id.as_str()));
        if engine.cancel.is_cancelled() {
            return Err(CliError::Cancelled);
        }
        let batch = match batch {
            Ok(batch) => {
                events::note_signed_out(&engine.state_dir, false);
                batch
            }
            Err(CliError::NotLoggedIn) => {
                events::note_signed_out(&engine.state_dir, true);
                self.log("  the events helper is not signed in: what changed on Drive is found by looking at Drive, as without it");
                return Ok(None);
            }
            Err(err) => {
                self.log(&format!("  Drive's change stream could not be read ({}); Drive is looked at as without it", short(&err)));
                return Ok(None);
            }
        };
        if batch.removed || !events::in_scope(&links.root_uid, &batch.scope) {
            self.log("  the events helper does not see this Drive folder (is it signed in to another account?); Drive is looked at as without it");
            if !engine.dry_run {
                events::Position::forget(&self.state);
            }
            return Ok(None);
        }
        let behind = known.is_none() || batch.refresh;
        let folders: Vec<(String, String)> = if behind { Vec::new() } else { batch.folders(links).into_iter().map(|path| (Self::folder_id(links, &path), path)).map(|(uid, path)| (path, uid)).collect() };
        if known.is_none() {
            self.log("  Drive's change stream is read from now on: what changes on Drive is told at once. Every Drive folder is looked at once more, a part of them in each of the next syncs");
        } else if batch.refresh {
            self.log("  Drive no longer tells what changed since the last sync: every Drive folder is looked at once more, a part of them in each of the next syncs");
        } else if !batch.events.is_empty() {
            self.log(&format!("  Drive tells of {} change(s), in {} folder(s) here", batch.events.len(), folders.len()));
        }
        let same = known.as_ref().is_some_and(|known| known.id == batch.latest && known.scope == batch.scope);
        Ok(Some(Told { position: events::Position { scope: batch.scope, id: batch.latest }, same, folders, behind, at }))
    }

    /// After the look at Drive and what followed from it: the position in
    /// the change stream to remember now, if every folder the stream named
    /// was looked at and nothing in it is left open. Otherwise the next
    /// sync is told about the same changes again.
    fn dealt_with(&mut self, links: &mut Links, seen: &Seen, plan: &Plan, told: Told, full: bool) -> Option<events::Position> {
        let whole = full && seen.failed.is_empty() && plan.trouble.is_empty();
        let looked = |(path, uid): &(String, String)| {
            !seen.failed.contains(path) && !plan.trouble.contains(uid) && (seen.folders.contains_key(uid) || seen.gone.iter().any(|(gone, _)| gone == uid))
        };
        if !whole && !told.folders.iter().all(looked) {
            self.log("  not every folder Drive named could be looked at: the next sync asks about them again");
            return None;
        }
        if told.behind {
            // (what was looked at after the stream was asked is as the stream will tell from here on)
            links.age_looks(told.at - EVENTS_WALK_SECS, told.at);
        }
        (!told.same).then_some(told.position)
    }

    /// The Drive folders this run looks at. `walk`: after how many seconds
    /// a folder is looked at again whatever Drive's totals say; `rotate`:
    /// whether this run takes its part of those folders; `totals`: whether
    /// it goes through the Drive folder when Drive's totals changed.
    #[allow(clippy::too_many_arguments)]
    fn jobs(&self, links: &Links, scan: &Scan, root_now: Option<Totals>, full: bool, now: i64, back: &[String], walk: i64, rotate: bool, totals: bool) -> Vec<Job> {
        let root = |reach| Job { uid: links.root_uid.clone(), path: String::new(), reach, ask: false, unless: None };
        if full {
            return vec![root(Reach::All)];
        }
        let mut wanted: BTreeMap<String, Reach> = BTreeMap::new();
        let mut want = |path: &str, reach: Reach| {
            let known = wanted.entry(path.to_string()).or_insert(reach);
            *known = (*known).max(reach);
        };
        // the whole Drive folder, if something was added to it or taken from it
        if links.root_seen == 0 || (totals && (root_now.is_none() || root_now != links.root_tot)) {
            want("", Reach::Changed);
        }
        for (path, node) in &links.nodes {
            // folders never looked at (everything in them is new to this sync)
            if node.dir && node.seen == 0 {
                want(path, Reach::All);
            }
            // and those that hold something whose id is not known yet
            if node.uid.is_empty() {
                want(links::parent_of(path), Reach::One);
            }
        }
        // the folders something may have been put back into from Drive's trash, and those Drive's change stream named
        for path in back {
            want(path, Reach::One);
        }
        // The folders something is gone from here: what Drive still has
        // goes to Drive's trash, or is fetched again. (Not what waits for
        // the person's word: nothing is to do about it until then.)
        for path in links::vanished(links, scan) {
            let asked = links.held_gone(&path).is_some_and(|item| item.decision.is_none());
            if !self.changes.waiting_here.contains(&path) && !asked {
                want(links::parent_of(&path), Reach::One);
            }
        }
        // The folders a file here waits to be sent to, and those above
        // them: a rename or a move on Drive is then found before the upload
        // would make the old name again. With changes in very many folders,
        // everything is looked through instead.
        if links.root_seen != 0 {
            let mut above: BTreeSet<&str> = BTreeSet::new();
            'files: for (path, here) in scan.entries.iter().filter(|(_, here)| !here.dir) {
                let waits = match links.get(path) {
                    Some(node) => !node.dir && !node.untouched(here),
                    None => true,
                };
                if !waits || links.holds(path) {
                    continue;
                }
                let mut dir = links::parent_of(path);
                loop {
                    let known = dir.is_empty() || links.get(dir).is_some_and(|node| node.dir);
                    // (the folders above one that is in the set are in it too)
                    if known && !above.insert(dir) {
                        break;
                    }
                    if above.len() > CHANGED_MAX {
                        break 'files;
                    }
                    if dir.is_empty() {
                        break;
                    }
                    dir = links::parent_of(dir);
                }
            }
            if above.len() > CHANGED_MAX {
                return vec![root(Reach::All)];
            }
            for dir in above {
                want(dir, Reach::One);
            }
        }
        // a part of the folders that were not looked at for a day: a rename or a move only shows in a look
        if rotate {
            let mut old: Vec<(i64, &str)> = links
                .folders()
                .filter_map(|path| {
                    let seen = links.seen(path);
                    (seen != 0 && (now - seen >= walk || seen > now)).then_some((seen, path))
                })
                .collect();
            old.sort_unstable();
            let parts = if walk == EVENTS_WALK_SECS { EVENTS_ROTATION_PARTS } else { ROTATION_PARTS };
            let most = links.folders().count().div_ceil(parts).max(ROTATION_MIN);
            for (_, path) in old.into_iter().take(most) {
                want(path, Reach::One);
            }
        }
        wanted
            .into_iter()
            .map(|(path, reach)| {
                let uid = if path.is_empty() { links.root_uid.clone() } else { links.folder_uid(&path).unwrap_or_default().to_string() };
                Job { uid, path, reach, ask: false, unless: None }
            })
            .collect()
    }

    /// Looks at Drive folders, several at a time: `jobs`, and the folders
    /// below them that their reach takes in. Returns what was seen and, if
    /// the look broke off, why. `expected`: about how many folders that is,
    /// if it can be told beforehand.
    fn look(&mut self, links: &Links, scan: &Scan, jobs: Vec<Job>, folder: &str, expected: usize) -> (Seen, Option<CliError>) {
        let mut seen = Seen::default();
        if jobs.is_empty() {
            return (seen, None);
        }
        let engine = self.engine;
        let (remote, filter) = (self.remote.clone(), self.filter.clone());
        let shared = LookShared { cli: engine.cli, cancel: engine.cancel, remote: &remote, filter: &filter, links, scan };
        let mut queued = HashMap::new();
        let mut first: Vec<Job> = jobs.into_iter().filter(|job| admits(&mut queued, job)).collect();
        first.reverse(); // the last one is taken first
        let mut total = first.len();
        let queue = Mutex::new(LookQueue { jobs: first, active: 0, stop: false, queued });
        let wake = Condvar::new();
        let (tx, rx) = mpsc::channel::<(CliResult<Found>, usize)>();
        let mut broke_off: Option<CliError> = None;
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
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shared.look(job)))
                        .unwrap_or_else(|_| Err(CliError::Io("the look at Drive broke off unexpectedly".to_string())));
                    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.active -= 1;
                    let message = match result {
                        Ok((found, next)) => {
                            let mut added = 0;
                            for job in next {
                                if admits(&mut q.queued, &job) {
                                    q.jobs.push(job);
                                    added += 1;
                                }
                            }
                            (Ok(found), added)
                        }
                        Err(err) => {
                            q.stop = true;
                            (Err(err), 0)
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
            for (message, added) in rx {
                total += added;
                match message {
                    Ok(Found::Folder(look)) => {
                        // (looked at twice: the look that went further tells more)
                        if !seen.folders.get(&look.uid).is_some_and(|known| known.reach > look.reach) {
                            seen.folders.insert(look.uid.clone(), look);
                        }
                    }
                    Ok(Found::Same) => {}
                    Ok(Found::Gone { uid, path }) => seen.gone.push((uid, path)),
                    Ok(Found::Failed { path, why }) => {
                        // Not in step until it could be looked at: the sync fails, and the next one tries again.
                        if seen.failed.len() < LOG_LINES {
                            self.error(format!("could not look at {} on Drive: {why}", if path.is_empty() { folder } else { &path }));
                        }
                        seen.failed.push(path);
                    }
                    Err(err) => {
                        broke_off.get_or_insert(err);
                        continue;
                    }
                }
                done += 1;
                if self.last_progress.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                    let of = total.max(expected).max(done);
                    self.publish_progress("check", folder, format!("folder {done} of {of}"), Some(done as f64 * 100.0 / of as f64));
                    if engine.dry_run && self.changes.said.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
                        self.changes.said = Some(Instant::now());
                        self.log(&format!("  looked at {done} of about {of} Drive folder(s)"));
                    }
                }
            }
        });
        (seen, broke_off)
    }

    /// Works out, from what was seen on Drive, what is to do here. What
    /// only has to be remembered (an item that is on both sides) is
    /// remembered right away.
    fn plan(&mut self, links: &mut Links, scan: &Scan, seen: &Seen, stamp: i64) -> Plan {
        let mut plan = Plan::default();
        // every item some listing of this run showed
        let shown: HashSet<&str> = seen.folders.values().flat_map(|look| look.children.iter()).map(|child| child.uid.as_str()).collect();
        for uid in seen.order() {
            if let Some(look) = seen.folders.get(&uid) {
                self.plan_folder(links, scan, seen, look, &shown, stamp, &mut plan);
            }
        }
        plan
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_folder(&mut self, links: &mut Links, scan: &Scan, seen: &Seen, look: &Looked, shown: &HashSet<&str>, stamp: i64, plan: &mut Plan) {
        // where the folder is here
        let known = links.path_of(&look.uid).map(str::to_string);
        let here = match (&known, plan.planned.get(&look.uid)) {
            (Some(path), _) => path.clone(),
            (None, Some(path)) => path.clone(),
            (None, None) => return, // (a folder that could not be given a place here)
        };
        // (in a folder that was deleted here, and is not made again by this run)
        if plan.left.iter().any(|top| links::at_or_below(&here, top)) {
            return;
        }
        let waits = |path: &str| self.changes.waiting_here.iter().any(|old| links::at_or_below(path, old));
        if scan.unknown(&here) || waits(&here) {
            if scan.unknown(&here) {
                self.note("unreadable", format!("{here} cannot be read here: nothing in it is touched"));
            }
            plan.trouble.insert(look.uid.clone());
            return;
        }
        let mut absent = plan.absent.contains(&look.uid);
        if !absent && known.is_some() && !here.is_empty() && !scan.entries.get(&here).is_some_and(|local| local.dir) {
            // gone from the local folder, and the folder it lies in was not looked at: it is made again
            plan.absent.insert(look.uid.clone());
            plan.steps.push(Step::Mkdir { uid: look.uid.clone() });
            absent = true;
        }
        let first_look = !absent && links.seen(&here) == 0;
        // The names Drive has in the folder. Where one cannot be read, or
        // two items share one, the listing does not tell what is missing.
        let mut names: HashMap<&str, usize> = HashMap::new();
        let mut clear = true;
        for child in &look.children {
            match child.name.as_deref() {
                Some(name) => *names.entry(name).or_default() += 1,
                None => clear = false,
            }
        }
        clear &= names.values().all(|count| *count == 1);
        for child in &look.children {
            let Some(name) = child.name.as_deref().filter(|name| names[name] == 1 && links::valid_name(name)) else { continue };
            let synced = if child.dir { !self.filter.excluded(name) } else { child.file && self.filter.wanted(OsStr::new(name)) };
            if synced {
                self.plan_child(links, scan, seen, look, &here, absent, first_look, child, name, stamp, plan);
            }
        }
        if !absent {
            // what is remembered in it and not listed any more
            let inner: Vec<(String, Node)> = links.children(&here).map(|(name, node)| (links::join(&here, name), node.clone())).collect();
            for (path, node) in inner {
                if !node.uid.is_empty() {
                    if !shown.contains(node.uid.as_str()) {
                        plan.missing.insert(path);
                    }
                    continue;
                }
                // Sent from here, and its id was never learned: Drive has
                // nothing under its name now. Nothing proves what became of
                // it, so a file that is here is held; a folder is forgotten,
                // and what is in it is sent again.
                if !clear || names.contains_key(links::name_of(&path)) {
                    continue;
                }
                let local = scan.entries.get(&path).filter(|local| !local.dir && !node.dir).copied();
                links.forget(&path);
                if let Some(local) = local {
                    plan.holds.push(HeldItem { path, files: 1, size: local.size, mtime: local.mtime, ino: local.ino, ..HeldItem::default() });
                }
            }
            // what is here and not on Drive, the first time the folder is looked at
            if clear && first_look {
                self.hold_unknown(links, scan, &here, &names, stamp, plan);
            }
        }
        if clear {
            plan.clear.insert(look.uid.clone());
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_child(&mut self, links: &mut Links, scan: &Scan, seen: &Seen, look: &Looked, here: &str, absent: bool, first_look: bool, child: &Remote, name: &str, stamp: i64, plan: &mut Plan) {
        let place = links::join(here, name);
        // new on Drive: a folder is made, a file is fetched
        let new = |plan: &mut Plan| {
            if child.dir {
                plan.planned.insert(child.uid.clone(), place.clone());
                plan.absent.insert(child.uid.clone());
                plan.steps.push(Step::Create { uid: child.uid.clone(), parent: look.uid.clone(), name: name.to_string() });
            } else {
                plan.fetch.push(Fetch::of(child, &look.uid, name));
            }
        };
        let current = match links.path_of(&child.uid) {
            Some(current) => current.to_string(),
            None if absent => return new(plan),
            None => match links.get(&place).map(|node| (node.uid.is_empty(), node.dir)) {
                // sent from here before its id was known: this is it
                Some((true, dir)) if dir == child.dir => {
                    links.set_uid(&place, &child.uid);
                    if let Some(node) = links.get_mut(&place).filter(|node| !node.dir && node.changed != 0 && child.size == Some(node.size)) {
                        node.rev = child.rev;
                    }
                    place.clone()
                }
                // Another item is remembered under this name: that one was
                // renamed, moved or deleted on Drive (which is looked at
                // for it), and this one takes the name after it.
                Some(_) => return new(plan),
                None => match scan.entries.get(&place) {
                    // On both sides under one name: one and the same from
                    // now on. Unless they are known to be two files: then
                    // Drive's is fetched, and what is here gets a name of
                    // its own first.
                    Some(local) if local.dir == child.dir => {
                        if !self.adopt(links, &place, child, local, stamp, first_look) {
                            new(plan);
                        }
                        return;
                    }
                    // nothing here (or something of another kind, which gets a name of its own first)
                    _ => return new(plan),
                },
            },
        };
        let Some(node) = links.get(&current) else { return };
        if node.dir != child.dir {
            plan.trouble.insert(look.uid.clone());
            return;
        }
        if current != place {
            plan.steps.push(Step::Place { uid: child.uid.clone(), parent: look.uid.clone(), name: name.to_string() });
        }
        if scan.unknown(&current) || self.changes.waiting_here.iter().any(|old| links::at_or_below(&current, old)) {
            return;
        }
        if let Some(local) = scan.entries.get(&current).filter(|local| local.dir == child.dir) {
            // (a file that is moved on Drive is looked at again in its new place)
            if !child.dir && current == place {
                self.newer_on_drive(links, &current, local, child, &look.uid, name, plan);
            }
            return;
        }
        // Gone from the local folder. Deleted here, with Drive still having
        // it as it was here: it goes to Drive's trash.
        if !absent && current == place && self.gone_here(links, scan, seen, look, here, &current, child, plan) {
            return;
        }
        // else what Drive still has is made or fetched again
        if child.dir {
            if plan.absent.insert(child.uid.clone()) {
                plan.steps.push(Step::Mkdir { uid: child.uid.clone() });
            }
        } else {
            plan.fetch.push(Fetch::of(child, &look.uid, name));
        }
    }

    /// The file `place` is here and on Drive, remembered as one and the same.
    /// If Drive has another version than the one that was here when they
    /// were last in step (it was edited on Drive), that version is fetched.
    #[allow(clippy::too_many_arguments)]
    fn newer_on_drive(&mut self, links: &mut Links, place: &str, local: &Local, child: &Remote, parent: &str, name: &str, plan: &mut Plan) {
        let Some(node) = links.get(place) else { return };
        // (not in step yet: it waits to be sent, and goes up as Drive's newest version)
        if node.dir || !child.file || node.uid != child.uid || node.changed == 0 || child.rev == 0 {
            return;
        }
        if node.rev == 0 {
            // Sent from here, and Drive's version of it not known by its id
            // yet: it is learned once Drive's version is the one here.
            if node.same_content(local) && self.same_as(place, local, child) == Some(true) {
                if let Some(node) = links.get_mut(place) {
                    node.rev = child.rev;
                }
            }
            return;
        }
        if node.rev != child.rev {
            plan.fetch.push(Fetch { newer: true, ..Fetch::of(child, parent, name) });
        }
    }

    /// Makes way for Drive's newer version of the file `rel`. Unchanged
    /// here since it was in step, the copy here is an older version of
    /// Drive's (which Drive keeps in its version history): it goes to the
    /// trash. Changed here as well, both are kept: what is here gets a name
    /// of its own and is sent to Drive too. False if neither could be done.
    fn make_way_for_newer(&mut self, links: &mut Links, rel: &str) -> bool {
        let abs = self.local_of(rel);
        let unchanged = match (links.get(rel), Local::at(&abs)) {
            (Some(node), Some(here)) => node.same_content(&here),
            _ => false,
        };
        if !unchanged {
            return self
                .rename_apart_saying(links, rel, |new| format!("{rel} changed here and on Drive: Drive's version is fetched, and what was here is now {new}, and is sent to Drive too"))
                .is_some();
        }
        match trash::put_into(&abs, self.engine.trash_home.as_deref()) {
            Ok(_) => {
                self.note("updated", format!("Drive has a newer version of {rel}: it is fetched, and the older copy here is in the trash"));
                true
            }
            Err(err) => {
                self.error(format!("could not move {rel} to the trash: {err}"));
                false
            }
        }
    }

    /// The remembered item at `current`, in the local folder `here`, is
    /// gone from here, and Drive lists it as `child` where it was. True if
    /// this run does not make or fetch it again: it was deleted here, and
    /// goes to Drive's trash (or waits for the person's word on that).
    /// False if it comes back from Drive: Drive's item is not what was
    /// here, the person said to fetch it again, or deletions here are not
    /// carried over to Drive.
    #[allow(clippy::too_many_arguments)]
    fn gone_here(&mut self, links: &mut Links, scan: &Scan, seen: &Seen, look: &Looked, here: &str, current: &str, child: &Remote, plan: &mut Plan) -> bool {
        // (something of another kind at its place is not a deletion: it gets a name of its own, as before)
        if !self.engine.config.trash_on_drive || scan.entries.contains_key(current) || fs::symlink_metadata(self.local_of(current)).is_ok() {
            return false;
        }
        let Some(node) = links.get(current).cloned() else { return false };
        let held = links.held_gone(current).cloned();
        // (asked about the folder it lies in: that folder's answer is for all of it)
        if held.as_ref().is_some_and(|item| item.path != current) {
            return match held.and_then(|item| item.decision) {
                Some(Decision::Keep) => false,
                _ => {
                    plan.left.insert(current.to_string());
                    true
                }
            };
        }
        let decision = held.as_ref().and_then(|item| item.decision);
        // the folder it was in is the one that was remembered?
        let folder_known = here.is_empty()
            || match (links.get(here), scan.entries.get(here)) {
                (Some(known), Some(now)) => known.ino == 0 || known.ino == now.ino,
                _ => false,
            };
        if decision.is_some() && !folder_known {
            // (asked, and answered: it is the folder from now on)
            if let (Some(known), Some(now)) = (links.get_mut(here), scan.entries.get(here)) {
                known.ino = now.ino;
            }
        }
        match decision {
            Some(Decision::Keep) => return false, // (held until it is here again)
            None if held.is_some() => {
                plan.left.insert(current.to_string());
                return true;
            }
            _ => {}
        }
        let as_it_was = if child.dir { Self::only_what_was_here(links, seen, &child.uid, current) } else { Self::file_as_it_was(&node, child, current) };
        match as_it_was {
            AsItWas::Yes => {}
            AsItWas::No(why) => {
                self.note("back", format!("{current} was deleted here, but {why}: it is fetched again"));
                links.release(current);
                return false;
            }
            AsItWas::Unknown(why) => {
                self.note("back", format!("{current} was deleted here, but {why}: left for the next sync"));
                plan.trouble.insert(look.uid.clone());
                plan.left.insert(current.to_string());
                return true;
            }
        }
        plan.left.insert(current.to_string());
        plan.gone.push(GoneHere {
            uid: child.uid.clone(),
            path: current.to_string(),
            dir: child.dir,
            files: links.files_at(current),
            approved: decision == Some(Decision::Remove),
            ask: !folder_known,
        });
        true
    }

    /// Whether Drive's file `child` is the one remembered as `node`, in the
    /// version that was here.
    fn file_as_it_was(node: &Node, child: &Remote, place: &str) -> AsItWas {
        if node.dir || child.dir || !child.file {
            return AsItWas::No(format!("Drive has something else at {place}"));
        }
        if node.changed == 0 {
            return AsItWas::No(format!("{place} was not in step with Drive"));
        }
        // the version that was here, or, where that is not known, a file of its size
        let same = if node.rev != 0 && !node.uid.is_empty() { node.rev == child.rev } else { child.size == Some(node.size) };
        if same {
            AsItWas::Yes
        } else {
            AsItWas::No(format!("Drive has a newer version of {place}"))
        }
    }

    /// Whether the Drive folder `uid`, remembered at `path` and gone from
    /// here, holds nothing but what was here: every item in it remembered,
    /// every file in the version that was here. (What Drive lacks of it was
    /// deleted on both sides.)
    fn only_what_was_here(links: &Links, seen: &Seen, uid: &str, path: &str) -> AsItWas {
        let mut open = vec![(uid.to_string(), path.to_string())];
        while let Some((uid, path)) = open.pop() {
            let Some(look) = seen.folders.get(&uid) else {
                return AsItWas::Unknown(format!("{path} could not be looked through on Drive"));
            };
            for child in &look.children {
                let Some(name) = child.name.as_deref() else {
                    return AsItWas::No(format!("Drive has an item in {path} whose name cannot be read"));
                };
                let place = links::join(&path, name);
                let Some(node) = links.get(&place).filter(|node| node.uid.is_empty() || node.uid == child.uid) else {
                    return AsItWas::No(format!("Drive has {place}, which was not here"));
                };
                match (node.dir, child.dir) {
                    (true, true) => open.push((child.uid.clone(), place)),
                    (false, false) => {
                        if let AsItWas::No(why) = Self::file_as_it_was(node, child, &place) {
                            return AsItWas::No(why);
                        }
                    }
                    _ => return AsItWas::No(format!("Drive has something else at {place}")),
                }
            }
        }
        AsItWas::Yes
    }

    /// Of what was deleted here: what goes to Drive's trash now, and what
    /// is held and asked about first (more files at once than the limit).
    fn settle_gone(&mut self, plan: &mut Plan) {
        let found = std::mem::take(&mut plan.gone);
        if found.is_empty() {
            return;
        }
        let limit = self.engine.removal_limit;
        let unasked: u64 = found.iter().filter(|item| !item.approved).map(|item| item.files.max(1)).sum();
        if unasked > limit {
            self.log(&format!("  {unasked} file(s) were deleted here: more than {limit} at once, so none is moved to Drive's trash until you say so"));
        }
        for item in found {
            if item.approved || (unasked <= limit && !item.ask) {
                plan.gone.push(item);
                continue;
            }
            if item.ask && unasked <= limit {
                self.log(&format!(
                    "  {} is gone from a folder that is not the one that was synced before (was it replaced, or is its disk not connected?): it is not moved to Drive's trash until you say so",
                    item.path
                ));
            }
            plan.holds.push(HeldItem { path: item.path, dir: item.dir, files: item.files.max(1), gone_here: true, ..HeldItem::default() });
        }
    }

    /// Moves to Drive's trash what was deleted here. Never deletes for
    /// good: Drive keeps what is in its trash until it is emptied there.
    fn trash_gone(&mut self, links: &mut Links, plan: &mut Plan) -> CliResult<()> {
        let engine = self.engine;
        for item in std::mem::take(&mut plan.gone) {
            if engine.cancel.is_cancelled() {
                return Err(CliError::Cancelled);
            }
            let above = Self::folder_id(links, links::parent_of(&item.path));
            // (moved, forgotten or replaced meanwhile)
            if links.get(&item.path).map(|node| node.uid.as_str()) != Some(item.uid.as_str()) {
                continue;
            }
            // something is at its place again: it is not deleted here after all
            if fs::symlink_metadata(self.local_of(&item.path)).is_ok() {
                links.release(&item.path);
                plan.trouble.insert(above);
                continue;
            }
            match engine.cli.trash(&cli::uid_path(&item.uid)) {
                Ok(()) => {}
                // (Drive does not have it any more: deleted on both sides)
                Err(CliError::Failed(text)) if cli::is_missing_node(&text) => {
                    links.forget(&item.path);
                    links.release(&item.path);
                    continue;
                }
                Err(err) if fatal(&err) => return Err(err),
                Err(err) => {
                    self.error(format!("could not move {} to Drive's trash: {}", item.path, short(&err)));
                    plan.trouble.insert(above);
                    continue;
                }
            }
            // (Drive's totals count what is in its trash too: they are what they were)
            links.forget(&item.path);
            links.release(&item.path);
            self.changes.changed_drive = true;
            self.changes.trashed_on_drive += item.files.max(1);
            let what = if item.dir { format!(" (folder, {} file(s))", item.files) } else { String::new() };
            self.note("to Drive's trash", format!("moved to Drive's trash (deleted here): {}{what}", item.path));
            self.acted(recent::Action::Trashed, true, &item.path, None);
        }
        Ok(())
    }

    /// Whether the local file at `place`, which is `local`, has the content
    /// of Drive's item; `None` if that cannot be told.
    fn same_as(&self, place: &str, local: &Local, child: &Remote) -> Option<bool> {
        if child.size.is_some_and(|size| size != local.size) {
            return Some(false);
        }
        let sha1 = child.sha1.as_deref()?;
        let path = self.local_of(place);
        let found = util::sha1_of(&path).ok()?;
        // (changed while it was read: not known)
        (Local::at(&path) == Some(*local)).then(|| found.eq_ignore_ascii_case(sha1))
    }

    /// An item that is on Drive and here under the same name, and of which
    /// nothing was remembered: it is one and the same from now on. Returns
    /// false, and remembers nothing, if the two are known to be different
    /// files of which neither is the older version of the other: both are
    /// kept.
    fn adopt(&mut self, links: &mut Links, place: &str, child: &Remote, local: &Local, stamp: i64, first_look: bool) -> bool {
        let node = if child.dir {
            Node::folder(&child.uid, Some(local))
        } else {
            let top = place.split('/').next().unwrap_or_default();
            // What was here at the last complete sync was on Drive then.
            let since_sync = local.changed >= stamp && !self.round.came_from_drive(&self.before, top, Path::new(place), local.changed as i128);
            if links.resend.contains(place) {
                // (kept by the person's word, or because it changed here while Drive deleted it: it goes up)
                Node::file_waiting(&child.uid, local)
            } else if since_sync {
                // new or changed here since
                match self.same_as(place, local, child) {
                    Some(true) => Node::file_in_step(&child.uid, local, child.rev),
                    // Another file than Drive's. The first time a folder is
                    // looked at, it is what was changed here since the last
                    // sync, and goes up as the new version. Later, a file of
                    // that name was made on both sides.
                    Some(false) if !first_look => return false,
                    _ => Node::file_waiting(&child.uid, local),
                }
            } else {
                // (a copy of another size is an older or a newer version of Drive's: which one is not known)
                let same = child.size.is_none_or(|size| size == local.size);
                Node::file_in_step(&child.uid, local, if same { child.rev } else { 0 })
            }
        };
        self.changes.adopted += 1;
        links.release(place); // (held as "not on Drive": it is there after all)
        links.insert(place, node);
        true
    }

    /// The first time a folder is looked at: the files in it that are here
    /// and not on Drive, and did not change since the last complete sync.
    /// They were on Drive then, so they were deleted (or renamed) there
    /// since, but nothing proves it: they are held, not removed.
    fn hold_unknown(&mut self, links: &Links, scan: &Scan, here: &str, on_drive: &HashMap<&str, usize>, stamp: i64, plan: &mut Plan) {
        let mut consider = |path: &str, local: &Local| {
            if local.dir || links.get(path).is_some() || links.resend.contains(path) || links.holds(path) {
                return;
            }
            let top = path.split('/').next().unwrap_or_default();
            if local.changed < stamp && !self.round.came_from_drive(&self.before, top, Path::new(path), local.changed as i128) {
                plan.holds.push(HeldItem { path: path.to_string(), files: 1, size: local.size, mtime: local.mtime, ino: local.ino, ..HeldItem::default() });
            }
        };
        let inner: Vec<(String, Local)> =
            links::direct(&scan.entries, here).filter(|(name, _)| !on_drive.contains_key(name)).map(|(name, local)| (links::join(here, name), *local)).collect();
        for (path, local) in inner {
            if links.get(&path).is_some() || scan.unknown(&path) {
                continue;
            }
            if local.dir {
                // a folder that is only here: the files in it
                for (below, local) in scan.below(&path) {
                    consider(below, local);
                }
            } else {
                consider(&path, &local);
            }
        }
    }

    /// Asks Drive about several items by their ids, a few at a time.
    fn ask_all(&mut self, uids: Vec<String>, answers: &mut HashMap<String, Where>) -> CliResult<()> {
        let engine = self.engine;
        let ask: Vec<String> = uids.into_iter().filter(|uid| !uid.is_empty() && !answers.contains_key(uid)).collect::<BTreeSet<_>>().into_iter().collect();
        let (total, mut done, mut failed) = (ask.len(), 0usize, None);
        let work = |uid: String| {
            let answer = ask_where(engine.cli, engine.cancel, &uid);
            (uid, answer)
        };
        in_parallel(ask, engine.parallel, work, |(uid, answer)| match answer {
            Ok(answer) => {
                answers.insert(uid, answer);
                done += 1;
                if total > 20 && self.last_progress.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                    let folder = self.local.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    self.publish_progress("check", &folder, format!("deleted item {done} of {total}"), Some(done as f64 * 100.0 / total as f64));
                }
                true
            }
            Err(err) => {
                failed = Some(err);
                false
            }
        });
        match failed {
            Some(err) => Err(err),
            None if engine.cancel.is_cancelled() => Err(CliError::Cancelled),
            None => Ok(()),
        }
    }

    /// What became of the remembered item `uid`, which its folder on Drive
    /// no longer lists.
    fn fate(&mut self, links: &Links, uid: &str, trashed: Option<&HashSet<String>>, trusted: bool, answers: &mut HashMap<String, Where>) -> CliResult<Fate> {
        let engine = self.engine;
        let mut at = uid.to_string();
        let mut own: Option<(String, String)> = None;
        // from the item up, folder by folder, until one is known
        for _ in 0..64 {
            let itself = at == uid;
            if trashed.is_some_and(|trashed| trashed.contains(&at)) {
                return Ok(Fate::Deleted(if itself { IN_TRASH } else { IN_TRASHED_FOLDER }));
            }
            let answer = match answers.get(&at) {
                Some(answer) => answer.clone(),
                None => {
                    let answer = ask_where(engine.cli, engine.cancel, &at)?;
                    answers.insert(at.clone(), answer.clone());
                    answer
                }
            };
            match answer {
                Where::Unknown(why) => return Ok(Fate::Unknown(why)),
                Where::Trashed => return Ok(Fate::Deleted(if itself { IN_TRASH } else { IN_TRASHED_FOLDER })),
                Where::Gone if !itself => return Ok(Fate::Unknown("Drive has it in a folder that Drive does not have".into())),
                Where::Gone if trusted => return Ok(Fate::Deleted(DELETED)),
                Where::Gone => return Ok(Fate::Unknown("Drive does not answer for ids right now".into())),
                Where::At { parent, name } => {
                    if itself {
                        let Some(name) = name else { return Ok(Fate::Unknown("its name on Drive cannot be read".into())) };
                        own = Some((parent.clone(), name));
                    }
                    if parent.is_empty() {
                        // the top of a tree that is not the synced folder
                        return Ok(if itself { Fate::Unknown("Drive has it in no folder".into()) } else { Fate::Deleted(MOVED_OUT) });
                    }
                    if let Some(path) = links.path_of(&parent) {
                        return Ok(match own {
                            Some((parent, name)) if itself => Fate::Moved { parent, name },
                            _ => Fate::Deeper { below: path.to_string() },
                        });
                    }
                    at = parent;
                }
            }
        }
        Ok(Fate::Unknown("its place on Drive could not be found".into()))
    }

    /// Finds out what became of the remembered items Drive no longer shows
    /// where they were: moved (a step is added to the plan) or deleted
    /// (returned). More deleted files than the limit are held instead.
    fn settle(&mut self, links: &mut Links, seen: &Seen, trashed: Option<&HashSet<String>>, plan: &mut Plan) -> CliResult<Removal> {
        let mut removal = Removal::default();
        let engine = self.engine;
        // folders the look did not find
        for (uid, path) in &seen.gone {
            match links.path_of(uid).map(str::to_string) {
                Some(path) if !path.is_empty() => {
                    plan.missing.insert(path);
                }
                Some(_) => return Err(CliError::Failed(format!("the Drive folder {} is gone", self.remote))),
                // (its id was never known: it is forgotten, and what is in it here is sent again)
                None if uid.is_empty() && !engine.dry_run => links.forget(path),
                None => {}
            }
        }
        let mut ask: BTreeSet<String> = std::mem::take(&mut plan.missing);
        // what is in Drive's trash
        let mut in_trash: HashSet<String> = HashSet::new();
        for uid in trashed.into_iter().flatten() {
            if let Some(path) = links.path_of(uid).filter(|path| !path.is_empty()) {
                ask.insert(path.to_string());
                in_trash.insert(path.to_string());
            }
        }
        // what the person said yes to
        let approved: Vec<String> = self.changes.approved.iter().filter_map(|uid| links.path_of(uid).map(str::to_string)).collect();
        ask.extend(approved.iter().cloned());
        let said_yes = self.changes.approved.clone();
        let is_approved = |links: &Links, path: &str| links.get(path).is_some_and(|node| said_yes.contains(&node.uid));
        // (what waits for the person's word is left alone)
        // (… unless it is gone from here as well: nothing is here to remove)
        ask.retain(|path| {
            !path.is_empty() && links.get(path).is_some_and(|node| !node.uid.is_empty()) && (is_approved(links, path) || !links.holds(path) || links.held_gone(path).is_some())
        });
        if ask.is_empty() {
            return Ok(removal);
        }
        let trusted = self.ids_work(links, seen)?;
        let mut answers: HashMap<String, Where> = HashMap::new();
        let uid_at = |links: &Links, path: &str| links.get(path).map(|node| node.uid.clone()).unwrap_or_default();
        self.ask_all(ask.iter().filter(|path| !in_trash.contains(*path)).map(|path| uid_at(links, path)).collect(), &mut answers)?;

        // what became of each
        let mut deleted: BTreeMap<String, &'static str> = BTreeMap::new();
        for path in &ask {
            let uid = uid_at(links, path);
            let above = Self::folder_id(links, links::parent_of(path));
            let fate = if in_trash.contains(path) { Fate::Deleted(IN_TRASH) } else { self.fate(links, &uid, trashed, trusted, &mut answers)? };
            match fate {
                Fate::Deleted(how) => {
                    deleted.insert(path.clone(), how);
                }
                Fate::Moved { parent, name } => {
                    if links.path_of(&parent).map(|dir| links::join(dir, &name)).as_deref() == Some(path.as_str()) {
                        // Drive says it is where it was, yet its folder did not list it: looked at again
                        plan.trouble.insert(above);
                        self.changes.frozen.insert(path.clone());
                    } else {
                        plan.steps.push(Step::Place { uid, parent, name });
                    }
                }
                Fate::Deeper { below } => {
                    // in a folder that is new on Drive and was not seen yet: found by the next sync
                    plan.trouble.insert(Self::folder_id(links, &below));
                    plan.trouble.insert(above);
                    self.changes.frozen.insert(path.clone());
                }
                Fate::Unknown(why) => {
                    self.error(format!("could not ask Drive what became of {path}: {why}"));
                    plan.trouble.insert(above);
                    self.changes.frozen.insert(path.clone());
                }
            }
        }
        // only the topmost of what is deleted: a folder stands for what is in it
        let mut tops: Vec<(String, &'static str)> = Vec::new();
        for (path, how) in deleted {
            if !tops.last().is_some_and(|(top, _)| links::at_or_below(&path, top)) {
                tops.push((path, how));
            }
        }
        // more at once than is removed without asking?
        let unasked: u64 = tops.iter().filter(|(path, _)| !is_approved(links, path) && links.held_gone(path).is_none()).map(|(path, _)| links.files_at(path)).sum();
        let limit = engine.removal_limit;
        if unasked > limit {
            self.log(&format!("  Drive no longer has {unasked} file(s) that are here: more than {limit} at once, so none is removed until you say so"));
        }
        let mut go = Vec::new();
        for (path, how) in tops {
            if is_approved(links, &path) || unasked <= limit || links.held_gone(&path).is_some() {
                go.push((path, how));
            } else if let Some(node) = links.get(&path) {
                plan.holds.push(HeldItem { dir: node.dir, files: links.files_at(&path), proven: true, path, ..HeldItem::default() });
            }
        }
        // a folder: Drive is asked about every item in it as well
        for (path, how) in go {
            let Some(node) = links.get(&path).cloned() else { continue };
            let above = Self::folder_id(links, links::parent_of(&path));
            let mut confirmed = vec![node.uid.clone()];
            if node.dir {
                let inner: Vec<(String, Node)> = links.below(&path, false).filter(|(_, node)| !node.uid.is_empty()).map(|(path, node)| (path.clone(), node.clone())).collect();
                let folders: HashSet<&str> = inner.iter().filter(|(_, node)| node.dir).map(|(_, node)| node.uid.as_str()).chain([node.uid.as_str()]).collect();
                self.ask_all(inner.iter().map(|(_, node)| node.uid.clone()).filter(|uid| !trashed.is_some_and(|trashed| trashed.contains(uid))).collect(), &mut answers)?;
                let mut open = None;
                for (below, node) in &inner {
                    let with_it = matches!(answers.get(&node.uid), Some(Where::At { parent, .. }) if folders.contains(parent.as_str()));
                    if with_it {
                        confirmed.push(node.uid.clone()); // deleted with the folder it is in
                        continue;
                    }
                    match self.fate(links, &node.uid, trashed, trusted, &mut answers)? {
                        Fate::Deleted(_) => confirmed.push(node.uid.clone()),
                        // moved out of the folder before it was deleted: it gets its place first
                        Fate::Moved { parent, name } => plan.steps.push(Step::Place { uid: node.uid.clone(), parent, name }),
                        Fate::Deeper { below: known } => {
                            plan.trouble.insert(Self::folder_id(links, &known));
                            open.get_or_insert(format!("{below} was moved to a folder that was not looked at yet"));
                        }
                        Fate::Unknown(why) => {
                            open.get_or_insert(format!("Drive could not be asked about {below} ({why})"));
                        }
                    }
                }
                if let Some(why) = open {
                    self.log(&format!("  {path} was {how}, but {why}: left for the next sync"));
                    plan.trouble.insert(above);
                    self.changes.frozen.insert(path.clone());
                    continue;
                }
            }
            removal.tops.push((node.uid.clone(), how));
            removal.confirmed.extend(confirmed);
        }
        Ok(removal)
    }

    /// Before something here is renamed, made or removed at `paths`: what
    /// is remembered is written first, if one of them (or something above
    /// or below it) was changed since that was last written. A run that is
    /// killed then leaves the local folder at most one step ahead of what
    /// is remembered about any path, and the next run recognizes that step
    /// (the same file under another name). Two steps at one path could make
    /// one item look like another.
    fn before_change(&mut self, links: &Links, placing: &mut Placing, paths: &[&str]) -> CliResult<()> {
        let again = paths.iter().any(|path| placing.touched.iter().any(|known| links::at_or_below(path, known) || links::at_or_below(known, path)));
        if again {
            self.save_held(links)?;
            self.save_links(links)?;
            placing.touched.clear();
        }
        placing.touched.extend(paths.iter().map(|path| path.to_string()));
        Ok(())
    }

    /// What is not sent from `from` in this run is not sent from `to`
    /// either, now that it was renamed here.
    fn frozen_follows(&mut self, from: &str, to: &str) {
        let moved: Vec<String> = self.changes.frozen.iter().filter(|path| links::at_or_below(path, from)).cloned().collect();
        for path in moved {
            self.changes.frozen.remove(&path);
            self.changes.frozen.insert(format!("{to}{}", &path[from.len()..]));
        }
    }

    /// The item remembered at `to` was renamed to there from `from` just
    /// now, and was `before` until then.
    fn carried(&mut self, links: &mut Links, from: &str, to: &str, before: &Local) {
        if let (Some(node), Some(after)) = (links.get_mut(to), Local::at(&self.local_of(to))) {
            // (the rename touched the file: one that was what Drive has still is)
            if !node.dir && node.untouched(before) {
                node.changed = after.changed;
            }
            node.ino = after.ino;
        }
        self.frozen_follows(from, to);
    }

    /// The item `uid` could not be given the place Drive has it at (in the
    /// folder `parent`) in this run. Nothing is sent from where it is here:
    /// an upload goes by the path, and would make a second item on Drive.
    fn not_placed(&mut self, links: &Links, plan: &mut Plan, uid: &str, parent: &str) {
        if let Some(at) = links.path_of(uid).filter(|at| !at.is_empty()) {
            self.changes.frozen.insert(at.to_string());
        }
        plan.trouble.insert(parent.to_string());
    }

    /// Carries out the renames and moves, and makes the folders that are
    /// new or gone, in the order of the plan.
    fn place_all(&mut self, links: &mut Links, plan: &mut Plan, removal: &Removal) -> CliResult<()> {
        let steps = std::mem::take(&mut plan.steps);
        let mut placing = Placing::default();
        for step in &steps {
            if let Step::Place { uid, .. } = step {
                *placing.waiting.entry(uid.clone()).or_default() += 1;
            }
        }
        for step in steps {
            match step {
                Step::Place { uid, parent, name } => {
                    if let Some(left) = placing.waiting.get_mut(&uid) {
                        *left -= 1;
                        if *left == 0 {
                            placing.waiting.remove(&uid);
                        }
                    }
                    self.place(links, plan, &uid, &parent, &name, &mut placing, removal)?;
                }
                Step::Create { uid, parent, name } => self.create(links, plan, &uid, &parent, &name, &mut placing, removal)?,
                Step::Mkdir { uid } => self.make_again(links, plan, &uid, &mut placing)?,
            }
        }
        // What was put aside and got no place in this run keeps its other
        // name until the next one. It is still the item it was.
        for parked in std::mem::take(&mut placing.parked) {
            if links.path_of(&parked.uid) == Some(parked.at.as_str()) {
                self.changes.frozen.insert(parked.at.clone());
                self.log(&format!("  {} is {} for now: Drive has another item under its name, and its own new place could not be made yet", parked.was, parked.at));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn place(&mut self, links: &mut Links, plan: &mut Plan, uid: &str, parent: &str, name: &str, placing: &mut Placing, removal: &Removal) -> CliResult<()> {
        let Some(from) = links.path_of(uid).filter(|path| !path.is_empty()).map(str::to_string) else { return Ok(()) };
        let Some(dir) = links.path_of(parent).map(str::to_string) else {
            self.not_placed(links, plan, uid, parent);
            return Ok(());
        };
        let to = links::join(&dir, name);
        if from == to {
            return Ok(());
        }
        let Some(node) = links.get(&from).cloned() else { return Ok(()) };
        let was_in = Self::folder_id(links, links::parent_of(&from));
        if links::at_or_below(&to, &from) || !self.make_room(links, &to, placing, removal)? {
            self.not_placed(links, plan, uid, parent);
            return Ok(());
        }
        // (making room may have moved it)
        let Some(from) = links.path_of(uid).map(str::to_string) else { return Ok(()) };
        let (from_abs, to_abs) = (self.local_of(&from), self.local_of(&to));
        match Local::at(&from_abs).filter(|here| here.dir == node.dir) {
            Some(before) => {
                if !self.local_of(&dir).is_dir() {
                    self.not_placed(links, plan, uid, parent);
                    return Ok(());
                }
                self.before_change(links, placing, &[&from, &to])?;
                if let Err(err) = util::rename_noreplace(&from_abs, &to_abs) {
                    self.error(format!("could not rename {from} to {to}, as it is on Drive: {err}"));
                    self.not_placed(links, plan, uid, parent);
                    return Ok(());
                }
                if !links.rename(&from, &to) {
                    links.forget(&from); // (cannot be: the place was free)
                }
                self.carried(links, &from, &to, &before);
                self.changes.renamed_here += 1;
                // (what was put aside is told about under the name it had)
                let was = placing.parked.iter().find(|parked| parked.at == from).map_or(from.as_str(), |parked| parked.was.as_str());
                self.note("renamed here", format!("renamed here as on Drive: {was} -> {to}"));
                self.placed(false, was, &to);
            }
            // not here (it is fetched to its new place): only what is remembered moves
            None => {
                if !links.rename(&from, &to) {
                    links.forget(&from);
                }
            }
        }
        if links::parent_of(&from) != dir {
            plan.worked.insert(parent.to_string());
            plan.worked.insert(was_in);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn create(&mut self, links: &mut Links, plan: &mut Plan, uid: &str, parent: &str, name: &str, placing: &mut Placing, removal: &Removal) -> CliResult<()> {
        if links.path_of(uid).is_some() {
            return Ok(());
        }
        let Some(dir) = links.path_of(parent).map(str::to_string) else {
            plan.trouble.insert(parent.to_string());
            return Ok(());
        };
        let to = links::join(&dir, name);
        if !self.local_of(&dir).is_dir() || !self.make_room(links, &to, placing, removal)? {
            plan.trouble.insert(parent.to_string());
            return Ok(());
        }
        self.before_change(links, placing, &[&to])?;
        let abs = self.local_of(&to);
        match fs::create_dir(&abs) {
            Ok(()) => {
                links.insert(&to, Node::folder(uid, Local::at(&abs).as_ref()));
                plan.worked.insert(parent.to_string());
            }
            Err(err) => {
                self.error(format!("could not make the folder {to}: {err}"));
                plan.trouble.insert(parent.to_string());
            }
        }
        Ok(())
    }

    /// Makes a remembered folder that is gone from the local folder again;
    /// what Drive has in it is fetched into it.
    fn make_again(&mut self, links: &mut Links, plan: &mut Plan, uid: &str, placing: &mut Placing) -> CliResult<()> {
        let Some(path) = links.path_of(uid).filter(|path| !path.is_empty()).map(str::to_string) else { return Ok(()) };
        let above = Self::folder_id(links, links::parent_of(&path));
        let abs = self.local_of(&path);
        self.before_change(links, placing, &[&path])?;
        match fs::symlink_metadata(&abs) {
            Ok(md) if md.is_dir() => return Ok(()),
            // something else has its name now: that gets a name of its own
            Ok(_) => {
                if self.rename_apart(links, &path).is_none() {
                    plan.trouble.insert(above);
                    return Ok(());
                }
            }
            Err(_) => {}
        }
        match fs::create_dir(&abs) {
            Ok(()) => {
                if let (Some(node), Some(here)) = (links.get_mut(&path), Local::at(&abs)) {
                    node.ino = here.ino;
                }
            }
            Err(err) => {
                self.error(format!("could not make the folder {path} again: {err}"));
                plan.trouble.insert(above);
            }
        }
        Ok(())
    }

    /// Frees the place `to` for an item Drive has there. False if that
    /// cannot be done in this run.
    fn make_room(&mut self, links: &mut Links, to: &str, placing: &mut Placing, removal: &Removal) -> CliResult<bool> {
        let abs = self.local_of(to);
        let there = fs::symlink_metadata(&abs).is_ok();
        Ok(match links.get(to).map(|node| (node.uid.clone(), node.dir)) {
            Some((uid, dir)) if !uid.is_empty() && placing.waiting.contains_key(&uid) => {
                // It gets a place of its own later in this run: until then
                // it is put aside under another name. (A name that is synced
                // like any other: if this run is killed now, the item is
                // found under it.)
                let Some(parked) = self.free_name(links, to, dir) else { return Ok(false) };
                let before = Local::at(&abs);
                if there {
                    self.before_change(links, placing, &[to, &parked])?;
                    if let Err(err) = util::rename_noreplace(&abs, &self.local_of(&parked)) {
                        self.error(format!("could not move {to} out of the way: {err}"));
                        return Ok(false);
                    }
                }
                if !links.rename(to, &parked) {
                    return Ok(false); // (cannot be: nothing is remembered at that name)
                }
                if let Some(before) = before {
                    self.carried(links, to, &parked, &before);
                }
                placing.parked.push(Parked { uid, was: to.to_string(), at: parked });
                true
            }
            Some((uid, dir)) if removal.confirmed.contains(&uid) => {
                // Drive deleted it: it goes now; what stays of it (changed here) gets a name of its own
                self.before_change(links, placing, &[to])?;
                let gone = if dir { self.remove_folder(links, to, DELETED, &removal.confirmed) } else { self.remove_file(links, to, DELETED) };
                if gone {
                    links.release(to);
                }
                gone && (fs::symlink_metadata(&abs).is_err() || self.set_apart(links, to).is_some())
            }
            // another remembered item, of which it is not known where it goes
            Some(_) => false,
            None if there => {
                self.before_change(links, placing, &[to])?;
                self.set_apart(links, to).is_some()
            }
            None => true,
        })
    }

    /// A name next to `rel` that nothing has (see [`apart_name`]).
    fn free_name(&self, links: &Links, rel: &str, dir: bool) -> Option<String> {
        let when = chrono::Local::now().format("%Y-%m-%d %H.%M.%S").to_string();
        (0..100)
            .map(|again| links::join(links::parent_of(rel), &apart_name(links::name_of(rel), &when, again, dir)))
            .find(|path| links.get(path).is_none() && fs::symlink_metadata(self.local_of(path)).is_err())
    }

    /// Gives what is here at `rel` another name, because Drive has another
    /// item under that name. Nothing remembered holds for it any more: it
    /// is sent to Drive as something new. Returns the new path.
    fn set_apart(&mut self, links: &mut Links, rel: &str) -> Option<String> {
        let new = self.rename_apart(links, rel)?;
        links.forget(rel);
        Some(new)
    }

    /// As [`Self::set_apart`], for something that took the place of a
    /// remembered item of another kind (which stays remembered).
    fn rename_apart(&mut self, links: &mut Links, rel: &str) -> Option<String> {
        self.rename_apart_saying(links, rel, |new| format!("Drive has another item under the name {rel}: what was here is now {new}, and is sent to Drive too"))
    }

    /// As [`Self::rename_apart`], with what the log says about it.
    fn rename_apart_saying(&mut self, links: &mut Links, rel: &str, said: impl FnOnce(&str) -> String) -> Option<String> {
        let abs = self.local_of(rel);
        let dir = fs::symlink_metadata(&abs).ok()?.is_dir();
        let new = self.free_name(links, rel, dir)?;
        if let Err(err) = util::rename_noreplace(&abs, &self.local_of(&new)) {
            self.error(format!("could not give {rel} another name: {err}"));
            return None;
        }
        // a file that waits for the person's word still does, under its new name
        for item in links.held.iter_mut().filter(|item| !item.proven && links::at_or_below(&item.path, rel)) {
            item.path = format!("{new}{}", &item.path[rel.len()..]);
        }
        self.frozen_follows(rel, &new);
        for file in self.synced_files(&new) {
            if !links.holds(&file) {
                links.resend.insert(file);
            }
        }
        self.note("set apart", said(&new));
        Some(new)
    }

    /// Moves to the trash what Drive deleted.
    fn remove_all(&mut self, links: &mut Links, plan: &mut Plan, removal: &Removal) {
        for (uid, how) in &removal.tops {
            // (moved or forgotten meanwhile, or removed to make room)
            let Some(path) = links.path_of(uid).filter(|path| !path.is_empty()).map(str::to_string) else {
                self.changes.approved.remove(uid);
                continue;
            };
            let above = Self::folder_id(links, links::parent_of(&path));
            let dir = links.get(&path).is_some_and(|node| node.dir);
            let done = if dir { self.remove_folder(links, &path, how, &removal.confirmed) } else { self.remove_file(links, &path, how) };
            if done {
                links.release(&path);
                self.changes.approved.remove(uid);
            } else {
                plan.trouble.insert(above);
            }
        }
        // what was said yes to and is not deleted on Drive after all is not held any longer
        for uid in std::mem::take(&mut self.changes.approved) {
            if let Some(path) = links.path_of(&uid).map(str::to_string) {
                if !plan.trouble.contains(&Self::folder_id(links, links::parent_of(&path))) {
                    links.release(&path);
                }
            }
        }
    }

    /// Moves a file that Drive deleted to the trash, if it still is what
    /// Drive had. False if it could not be moved there.
    fn remove_file(&mut self, links: &mut Links, path: &str, how: &str) -> bool {
        let abs = self.local_of(path);
        let Some(node) = links.get(path).cloned() else { return true };
        match Local::at(&abs) {
            // gone here as well
            None => links.forget(path),
            // (a folder has its name now: that is new here)
            Some(here) if here.dir => links.forget(path),
            Some(here) if node.same_content(&here) => match trash::put_into(&abs, self.engine.trash_home.as_deref()) {
                Ok(_) => {
                    links.forget(path);
                    self.changes.trashed += 1;
                    self.note("removed", format!("moved to the trash ({how}): {path}"));
                    self.acted(recent::Action::Trashed, false, path, None);
                }
                Err(err) => {
                    self.error(format!("could not move {path} to the trash: {err}"));
                    return false;
                }
            },
            Some(_) => {
                links.forget(path);
                links.resend.insert(path.to_string());
                self.changes.kept += 1;
                self.note("kept", format!("{path} was {how}, but changed here since: it stays, and is sent to Drive again"));
            }
        }
        true
    }

    /// Moves a folder that Drive deleted to the trash: as one item if
    /// nothing is in it but what Drive deleted, else file by file. What
    /// changed here, or is new here, stays and is sent to Drive again.
    /// `confirmed`: the ids Drive confirmed as deleted.
    fn remove_folder(&mut self, links: &mut Links, path: &str, how: &str, confirmed: &HashSet<String>) -> bool {
        let abs = self.local_of(path);
        if !fs::symlink_metadata(&abs).is_ok_and(|md| md.is_dir()) {
            links.forget(path); // gone here as well
            return true;
        }
        let home = self.engine.trash_home.clone();
        let inside = {
            let goes = |rel: &str, here: &Local| links.get(rel).is_some_and(|node| !node.dir && confirmed.contains(&node.uid) && node.same_content(here));
            let dir_goes = |rel: &str| links.get(rel).is_some_and(|node| node.dir && confirmed.contains(&node.uid));
            match look_inside(&self.local, path, &goes, &dir_goes) {
                Ok(inside) => inside,
                Err(err) => {
                    self.error(format!("could not read {path}: {err}"));
                    return false;
                }
            }
        };
        if inside.stays.is_empty() && !inside.odd {
            // nothing in it but what Drive deleted: it goes as one item, and can be brought back as one
            return match trash::put_into(&abs, home.as_deref()) {
                Ok(_) => {
                    links.forget(path);
                    self.changes.trashed += inside.files.len();
                    self.note("removed", format!("moved to the trash ({how}): {path}, with {} file(s)", inside.files.len()));
                    self.acted(recent::Action::Trashed, false, path, None);
                    true
                }
                Err(err) => {
                    self.error(format!("could not move {path} to the trash: {err}"));
                    false
                }
            };
        }
        let mut complete = true;
        for file in &inside.files {
            match trash::put_into(&self.local_of(file), home.as_deref()) {
                Ok(_) => {
                    links.forget(file);
                    self.changes.trashed += 1;
                }
                Err(err) => {
                    self.error(format!("could not move {file} to the trash: {err}"));
                    complete = false;
                }
            }
        }
        if !complete {
            return false;
        }
        // the folders that are empty now go as well, the deepest first
        for dir in inside.dirs.iter().rev() {
            let abs = self.local_of(dir);
            if fs::remove_dir(&abs).is_err() && super::holds_nothing(&abs) {
                let _ = trash::put_into(&abs, home.as_deref());
            }
        }
        // What is left stays here. Drive no longer has its folders, so all of it is sent again.
        links.forget(path);
        let left = self.synced_files(path);
        self.changes.kept += left.len();
        self.note(
            "removed",
            format!("{path} was {how}: {} file(s) moved to the trash; {} that changed here or are new stay, and are sent to Drive again", inside.files.len(), left.len()),
        );
        links.resend.extend(left);
        true
    }

    /// Holds what the plan found to hold, and tells about it.
    fn hold_all(&mut self, links: &mut Links, plan: &mut Plan, now: i64) {
        let before = links.held.len();
        let (mut files, mut gone) = (0, 0);
        for item in std::mem::take(&mut plan.holds) {
            if !links.holds(&item.path) {
                match item.gone_here {
                    true => gone += item.files.max(1),
                    false => files += item.files.max(1),
                }
            }
            links.hold(item, now);
        }
        self.changes.held_new += files + gone;
        self.changes.held_new_gone += gone;
        if links.held.len() > before && !self.engine.dry_run {
            if files > 0 {
                self.log(&format!(
                    "  {files} file(s) here are not on Drive any more. They are neither removed nor uploaded until you decide: see “proton-drive-sync changes”, or the Activity page of the window"
                ));
            }
            if gone > 0 {
                self.log(&format!(
                    "  {gone} file(s) that were deleted here are still on Drive. They are neither moved to Drive's trash nor fetched again until you decide: see “proton-drive-sync changes”, or the Activity page of the window"
                ));
            }
        }
    }

    /// Fetches files Drive has and the local folder lacks, each into the
    /// folder it belongs in. Returns true if the local folder is known to
    /// be free of partial files afterwards.
    fn fetch_all(&mut self, links: &mut Links, plan: &mut Plan) -> CliResult<bool> {
        let mut by_dir: BTreeMap<String, Vec<Fetch>> = BTreeMap::new();
        for item in std::mem::take(&mut plan.fetch) {
            let Some(dir) = links.path_of(&item.parent).map(str::to_string) else {
                plan.trouble.insert(item.parent);
                continue;
            };
            let to = links::join(&dir, &item.name);
            if !self.local_of(&dir).is_dir() {
                plan.trouble.insert(item.parent);
                continue;
            }
            if let Ok(md) = fs::symlink_metadata(self.local_of(&to)) {
                // something is in its place
                let own = links.path_of(&item.uid) == Some(to.as_str());
                if own && md.is_file() && !item.newer {
                    continue; // (it is here after all)
                }
                let free = if own && md.is_file() {
                    self.make_way_for_newer(links, &to)
                } else if own {
                    self.rename_apart(links, &to).is_some()
                } else if links.get(&to).is_some() {
                    false // another remembered item that did not go: not in this run
                } else {
                    self.set_apart(links, &to).is_some()
                };
                if !free {
                    plan.trouble.insert(item.parent);
                    continue;
                }
            }
            by_dir.entry(dir).or_default().push(item);
        }
        if by_dir.is_empty() {
            return Ok(true);
        }
        let marker = self.marker();
        // a download never touches a file that exists: only what is not here now can be left incomplete by it
        let before_file = self.state.join(BEFORE_FILE);
        let _ = write_ids(&before_file, &file_ids(&self.local, &self.local));
        util::touch(&marker).map_err(|e| CliError::Io(format!("cannot write {}: {e}", marker.display())))?;
        let _ = fs::remove_file(self.state.join("last-download.log"));
        let count: usize = by_dir.values().map(Vec::len).sum();
        self.log(&format!("download: {count} file(s) that are new or newer on Drive, or gone here -> {}", self.local.display()));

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
        let folder = self.local.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let fetching = self.state.join(FETCHING_FILE);
        let mut failed: Vec<Pending> = Vec::new();
        let mut broke_off: Option<CliError> = None;
        'all: for (dir, items) in &by_dir {
            for some in items.chunks(FETCH_AT_ONCE) {
                let since = now_secs() - 2;
                // what is written now: if this run is killed, the next one knows which files may be cut short
                let writing: Vec<String> = some.iter().map(|item| links::join(dir, &item.name)).collect();
                let noted = serde_json::to_string(&writing).map_err(std::io::Error::other).and_then(|text| util::write_atomic(&fetching, text.as_bytes()));
                if let Err(err) = noted {
                    broke_off = Some(CliError::Io(format!("cannot write {}: {err}", fetching.display())));
                    break 'all;
                }
                let mut args: Vec<OsString> = ["filesystem", "download", "-f", "skip", "-d", "merge"].iter().map(OsString::from).collect();
                args.extend(some.iter().map(|item| OsString::from(cli::uid_path(&item.uid))));
                args.push(self.local_of(dir).into_os_string());
                let shown = match some {
                    [one] => links::join(dir, &one.name),
                    _ if dir.is_empty() => folder.clone(),
                    _ => dir.clone(),
                };
                let result = self.transfer("download", &shown, &args, "last-download.log");
                // what arrived, as Drive has it
                let (mut got, mut lacking) = (Vec::new(), 0);
                for item in some {
                    let to = links::join(dir, &item.name);
                    let path = self.local_of(&to);
                    match arrived(&path, item, result.is_ok()) {
                        Some((here, true)) => {
                            links.insert(&to, Node::file_in_step(&item.uid, &here, item.rev));
                            self.outcome.fetched += 1;
                            self.fetched.insert(path.clone());
                            got.push(recent::Item { remote: self.remote_of(&path), path, uploaded: false, size: here.size, time: now_secs(), ..Default::default() });
                        }
                        // All of it came, and it is not the listed version: the
                        // person changed it already, or Drive has a newer one.
                        // It is Drive's item, and the upload sends what differs.
                        Some((here, false)) if result.is_ok() => {
                            links.insert(&to, Node::file_waiting(&item.uid, &here));
                            self.outcome.fetched += 1;
                            got.push(recent::Item { remote: self.remote_of(&path), path, uploaded: false, size: here.size, time: now_secs(), ..Default::default() });
                        }
                        // cut short: never sent to Drive in place of the whole file
                        Some(_) => {
                            lacking += 1;
                            self.set_aside(&path);
                        }
                        None => lacking += 1,
                    }
                }
                recent::record(&self.engine.state_dir, got);
                // what arrived whole is remembered before the list of what was being written goes
                match self.save_links(links) {
                    Ok(()) => {
                        let _ = fs::remove_file(&fetching);
                    }
                    Err(err) => {
                        broke_off = Some(err);
                        break 'all;
                    }
                }
                match result {
                    Ok(()) if lacking == 0 => {}
                    Ok(()) => {
                        // (deleted on Drive between the look and the download, or skipped: looked at again)
                        self.log(&format!("  {lacking} file(s) did not arrive in {}; tried again by the next sync", if dir.is_empty() { &folder } else { dir }));
                        plan.trouble.insert(some[0].parent.clone());
                    }
                    Err(err @ (CliError::Cancelled | CliError::Io(_))) => {
                        broke_off = Some(err);
                        break 'all;
                    }
                    Err(err) => {
                        failed.push(Pending { name: dir.clone(), since });
                        plan.trouble.insert(some[0].parent.clone());
                        self.error(format!("download into {}: {}", if dir.is_empty() { &folder } else { dir }, util::truncate(&err.to_string(), 300)));
                        if err == CliError::NotLoggedIn {
                            self.outcome.auth_expired = true;
                            break 'all;
                        }
                    }
                }
            }
        }
        drop(stop);
        let _ = heartbeat.join();
        let _ = util::touch(&marker);
        if let Some(err) = broke_off {
            // like a killed run: the marker stays and the next run verifies
            let _ = write_pending(&marker, &failed);
            let _ = self.save_links(links);
            return Err(err);
        }
        if failed.is_empty() {
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_file(&before_file);
            return Ok(true);
        }
        self.log("download did not finish cleanly; checking the files it wrote, and retrying next run");
        let _ = write_pending(&marker, &failed);
        let before = read_ids(&before_file);
        let mut complete = !self.outcome.auth_expired;
        if complete {
            for item in &failed {
                complete &= self.verify_suspects(&self.local_of(&item.name), item.since, i64::MAX, before.as_ref())?;
            }
        }
        if complete {
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_file(&before_file);
        }
        Ok(false)
    }

    /// Notes which folders are in step with Drive now, and Drive's totals
    /// for them, so that the next runs look only where something changed.
    fn remember(&mut self, links: &mut Links, seen: &Seen, plan: &Plan, root_now: Option<Totals>, full: bool) {
        // folders whose totals are not known any more (with the ones above them)
        let mut stale: Vec<String> = Vec::new();
        let (mut compared, mut differing) = (0, 0);
        for (uid, look) in &seen.folders {
            let Some(path) = links.path_of(uid).map(str::to_string) else { continue };
            if plan.trouble.contains(uid) || !plan.clear.contains(uid) {
                stale.push(path);
                continue;
            }
            links.set_seen(&path, look.at);
            let asked = if path.is_empty() { root_now } else { look.asked };
            match look.reach {
                Reach::All => {
                    let summed = seen.summed(uid);
                    if let (Some(asked), Some(summed)) = (asked, summed) {
                        compared += 1;
                        differing += usize::from(asked != summed);
                    }
                    links.set_tot(&path, asked.or(summed));
                }
                Reach::Changed => links.set_tot(&path, asked),
                // (a look at one folder says nothing about the ones below it)
                Reach::One => {
                    if plan.worked.contains(uid) {
                        stale.push(path);
                    }
                }
            }
        }
        if differing > 0 {
            self.log(&format!(
                "  Drive's totals differ from what {differing} of {compared} folder(s) hold (items in Drive's trash count too); those folders are looked at again when something changes"
            ));
        }
        for uid in plan.worked.iter().chain(&plan.trouble) {
            let looked = seen.folders.get(uid).is_some_and(|look| look.reach != Reach::One) && !plan.trouble.contains(uid);
            if let Some(path) = links.path_of(uid).filter(|_| !looked) {
                stale.push(path.to_string());
            }
        }
        stale.extend(seen.failed.iter().cloned());
        for path in stale {
            links.forget_totals(&path);
        }
        let seeded = links.folders().all(|path| links.seen(path) != 0);
        links.seeded = seeded;
        if full && seen.failed.is_empty() && plan.trouble.is_empty() {
            let _ = fs::remove_file(self.state.join(links::FULL_LOOK_FILE));
        }
    }

    /// After a look that broke off (stopped, signed out): keeps what was
    /// seen of the folders in which nothing is left to do, and what was
    /// found to hold, so that the next run goes on from there.
    fn keep_what_was_seen(&mut self, links: &mut Links, seen: &Seen, plan: &mut Plan, now: i64) -> CliResult<()> {
        // the folders something is left to do in
        let mut open: HashSet<String> = plan.trouble.iter().cloned().collect();
        for step in &plan.steps {
            match step {
                Step::Place { uid, parent, .. } => {
                    open.insert(parent.clone());
                    if let Some(path) = links.path_of(uid) {
                        open.insert(Self::folder_id(links, links::parent_of(path)));
                    }
                }
                Step::Create { parent, .. } => {
                    open.insert(parent.clone());
                }
                Step::Mkdir { uid } => {
                    open.insert(uid.clone());
                }
            }
        }
        open.extend(plan.fetch.iter().map(|item| item.parent.clone()));
        for path in &plan.missing {
            open.insert(Self::folder_id(links, links::parent_of(path)));
        }
        self.hold_all(links, plan, now);
        let settled: HashSet<&str> = seen.folders.keys().map(String::as_str).filter(|uid| plan.clear.contains(*uid) && !open.contains(*uid) && links.path_of(uid).is_some()).collect();
        // A folder in and below which nothing is left to do is in step:
        // with its totals remembered, the next run passes it by.
        fn whole<'a>(uid: &'a str, seen: &'a Seen, settled: &HashSet<&str>, known: &mut HashMap<&'a str, bool>) -> bool {
            if let Some(known) = known.get(uid) {
                return *known;
            }
            let all = seen.folders.get(uid).is_some_and(|look| {
                look.reach == Reach::All
                    && settled.contains(uid)
                    && look.children.iter().filter(|child| child.dir).all(|child| look.opaque.contains_key(&child.uid) || whole(&child.uid, seen, settled, known))
            });
            known.insert(uid, all);
            all
        }
        let mut known = HashMap::new();
        let mut in_step: Vec<(String, i64, Option<Totals>)> = Vec::new();
        for (uid, look) in &seen.folders {
            if settled.contains(uid.as_str()) {
                let path = links.path_of(uid).unwrap_or_default().to_string();
                let totals = if whole(uid, seen, &settled, &mut known) { look.asked.or(seen.summed(uid)) } else { None };
                in_step.push((path, look.at, totals));
            }
        }
        for (path, at, totals) in in_step {
            links.set_seen(&path, at);
            if totals.is_some() {
                links.set_tot(&path, totals);
            }
        }
        self.save_held(links)?;
        self.save_links(links)
    }

    /// A dry run: tells what a sync would do, and does none of it.
    fn report(&mut self, links: &mut Links, plan: &Plan, removal: &Removal, now: i64) {
        let path_of = |links: &Links, uid: &str| links.path_of(uid).or(plan.planned.get(uid).map(String::as_str)).unwrap_or("?").to_string();
        self.log(&format!("what a sync would do now ({} item(s) on both sides were matched by name for this):", self.changes.adopted));
        let mut any = false;
        // what is here under a name that Drive has for another item
        let apart = |run: &mut Self, links: &Links, to: &str| {
            if links.get(to).is_none() && fs::symlink_metadata(run.local_of(to)).is_ok() {
                run.note("set apart", format!("give what is here at {to} another name first, and send it to Drive too"));
            }
        };
        for step in &plan.steps {
            any = true;
            match step {
                Step::Place { uid, parent, name } => {
                    let (from, to) = (path_of(links, uid), links::join(&path_of(links, parent), name));
                    self.note("renamed here", format!("rename here as on Drive: {from} -> {to}"));
                    apart(self, links, &to);
                }
                Step::Create { parent, name, .. } => {
                    let to = links::join(&path_of(links, parent), name);
                    self.note("new folders", format!("make the folder, new on Drive: {to}"));
                    apart(self, links, &to);
                }
                Step::Mkdir { uid } => {
                    let path = path_of(links, uid);
                    self.note("new folders", format!("make the folder again, gone here: {path}"));
                }
            }
        }
        for item in &plan.fetch {
            any = true;
            let to = links::join(&path_of(links, &item.parent), &item.name);
            self.note("downloads", format!("fetch from Drive: {to}"));
            if links.path_of(&item.uid) != Some(to.as_str()) {
                apart(self, links, &to);
            }
        }
        for (uid, how) in &removal.tops {
            any = true;
            let path = path_of(links, uid);
            let files = links.files_at(&path);
            self.note("removed", format!("move to the trash ({how}): {path} ({files} file(s), each only if it did not change here)"));
        }
        for item in &plan.gone {
            any = true;
            self.note("to Drive's trash", format!("move to Drive's trash (deleted here): {} ({} file(s))", item.path, item.files));
        }
        let held: Vec<HeldItem> = plan.holds.to_vec();
        for item in &held {
            any = true;
            let why = match (item.gone_here, item.proven) {
                (true, _) => "deleted here, and still on Drive",
                (_, true) => "deleted on Drive, more at once than the limit",
                _ => "here, and not on Drive",
            };
            self.note("held", format!("hold and ask ({why}): {} ({} file(s))", item.path, item.files.max(1)));
        }
        for item in held {
            links.hold(item, now); // (not written: so that the count of uploads below leaves them out)
        }
        if !plan.trouble.is_empty() {
            self.log(&format!("  {} folder(s) could not be told about completely", plan.trouble.len()));
        }
        if !any {
            self.log("  nothing to rename, move, remove or fetch");
        }
        self.notes_done();
    }

    fn sum_up(&mut self, links: &Links, first_time: bool) {
        self.notes_done();
        let c = &self.changes;
        if first_time {
            let (folders, files) = links.nodes.values().fold((0, 0), |(d, f), node| if node.dir { (d + 1, f) } else { (d, f + 1) });
            self.log(&format!("  remembered {files} file(s) and {folders} folder(s) that are on both sides"));
        }
        let mut parts = Vec::new();
        for (count, what) in [
            (c.renamed_here, "renamed or moved here as on Drive"),
            (c.renamed_on_drive, "renamed or moved on Drive as here"),
            (c.trashed, "moved to the trash (deleted on Drive)"),
            (c.trashed_on_drive as usize, "moved to Drive's trash (deleted here)"),
            (c.kept, "kept, and sent to Drive again"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {what}"));
            }
        }
        if !parts.is_empty() {
            self.log(&format!("changes: {}", parts.join(", ")));
        }
        let waiting = links.held.iter().filter(|item| item.decision.is_none()).map(|item| item.files.max(1)).sum::<u64>();
        if waiting > 0 {
            self.log(&format!("  {waiting} file(s) wait for your decision (“proton-drive-sync changes”)"));
        }
    }

    /// What the remembered state says about uploading the local file or
    /// folder `rel`, described by `md`: `Some(true)` to send it,
    /// `Some(false)` to leave it, `None` if nothing is known and its date
    /// decides, as before the pair was synced this way.
    pub(super) fn link_says(&self, rel: &Path, md: &fs::Metadata) -> Option<bool> {
        let links = self.changes.links.as_ref()?;
        let rel = rel.to_str()?;
        let here = Local::of(md);
        let node = links.get(rel);
        // what is on Drive as it is here: by far the most
        if let Some(node) = node {
            if node.dir && here.dir {
                return Some(false);
            }
            if !node.dir && !here.dir && node.untouched(&here) && !links.resend.contains(rel) {
                return Some(false);
            }
        }
        // what a rename waits for, and what is held: neither removed nor sent
        if self.changes.frozen.iter().any(|path| links::at_or_below(rel, path)) || links.holds(rel) {
            return Some(false);
        }
        if !here.dir && links.held.iter().any(|item| !item.proven && item.ino != 0 && item.ino == here.ino) {
            return Some(false); // (a held file under another name is still that file)
        }
        if links.resend.contains(rel) {
            return Some(true);
        }
        match node {
            // (something of another kind took its place: sorted out by the next look, not sent over it)
            Some(node) if node.dir != here.dir => Some(false),
            Some(_) => Some(true),
            // (an empty folder that is only here: its date decides, as ever)
            None if here.dir => None,
            None => {
                // New here, if the nearest folder that is remembered was
                // looked at: everything Drive has in it is remembered then.
                let mut dir = links::parent_of(rel);
                loop {
                    if dir.is_empty() {
                        return (links.root_seen != 0).then_some(true);
                    }
                    if let Some(above) = links.get(dir) {
                        return (above.dir && above.seen != 0).then_some(true);
                    }
                    dir = links::parent_of(dir);
                }
            }
        }
    }

    /// Notes the state of the files that are about to be sent: after the
    /// upload, a file that still is as it was is on Drive as it is here.
    pub(super) fn note_sending(&mut self, files: &[PathBuf]) {
        if self.changes.links.is_none() {
            return;
        }
        for file in files {
            if let Some(here) = Local::at(file) {
                self.changes.sending.insert(file.clone(), here);
            }
        }
    }

    /// After an upload that went well: remembers what was sent.
    pub(super) fn linked_sent(&mut self, files: &[PathBuf], dirs: &[PathBuf]) {
        let Some(mut links) = self.changes.links.take() else { return };
        for (path, dir) in files.iter().map(|path| (path, false)).chain(dirs.iter().map(|path| (path, true))) {
            let Some(rel) = path.strip_prefix(&self.local).ok().and_then(Path::to_str).filter(|rel| !rel.is_empty()) else { continue };
            let Some(here) = Local::at(path).filter(|here| here.dir == dir) else { continue };
            let known = links.get(rel).filter(|node| node.dir == dir).cloned();
            let new = usize::from(known.is_none());
            let node = match (known, dir) {
                (Some(node), true) => node,
                (None, true) => Node::folder("", Some(&here)),
                (known, false) => {
                    let mut node = known.unwrap_or_default();
                    if self.changes.sending.get(path) == Some(&here) {
                        node.set_in_step(&here);
                    } else {
                        // changed while it was sent: sent again by the next sync
                        node.changed = 0;
                        node.ino = here.ino;
                    }
                    node.rev = 0; // (Drive's new version is not known by its id yet)
                    if !node.uid.is_empty() {
                        self.changes.resent.insert(rel.to_string());
                    }
                    node
                }
            };
            let created = (links.insert(rel, node) + new) as u64;
            links.resend.remove(rel);
            // every folder above it holds that many more items on Drive now
            let mut dir = links::parent_of(rel);
            loop {
                let known = links.tot(dir);
                self.changes.added.entry(dir.to_string()).or_insert((known, 0)).1 += created;
                if dir.is_empty() {
                    break;
                }
                dir = links::parent_of(dir);
            }
            links.totals_changed(rel);
        }
        let _ = self.save_links(&links);
        self.changes.links = Some(links);
    }

    /// After the uploads: learns the ids of what was sent (one look at
    /// each folder that holds something without one), and reads Drive's
    /// totals for the folders the uploads added to. The new totals are
    /// taken over only where Drive counts exactly as many more items as
    /// were sent: anything else means that something else changed there
    /// too, and the next sync looks.
    pub(super) fn linked_after_upload(&mut self) -> CliResult<()> {
        let Some(mut links) = self.changes.links.take() else { return Ok(()) };
        let added = std::mem::take(&mut self.changes.added);
        let resent = std::mem::take(&mut self.changes.resent);
        self.changes.sending.clear();
        if added.is_empty() || self.engine.dry_run {
            self.changes.links = Some(links);
            return Ok(());
        }
        let engine = self.engine;
        let remote = self.remote.clone();
        // 0. Did everything go to where it belongs? An upload goes by the
        // path. If a folder on the way, or the file itself, was renamed or
        // moved on Drive while the upload ran, Drive made new items for
        // what was sent: the items that are remembered did not get it.
        let mut places: Vec<(String, String)> = added.keys().filter(|path| !path.is_empty()).filter_map(|path| Some((path.clone(), links.folder_uid(path)?.to_string()))).collect();
        places.extend(resent.iter().filter_map(|path| Some((path.clone(), links.get(path).filter(|node| !node.uid.is_empty())?.uid.clone()))));
        let mut answers: HashMap<String, Where> = HashMap::new();
        let asked = self.ask_all(places.iter().map(|(_, uid)| uid.clone()).collect(), &mut answers);
        let in_place = |links: &Links, path: &str, uid: &str| match answers.get(uid) {
            Some(Where::At { parent, name }) => links.folder_uid(links::parent_of(path)) == Some(parent.as_str()) && name.as_deref().is_none_or(|name| name == links::name_of(path)),
            _ => false,
        };
        let astray: Vec<String> = places.iter().filter(|(path, uid)| !in_place(&links, path, uid)).map(|(path, _)| path.clone()).collect();
        if !astray.is_empty() {
            let below = |path: &str| astray.iter().any(|top| links::at_or_below(path, top));
            // a new version that did not reach its item is sent again, to where the item is then
            for path in resent.iter().filter(|path| below(path)) {
                if let Some(node) = links.get_mut(path) {
                    node.changed = 0;
                }
            }
            // and what was new is not on Drive at the place it is remembered at
            let lost: Vec<String> = links.nodes.iter().filter(|(path, node)| node.uid.is_empty() && below(path)).map(|(path, _)| path.clone()).collect();
            for path in &lost {
                links.forget(path);
            }
            for path in &astray {
                links.forget_totals(links::parent_of(path));
            }
            if asked.is_ok() {
                self.log(&format!(
                    "  {} item(s) were renamed or moved on Drive while files were sent to them: the next sync looks where they are, and sends what did not reach them again",
                    astray.len()
                ));
            }
        }
        if let Err(err) = asked {
            let _ = self.save_links(&links);
            self.changes.links = Some(links);
            return Err(err);
        }
        let address = |links: &Links, path: &str| match links.folder_uid(path) {
            Some(uid) if !path.is_empty() => cli::uid_path(uid),
            _ => cli::remote_path(&remote, Path::new(path)),
        };
        // 1. ids
        let folders: BTreeSet<String> = links.nodes.iter().filter(|(_, node)| node.uid.is_empty()).map(|(path, _)| links::parent_of(path).to_string()).collect();
        let ask: Vec<(String, String)> = folders.into_iter().take(LEARN_MAX).map(|path| (address(&links, &path), path)).collect();
        let list = |(address, path): (String, String)| {
            let at = now_secs();
            let listed = match engine.cancel.is_cancelled() {
                true => Err(CliError::Cancelled),
                false => retry(engine.cancel, || engine.cli.list(&address)),
            };
            (path, at, listed)
        };
        let mut broke_off = None;
        let mut listings = Vec::new();
        in_parallel(ask, engine.parallel, list, |(path, at, listed)| match listed {
            Ok(nodes) => {
                listings.push((path, at, nodes));
                true
            }
            Err(err) if fatal(&err) => {
                broke_off = Some(err);
                false
            }
            Err(_) => true, // (learned by the next sync)
        });
        // (a folder before what is in it: its own id is known by then)
        listings.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, at, nodes) in listings {
            let children: Vec<Remote> = nodes.iter().filter_map(Remote::parse).filter(|child| !child.trashed).collect();
            let mut whole = children.len() == nodes.len();
            for child in &children {
                let Some(name) = child.name.as_deref() else {
                    whole = false;
                    continue;
                };
                let place = links::join(&path, name);
                match links.get(&place).map(|node| (node.uid.clone(), node.dir)) {
                    Some((uid, dir)) if uid.is_empty() && dir == child.dir && links.path_of(&child.uid).is_none() => {
                        links.set_uid(&place, &child.uid);
                        if let Some(node) = links.get_mut(&place).filter(|node| !node.dir && node.changed != 0 && child.size == Some(node.size)) {
                            node.rev = child.rev;
                        }
                    }
                    Some((uid, dir)) if uid == child.uid && dir == child.dir => {}
                    _ => whole = false,
                }
            }
            // a folder that was made by this upload: Drive has in it exactly what is remembered
            let known = links.children(&path).count();
            if whole && known == children.len() && !path.is_empty() && links.seen(&path) == 0 && links.folder_uid(&path).is_some() {
                links.set_seen(&path, at);
            }
        }
        if let Some(err) = broke_off {
            let _ = self.save_links(&links);
            self.changes.links = Some(links);
            return Err(err);
        }
        // 2. totals
        let ask: Vec<(String, String, Totals, u64)> = added
            .into_iter()
            .filter_map(|(path, (before, new))| {
                let known = path.is_empty() || links.folder_uid(&path).is_some();
                Some((address(&links, &path), path, before.filter(|_| known)?, new))
            })
            .collect();
        let read = |(address, path, before, new): (String, String, Totals, u64)| {
            let now = read_totals(engine.cli, engine.cancel, &address);
            (path, before, new, now)
        };
        let mut broke_off = None;
        in_parallel(ask, engine.parallel, read, |(path, before, new, now)| match now {
            Ok(Some(now)) if now.items == before.items + new => {
                links.set_tot(&path, Some(now));
                true
            }
            Ok(_) => true, // (not what the upload alone explains: the next sync looks)
            Err(err) => {
                broke_off = Some(err);
                false
            }
        });
        let saved = self.save_links(&links);
        self.changes.links = Some(links);
        match broke_off {
            Some(err) => Err(err),
            None => saved,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_for_what_is_set_apart() {
        let when = "2026-01-02 03.04.05";
        assert_eq!(apart_name("notes.txt", when, 0, false), "notes (kept apart 2026-01-02 03.04.05).txt");
        assert_eq!(apart_name("notes.txt", when, 2, false), "notes (kept apart 2026-01-02 03.04.05 2).txt");
        assert_eq!(apart_name("archive.tar.gz", when, 0, false), "archive.tar (kept apart 2026-01-02 03.04.05).gz");
        assert_eq!(apart_name("README", when, 0, false), "README (kept apart 2026-01-02 03.04.05)");
        assert_eq!(apart_name(".hidden", when, 0, false), ".hidden (kept apart 2026-01-02 03.04.05)");
        // a folder's name has no extension
        assert_eq!(apart_name("v1.2", when, 0, true), "v1.2 (kept apart 2026-01-02 03.04.05)");
        // never longer than a name may be, and never cut inside a character
        let long = format!("{}.txt", "ø".repeat(200));
        let apart = apart_name(&long, when, 0, false);
        assert!(apart.len() <= 255 && apart.ends_with(" (kept apart 2026-01-02 03.04.05).txt") && links::valid_name(&apart), "{}", apart.len());
    }

    fn folder(uid: &str, parent: &str, name: &str) -> Remote {
        Remote { uid: uid.into(), parent: parent.into(), name: Some(name.into()), dir: true, ..Remote::default() }
    }

    fn file(uid: &str, parent: &str, name: &str, storage: u64) -> Remote {
        Remote { uid: uid.into(), parent: parent.into(), name: Some(name.into()), file: true, size: Some(storage), storage, ..Remote::default() }
    }

    fn looked(uid: &str, reach: Reach, children: Vec<Remote>) -> Looked {
        Looked { uid: uid.into(), at: 1, reach, asked: None, children, opaque: HashMap::new() }
    }

    #[test]
    fn what_was_seen_is_put_in_order_and_summed() {
        let mut seen = Seen::default();
        for look in [
            looked("b", Reach::All, vec![file("f3", "b", "three", 5), folder("c", "b", "C")]),
            looked("root", Reach::All, vec![folder("b", "root", "B"), folder("a", "root", "A"), file("f1", "root", "one", 10)]),
            looked("c", Reach::All, vec![]),
            looked("a", Reach::All, vec![file("f2", "a", "two", 7)]),
            looked("lone", Reach::One, vec![file("f4", "lone", "four", 1)]),
        ] {
            seen.folders.insert(look.uid.clone(), look);
        }
        // each folder after the one it lies in; folders of one folder by name
        assert_eq!(seen.order(), ["lone", "root", "a", "b", "c"]);
        // what the files take, and every item counted once
        assert_eq!(seen.summed("root"), Some(Totals { size: 22, items: 6 }));
        assert_eq!(seen.summed("b"), Some(Totals { size: 5, items: 2 }));
        assert_eq!(seen.summed("c"), Some(Totals { size: 0, items: 0 }));
        // a look at one folder says nothing about the ones below it
        assert_eq!(seen.summed("lone"), None);
        // a folder that was not looked at leaves the sum open; one that is never looked into counts with Drive's own totals
        seen.folders.remove("c");
        assert_eq!((seen.summed("b"), seen.summed("root"), seen.summed("a")), (None, None, Some(Totals { size: 7, items: 1 })));
        seen.folders.get_mut("b").unwrap().opaque.insert("c".into(), Some(Totals { size: 100, items: 3 }));
        assert_eq!(seen.summed("root"), Some(Totals { size: 122, items: 9 }));
        seen.folders.get_mut("b").unwrap().opaque.insert("c".into(), None);
        assert_eq!(seen.summed("root"), None);
    }

    #[test]
    fn a_folder_that_is_to_go_is_looked_into_first() {
        let dir = util::test_dir("changes-inside");
        for path in ["F/a.txt", "F/sub/b.txt", "F/sub/.directory", "F/sub/deep/c.txt"] {
            fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            fs::write(dir.join(path), "x").unwrap();
        }
        // (the folder's view settings are never synced, so they are never "what Drive deleted")
        let all = |rel: &str, _: &Local| !rel.ends_with(".directory");
        let dirs = |_: &str| true;
        let mut inside = look_inside(&dir, "F", &all, &dirs).unwrap();
        inside.files.sort();
        assert_eq!(inside.files, ["F/a.txt", "F/sub/b.txt", "F/sub/deep/c.txt"]);
        assert_eq!(inside.dirs[0], "F");
        assert!(inside.dirs.iter().position(|d| d == "F/sub") < inside.dirs.iter().position(|d| d == "F/sub/deep"));
        assert!(inside.stays.is_empty() && !inside.odd, "the folder's view settings go with it");
        // a file that does not go stays, and so the folder does
        let but_b = |rel: &str, here: &Local| rel != "F/sub/b.txt" && all(rel, here);
        let inside = look_inside(&dir, "F", &but_b, &dirs).unwrap();
        assert_eq!((inside.stays, inside.odd, inside.files.len()), (vec!["F/sub/b.txt".to_string()], false, 2));
        // a folder Drive did not delete, and a link, are something else
        let no_deep = |rel: &str| rel != "F/sub/deep";
        let inside = look_inside(&dir, "F", &all, &no_deep).unwrap();
        assert!(inside.odd && inside.files.len() == 2);
        std::os::unix::fs::symlink("/etc/hostname", dir.join("F/link")).unwrap();
        assert!(look_inside(&dir, "F", &all, &dirs).unwrap().odd);
        assert!(look_inside(&dir, "missing", &all, &dirs).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
