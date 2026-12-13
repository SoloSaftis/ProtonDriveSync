//! Which local file or folder is which item on Drive (`links.json`).
//!
//! Drive gives every file and folder an id that stays the same when the item
//! is renamed or moved. A sync that remembers, for each local path, the id of
//! its Drive item can tell what happened on either side since the last look:
//!
//! * an id that is listed under another name or in another folder was
//!   renamed or moved on Drive;
//! * an id that Drive no longer has, or has in its trash, was deleted there;
//! * a local path that is gone while its file (the same inode, size and
//!   date) lies somewhere else in the folder was renamed or moved here;
//! * a local path that is simply gone was deleted here.
//!
//! This module holds that memory and what can be worked out from it without
//! asking Drive; `engine::changes` does the asking and the acting. Nothing
//! here removes anything.
//!
//! Paths are relative to the synced folder, with `/` between the names, and
//! the empty path is the synced folder itself. A name that is not UTF-8 is
//! never tracked, so nothing is ever concluded about it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::ops::Bound;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{self, Totals};
use crate::status;
use crate::util;

pub const LINKS_FILE: &str = "links.json";
pub const HELD_FILE: &str = "held.json";
/// The person's answer about what is held, until the next sync reads it.
pub const DECISION_FILE: &str = "held-decision.json";
/// Asks the next sync to look through every Drive folder (`sync --full`).
pub const FULL_LOOK_FILE: &str = "look-through-all";
const VERSION: u32 = 1;

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// A local file or folder as the file system describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Local {
    pub dir: bool,
    pub size: u64,
    /// When its content last changed (nanoseconds).
    pub mtime: i64,
    /// When anything about it last changed: `max(mtime, ctime)`, nanoseconds.
    pub changed: i64,
    pub ino: u64,
    pub dev: u64,
}

impl Local {
    pub fn of(md: &fs::Metadata) -> Local {
        let nanos = |secs: i64, nsec: i64| secs.saturating_mul(1_000_000_000).saturating_add(nsec);
        let mtime = nanos(md.mtime(), md.mtime_nsec());
        Local {
            dir: md.is_dir(),
            size: if md.is_dir() { 0 } else { md.len() },
            mtime,
            changed: mtime.max(nanos(md.ctime(), md.ctime_nsec())),
            ino: md.ino(),
            dev: md.dev(),
        }
    }

    /// The file or folder at `path` itself (a link is not followed). `None`
    /// if nothing is there, or something that is never synced (a link, a
    /// device, a socket).
    pub fn at(path: &Path) -> Option<Local> {
        let md = fs::symlink_metadata(path).ok()?;
        (md.is_dir() || md.is_file()).then(|| Local::of(&md))
    }
}

/// What is remembered about one synced path.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Node {
    /// The item's id on Drive; empty until a listing told it (a file this
    /// program uploaded is on Drive before its id is known).
    #[serde(rename = "u", skip_serializing_if = "String::is_empty")]
    pub uid: String,
    #[serde(rename = "d", skip_serializing_if = "is_false")]
    pub dir: bool,
    /// A file: its size when it was last known to be what Drive has.
    #[serde(rename = "s", skip_serializing_if = "is_zero")]
    pub size: u64,
    /// A file: its modification time then (nanoseconds).
    #[serde(rename = "m", skip_serializing_if = "is_zero")]
    pub mtime: i64,
    /// A file: [`Local::changed`] then; `0` while it is not known to be what
    /// Drive has (it is new or was changed here, and waits for its upload).
    #[serde(rename = "c", skip_serializing_if = "is_zero")]
    pub changed: i64,
    /// The inode, by which a file or folder renamed here is recognized.
    #[serde(rename = "i", skip_serializing_if = "is_zero")]
    pub ino: u64,
    /// A file: the fingerprint of Drive's version that the local file is a
    /// copy of ([`cli::node_version`]); `0` if not known.
    #[serde(rename = "r", skip_serializing_if = "is_zero")]
    pub rev: u64,
    /// A folder: when its listing on Drive was last looked at (Unix
    /// seconds); `0` = never.
    #[serde(rename = "l", skip_serializing_if = "is_zero")]
    pub seen: i64,
    /// A folder: Drive's totals for it when everything below it was last in
    /// step, as far as known. They are only ever compared with what Drive
    /// says now: totals that are out of date merely make a sync look.
    #[serde(rename = "t", skip_serializing_if = "Option::is_none")]
    pub tot: Option<Totals>,
}

impl Node {
    pub fn folder(uid: &str, here: Option<&Local>) -> Node {
        Node { uid: uid.to_string(), dir: true, ino: here.map_or(0, |l| l.ino), ..Node::default() }
    }

    /// A file that Drive has exactly as it is here.
    pub fn file_in_step(uid: &str, here: &Local, rev: u64) -> Node {
        Node { uid: uid.to_string(), size: here.size, mtime: here.mtime, changed: here.changed.max(1), ino: here.ino, rev, ..Node::default() }
    }

    /// A file that is on Drive, but not (or not for sure) as it is here.
    pub fn file_waiting(uid: &str, here: &Local) -> Node {
        Node { uid: uid.to_string(), ino: here.ino, ..Node::default() }
    }

    /// Nothing at all touched the local file since it was found to be what
    /// Drive has: it need not be sent.
    pub fn untouched(&self, here: &Local) -> bool {
        !self.dir && !here.dir && self.changed != 0 && self.changed == here.changed && self.size == here.size
    }

    /// The local file still has the content Drive has (its name, place or
    /// permissions may have changed).
    pub fn same_content(&self, here: &Local) -> bool {
        !self.dir && !here.dir && self.changed != 0 && self.size == here.size && self.mtime == here.mtime
    }

    /// Notes that Drive has the file exactly as it is here now.
    pub fn set_in_step(&mut self, here: &Local) {
        self.size = here.size;
        self.mtime = here.mtime;
        self.changed = here.changed.max(1);
        self.ino = here.ino;
    }
}

/// The parent of a path (`""` for a top-level item).
pub fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// The last name of a path.
pub fn name_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// True if `path` is `dir` or lies below it.
pub fn at_or_below(path: &str, dir: &str) -> bool {
    dir.is_empty() || path == dir || (path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/')
}

/// How deep a path lies (`0` for the synced folder itself).
pub fn depth(path: &str) -> usize {
    if path.is_empty() {
        0
    } else {
        path.matches('/').count() + 1
    }
}

/// A Drive name that can be a local file name as it is.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0') && name.len() <= 255
}

/// Everything at or below `dir` in a map keyed by path (`dir` itself only
/// with `with_dir`).
fn range<'a, T>(map: &'a BTreeMap<String, T>, dir: &str, with_dir: bool) -> Box<dyn Iterator<Item = (&'a String, &'a T)> + 'a> {
    if dir.is_empty() {
        return Box::new(map.iter());
    }
    // every path below `dir` starts with "dir/", and '0' is the character after '/'
    let (from, to) = (format!("{dir}/"), format!("{dir}0"));
    let below = map.range::<str, _>((Bound::Included(from.as_str()), Bound::Excluded(to.as_str())));
    match map.get_key_value(dir).filter(|_| with_dir) {
        Some(own) => Box::new(std::iter::once(own).chain(below)),
        None => Box::new(below),
    }
}

/// What lies directly in `dir`, by name.
pub fn direct<'a, T>(map: &'a BTreeMap<String, T>, dir: &str) -> impl Iterator<Item = (&'a str, &'a T)> + 'a {
    let skip = if dir.is_empty() { 0 } else { dir.len() + 1 };
    range(map, dir, false).filter(move |(path, _)| !path[skip..].contains('/')).map(move |(path, value)| (&path[skip..], value))
}

/// The memory of one folder pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Links {
    version: u32,
    /// The exclude patterns this was learned with; it is void with others.
    pub exclude: Vec<String>,
    /// The id of the pair's Drive folder. Another id means another folder:
    /// nothing learned about the old one says anything about it.
    pub root_uid: String,
    /// What the local folder is ([`folder_identity`]), for the same reason:
    /// a folder that was replaced (a disk that is not mounted, a folder made
    /// anew) must never look like one from which everything was deleted.
    pub local_fs: u64,
    pub local_ino: u64,
    /// Every Drive folder was looked through at least once.
    pub seeded: bool,
    /// As [`Node::seen`] and [`Node::tot`], for the synced folder itself.
    pub root_seen: i64,
    pub root_tot: Option<Totals>,
    pub nodes: BTreeMap<String, Node>,
    /// Local files to upload at the next sync whatever their date: Drive
    /// lost them or never had them, and the person wants them kept.
    pub resend: BTreeSet<String>,
    /// Removals that wait for the person's word (see [`HeldItem`]). Kept in
    /// this file, so that what is held can never be forgotten apart from
    /// what is remembered: without either, nothing is removed and nothing
    /// held is uploaded.
    pub held: Vec<HeldItem>,
    /// When the first of them was found (Unix seconds).
    pub held_found: i64,
    /// What was in Drive's trash at the last sync, and came from a folder
    /// that is synced: the item's id, and its folder's. An item that is no
    /// longer in the trash may be back in that folder.
    pub trash: BTreeMap<String, String>,
    #[serde(skip)]
    by_uid: HashMap<String, String>,
}

impl Links {
    pub fn new(exclude: &[String], root_uid: &str, local: (u64, u64)) -> Links {
        Links {
            version: VERSION,
            exclude: exclude.to_vec(),
            root_uid: root_uid.to_string(),
            local_fs: local.0,
            local_ino: local.1,
            ..Links::default()
        }
    }

    /// `None` if there is none, or one this version cannot read.
    pub fn load(pair_state: &Path) -> Option<Links> {
        let text = fs::read_to_string(pair_state.join(LINKS_FILE)).ok()?;
        let mut links: Links = serde_json::from_str(&text).ok()?;
        if links.version != VERSION {
            return None;
        }
        // every path names something inside the synced folder, or none is used
        let inside = |path: &String| path.split('/').all(valid_name);
        if !links.nodes.keys().all(inside) || !links.resend.iter().all(inside) || !links.held.iter().all(|item| inside(&item.path)) {
            return None;
        }
        links.by_uid = links.nodes.iter().filter(|(_, node)| !node.uid.is_empty()).map(|(path, node)| (node.uid.clone(), path.clone())).collect();
        Some(links)
    }

    pub fn save(&self, pair_state: &Path) -> io::Result<()> {
        let text = serde_json::to_string(self).map_err(io::Error::other)?;
        util::write_atomic(&pair_state.join(LINKS_FILE), text.as_bytes())
    }

    pub fn get(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    pub fn get_mut(&mut self, path: &str) -> Option<&mut Node> {
        self.nodes.get_mut(path)
    }

    /// Where the Drive item with this id is, as far as remembered.
    pub fn path_of(&self, uid: &str) -> Option<&str> {
        if uid.is_empty() {
            return None;
        }
        if uid == self.root_uid {
            return Some("");
        }
        self.by_uid.get(uid).map(String::as_str)
    }

    /// The id of the Drive folder at `path` (the pair's own for `""`).
    pub fn folder_uid(&self, path: &str) -> Option<&str> {
        if path.is_empty() {
            return Some(self.root_uid.as_str()).filter(|uid| !uid.is_empty());
        }
        self.nodes.get(path).filter(|node| node.dir && !node.uid.is_empty()).map(|node| node.uid.as_str())
    }

    /// Remembers `node` at `path`, in place of what was remembered there,
    /// and the folders on the way to it; returns how many of those were not
    /// remembered before. An id is only ever remembered in one place: the
    /// place that had it before forgets the id.
    pub fn insert(&mut self, path: &str, node: Node) -> usize {
        if path.is_empty() {
            return 0;
        }
        let mut added = 0;
        let mut parent = parent_of(path);
        while !parent.is_empty() && !self.nodes.contains_key(parent) {
            self.nodes.insert(parent.to_string(), Node { dir: true, ..Node::default() });
            added += 1;
            parent = parent_of(parent);
        }
        if let Some(old) = self.nodes.get(path) {
            if !old.uid.is_empty() && self.by_uid.get(&old.uid).is_some_and(|at| at == path) {
                self.by_uid.remove(&old.uid);
            }
        }
        if !node.uid.is_empty() {
            if let Some(elsewhere) = self.by_uid.insert(node.uid.clone(), path.to_string()) {
                if elsewhere != path {
                    if let Some(other) = self.nodes.get_mut(&elsewhere) {
                        other.uid.clear();
                    }
                }
            }
        }
        self.nodes.insert(path.to_string(), node);
        added
    }

    /// Notes the Drive id of the item at `path`.
    pub fn set_uid(&mut self, path: &str, uid: &str) {
        if let Some(mut node) = self.nodes.get(path).cloned() {
            node.uid = uid.to_string();
            self.insert(path, node);
        }
    }

    /// Forgets `path` and everything below it, and returns what was there.
    pub fn take(&mut self, path: &str) -> Vec<(String, Node)> {
        if path.is_empty() {
            return Vec::new();
        }
        let paths: Vec<String> = range(&self.nodes, path, true).map(|(path, _)| path.clone()).collect();
        let mut taken = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(node) = self.nodes.remove(&path) {
                if !node.uid.is_empty() && self.by_uid.get(&node.uid).is_some_and(|at| *at == path) {
                    self.by_uid.remove(&node.uid);
                }
                taken.push((path, node));
            }
        }
        taken
    }

    /// Forgets `path` and everything below it.
    pub fn forget(&mut self, path: &str) {
        self.take(path);
        let below: Vec<String> = self.resend.iter().filter(|p| at_or_below(p, path)).cloned().collect();
        for p in below {
            self.resend.remove(&p);
        }
    }

    /// Gives what is remembered at `old`, with everything below it, the path
    /// `new`. False (and nothing changes) if nothing is at `old` or
    /// something is at `new` already.
    pub fn rename(&mut self, old: &str, new: &str) -> bool {
        if old.is_empty() || new.is_empty() || old == new || at_or_below(new, old) {
            return false;
        }
        if !self.nodes.contains_key(old) || range(&self.nodes, new, true).next().is_some() {
            return false;
        }
        for (path, node) in self.take(old) {
            self.insert(&format!("{new}{}", &path[old.len()..]), node);
        }
        let waiting: Vec<String> = self.resend.iter().filter(|p| at_or_below(p, old)).cloned().collect();
        for path in waiting {
            self.resend.remove(&path);
            self.resend.insert(format!("{new}{}", &path[old.len()..]));
        }
        // what is held there is held where it is now
        for item in self.held.iter_mut().filter(|item| at_or_below(&item.path, old)) {
            item.path = format!("{new}{}", &item.path[old.len()..]);
        }
        true
    }

    /// What is remembered directly in the folder `dir`, by name.
    pub fn children<'a>(&'a self, dir: &str) -> impl Iterator<Item = (&'a str, &'a Node)> + 'a {
        direct(&self.nodes, dir)
    }

    /// What is remembered below `dir` (and, with `with_dir`, at it).
    pub fn below<'a>(&'a self, dir: &str, with_dir: bool) -> impl Iterator<Item = (&'a String, &'a Node)> + 'a {
        range(&self.nodes, dir, with_dir)
    }

    /// How many files are remembered at or below `path`.
    pub fn files_at(&self, path: &str) -> u64 {
        self.below(path, true).filter(|(_, node)| !node.dir).count() as u64
    }

    pub fn seen(&self, dir: &str) -> i64 {
        if dir.is_empty() {
            self.root_seen
        } else {
            self.nodes.get(dir).map_or(0, |node| node.seen)
        }
    }

    /// Makes every folder that was last looked at between `before` and
    /// `until` count as looked at at `before`, so that each is looked at
    /// once more when its turn comes.
    pub fn age_looks(&mut self, before: i64, until: i64) {
        let before = before.max(1);
        // (a look in the very second of `until` may have been before it)
        let due = |seen: i64| seen > before && seen <= until;
        if due(self.root_seen) {
            self.root_seen = before;
        }
        for node in self.nodes.values_mut().filter(|node| node.dir && due(node.seen)) {
            node.seen = before;
        }
    }

    pub fn set_seen(&mut self, dir: &str, at: i64) {
        if dir.is_empty() {
            self.root_seen = at;
        } else if let Some(node) = self.nodes.get_mut(dir) {
            node.seen = at;
        }
    }

    pub fn tot(&self, dir: &str) -> Option<Totals> {
        if dir.is_empty() {
            self.root_tot
        } else {
            self.nodes.get(dir).and_then(|node| node.tot)
        }
    }

    pub fn set_tot(&mut self, dir: &str, tot: Option<Totals>) {
        if dir.is_empty() {
            self.root_tot = tot;
        } else if let Some(node) = self.nodes.get_mut(dir) {
            node.tot = tot;
        }
    }

    /// Drive's totals are no longer known for `path`'s folder and the
    /// folders above it (something was added to or taken from it).
    pub fn totals_changed(&mut self, path: &str) {
        self.forget_totals(parent_of(path));
    }

    /// Drive's totals are no longer known for the folder `dir` and the
    /// folders above it: the next sync looks at them.
    pub fn forget_totals(&mut self, dir: &str) {
        let mut dir = dir;
        loop {
            self.set_tot(dir, None);
            if dir.is_empty() {
                break;
            }
            dir = parent_of(dir);
        }
    }

    /// The folders remembered, the synced folder itself (`""`) first.
    pub fn folders(&self) -> impl Iterator<Item = &str> + '_ {
        std::iter::once("").chain(self.nodes.iter().filter(|(_, node)| node.dir).map(|(path, _)| path.as_str()))
    }
}

/// What tells a local folder from any other: its file system and its inode.
/// (Not the device number: that of a btrfs subvolume changes from one start
/// of the computer to the next.)
pub fn folder_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let md = fs::metadata(path).ok().filter(|md| md.is_dir())?;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: a valid C string and a buffer of the right size; the buffer is
    // only read after the call said it filled it.
    let filled = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } == 0;
    let fsid = if filled { unsafe { stat.assume_init() }.f_fsid } else { 0 };
    Some((fsid, md.ino()))
}

/// One item of a Drive folder's listing, as far as the sync reads it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Remote {
    pub uid: String,
    pub parent: String,
    /// `None` if the name could not be read (decrypted).
    pub name: Option<String>,
    pub dir: bool,
    /// A plain file (not a photo, an album or something newer).
    pub file: bool,
    /// The size the uploader stated for the file's current version, and its
    /// SHA-1 (lowercase), where Drive knows them.
    pub size: Option<u64>,
    pub sha1: Option<String>,
    /// What it adds to its folders' totals.
    pub storage: u64,
    pub rev: u64,
    pub trashed: bool,
}

impl Remote {
    /// `None` for an entry without an id.
    pub fn parse(node: &Value) -> Option<Remote> {
        let kind = cli::node_type(node);
        let (size, sha1) = cli::node_claimed(node);
        Some(Remote {
            uid: cli::node_uid(node)?.to_string(),
            parent: cli::node_parent(node).unwrap_or_default().to_string(),
            name: cli::node_name(node),
            dir: kind == "folder",
            file: kind == "file",
            size,
            sha1,
            storage: cli::node_storage(node),
            rev: cli::node_version(node),
            trashed: cli::node_trashed(node),
        })
    }
}

/// The synced files and folders of a local folder.
#[derive(Debug, Clone, Default)]
pub struct Scan {
    pub entries: BTreeMap<String, Local>,
    /// Folders that could not be read: nothing is known about what is, or
    /// is not, below them.
    pub unreadable: Vec<String>,
}

impl Scan {
    /// True if nothing can be said about `path` (it lies in a folder that
    /// could not be read).
    pub fn unknown(&self, path: &str) -> bool {
        self.unreadable.iter().any(|dir| at_or_below(path, dir))
    }

    /// What was found below the folder `dir`.
    pub fn below<'a>(&'a self, dir: &str) -> impl Iterator<Item = (&'a String, &'a Local)> + 'a {
        range(&self.entries, dir, false)
    }
}

/// Looks through the local folder `root`. `dir_ok` and `file_ok` say which
/// folder and file names are synced. Fails if `root` itself cannot be read.
pub fn scan(root: &Path, dir_ok: &dyn Fn(&str) -> bool, file_ok: &dyn Fn(&OsStr) -> bool) -> io::Result<Scan> {
    let mut found = Scan::default();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let listing = match fs::read_dir(&dir) {
            Ok(listing) => listing,
            Err(err) if rel.is_empty() => return Err(err),
            Err(_) => {
                found.unreadable.push(rel);
                continue;
            }
        };
        for entry in listing {
            let Ok(entry) = entry else {
                if rel.is_empty() {
                    return Err(io::Error::other("the folder could not be read to its end"));
                }
                found.unreadable.push(rel.clone());
                break;
            };
            let name = entry.file_name();
            let Some(text) = name.to_str() else { continue };
            let Ok(md) = fs::symlink_metadata(entry.path()) else { continue };
            if md.is_dir() {
                if dir_ok(text) {
                    let path = join(&rel, text);
                    found.entries.insert(path.clone(), Local::of(&md));
                    stack.push((entry.path(), path));
                }
            } else if md.is_file() && file_ok(&name) {
                found.entries.insert(join(&rel, text), Local::of(&md));
            }
        }
    }
    Ok(found)
}

/// The remembered paths that are gone from the local folder: only the
/// topmost of each (a folder that is gone stands for everything in it), and
/// none of which nothing can be said.
pub fn vanished(links: &Links, scan: &Scan) -> Vec<String> {
    let mut gone: Vec<String> = Vec::new();
    for path in links.nodes.keys() {
        if scan.entries.get(path).is_some_and(|here| here.dir == links.nodes[path].dir) || scan.unknown(path) {
            continue;
        }
        if gone.last().is_some_and(|top| at_or_below(path, top)) {
            continue;
        }
        gone.push(path.clone());
    }
    gone
}

/// What was renamed or moved in the local folder since the last look: pairs
/// of the remembered path and the path the same file or folder has now,
/// outermost first. A file is the same if it has the inode, the size and
/// the date remembered for it; a folder, if it has the inode and still holds
/// what was in it. Anything less sure is left out: it then counts as one
/// item deleted and another one new, which changes nothing about where the
/// data ends up.
pub fn local_moves(links: &Links, scan: &Scan) -> Vec<(String, String)> {
    let mut by_ino: HashMap<u64, Vec<&String>> = HashMap::new();
    for (path, here) in &scan.entries {
        if !links.nodes.contains_key(path) {
            by_ino.entry(here.ino).or_default().push(path);
        }
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    for old in vanished(links, scan) {
        let Some(node) = links.get(&old).filter(|node| node.ino != 0) else { continue };
        let same = |new: &&&String| {
            let here = &scan.entries[new.as_str()];
            match node.dir {
                true => here.dir && same_folder(links, scan, &old, new),
                false => node.same_content(here),
            }
        };
        let candidates: Vec<&&String> = by_ino.get(&node.ino).map(|paths| paths.iter().filter(same).collect()).unwrap_or_default();
        if let [new] = candidates[..] {
            pairs.push((old, (*new).clone()));
        }
    }
    // (two remembered paths that claim the same place: neither is sure)
    let mut claims: HashMap<&str, usize> = HashMap::new();
    for (_, new) in &pairs {
        *claims.entry(new.as_str()).or_default() += 1;
    }
    let twice: BTreeSet<String> = claims.into_iter().filter(|(_, n)| *n > 1).map(|(new, _)| new.to_string()).collect();
    pairs.retain(|(_, new)| !twice.contains(new));
    pairs.sort_by_key(|(old, _)| depth(old));
    pairs
}

/// Whether the local folder `new` holds what the remembered folder `old`
/// held: every one of (up to eight of) its remembered files and folders is
/// there under its name with its inode.
fn same_folder(links: &Links, scan: &Scan, old: &str, new: &str) -> bool {
    links
        .children(old)
        .filter(|(_, child)| child.ino != 0)
        .take(8)
        .all(|(name, child)| scan.entries.get(&join(new, name)).is_some_and(|here| here.ino == child.ino && here.dir == child.dir))
}

/// What the person decided about what is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    /// Move it to the trash here. (Deleted here, see
    /// [`HeldItem::gone_here`]: move it to Drive's trash.)
    Remove,
    /// Keep it here and send it to Drive again. (Deleted here: fetch it
    /// from Drive again.)
    Keep,
}

/// A local file or folder that is no longer on Drive, and that a sync did
/// not remove on its own: because nothing proves it was deleted there (it
/// was found missing the first time its Drive folder was looked at), or
/// because Drive deleted more at once than the limit in the settings.
///
/// With `gone_here`, the other way round: an item that was deleted here
/// while Drive still has it, and that a sync did not move to Drive's trash
/// on its own (more were deleted here at once than the limit, or the folder
/// it was in is not the one remembered). Nothing is here then: `size`,
/// `mtime` and `ino` are not used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldItem {
    pub path: String,
    pub dir: bool,
    /// How many files it stands for.
    pub files: u64,
    /// Drive itself said, for this very item, that it is deleted. Otherwise
    /// the file is merely not there.
    pub proven: bool,
    /// A file that is merely not there: its size, date and inode when it was
    /// found. It is only ever removed while it still is what it was then.
    pub size: u64,
    pub mtime: i64,
    pub ino: u64,
    /// Deleted here, and still on Drive. The decisions then mean:
    /// [`Decision::Remove`] moves Drive's item to Drive's trash,
    /// [`Decision::Keep`] fetches it from Drive again.
    #[serde(skip_serializing_if = "is_false")]
    pub gone_here: bool,
    /// What the person decided, until it could be carried out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
}

impl Links {
    /// True if `path`, or a folder it lies in, is held.
    pub fn holds(&self, path: &str) -> bool {
        self.held.iter().any(|item| at_or_below(path, &item.path))
    }

    /// The held item that says `path`, or a folder it lies in, was deleted
    /// here while Drive still has it.
    pub fn held_gone(&self, path: &str) -> Option<&HeldItem> {
        self.held.iter().find(|item| item.gone_here && at_or_below(path, &item.path))
    }

    /// Holds an item, unless it or a folder it lies in is held already.
    pub fn hold(&mut self, item: HeldItem, now: i64) {
        if item.path.is_empty() || self.holds(&item.path) {
            return;
        }
        // (a folder takes the place of what was held inside it)
        self.held.retain(|held| !at_or_below(&held.path, &item.path));
        if self.held.is_empty() {
            self.held_found = now;
        }
        self.held.push(item);
    }

    /// No longer holds exactly `path`.
    pub fn release(&mut self, path: &str) {
        self.held.retain(|item| item.path != path);
        if self.held.is_empty() {
            self.held_found = 0;
        }
    }

    /// What is held, as the window and the command line read it.
    pub fn held_view(&self) -> Held {
        Held { items: self.held.clone(), found: self.held_found }
    }
}

/// What is held for a pair (`held.json`): written by the sync only, read by
/// the window and the command line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Held {
    pub items: Vec<HeldItem>,
    /// When the first of them was found (Unix seconds).
    pub found: i64,
}

impl Held {
    pub fn load(pair_state: &Path) -> Held {
        fs::read_to_string(pair_state.join(HELD_FILE)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    /// Writes it, or removes the file when nothing is held; and with it the
    /// list of the held paths for the file manager's marks
    /// ([`status::HELD_PATHS`]).
    pub fn save(&self, pair_state: &Path) -> io::Result<()> {
        let path = pair_state.join(HELD_FILE);
        let paths = pair_state.join(status::HELD_PATHS);
        if self.items.is_empty() {
            let _ = fs::remove_file(&paths);
            return match fs::remove_file(&path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        util::write_atomic(&path, text.as_bytes())?;
        util::write_atomic(&paths, &status::format_held(self.items.iter().map(|item| Path::new(&item.path))))
    }

    /// The items the person has not decided about yet.
    pub fn waiting(&self) -> impl Iterator<Item = &HeldItem> {
        self.items.iter().filter(|item| item.decision.is_none())
    }

    /// How many files wait for a decision.
    pub fn files(&self) -> u64 {
        self.waiting().map(|item| item.files.max(1)).sum()
    }
}

/// The person's answer about one held item, as it is handed to the next
/// sync: with the item as it was shown, so that it is never taken for
/// anything else that is held at the same place later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub item: HeldItem,
    pub decision: Decision,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Answers {
    answers: Vec<Answer>,
}

fn read_answers(pair_state: &Path) -> Vec<Answer> {
    let text = fs::read_to_string(pair_state.join(DECISION_FILE)).unwrap_or_default();
    serde_json::from_str::<Answers>(&text).map(|read| read.answers).unwrap_or_default()
}

/// The held items of a pair that still wait for the person's decision:
/// neither decided by a sync, nor answered since.
pub fn undecided(pair_state: &Path) -> Vec<HeldItem> {
    let answered = read_answers(pair_state);
    Held::load(pair_state).waiting().filter(|item| !answered.iter().any(|answer| answer.item == **item)).cloned().collect()
}

/// Records the person's decision about what is held for a pair and waits
/// for one: all of it, or only the items at the paths `only`. The next sync
/// carries it out. Returns how many items the decision is for.
pub fn decide(pair_state: &Path, decision: Decision, only: &[String]) -> io::Result<usize> {
    let mut answers = read_answers(pair_state);
    let chosen: Vec<HeldItem> = undecided(pair_state).into_iter().filter(|item| only.is_empty() || only.contains(&item.path)).collect();
    if chosen.is_empty() {
        return Ok(0);
    }
    let count = chosen.len();
    answers.extend(chosen.into_iter().map(|item| Answer { item, decision }));
    let text = serde_json::to_string(&Answers { answers }).map_err(io::Error::other)?;
    util::write_atomic(&pair_state.join(DECISION_FILE), text.as_bytes())?;
    Ok(count)
}

/// The answers that wait for the next sync of a pair (they are not taken).
pub fn answers_waiting(pair_state: &Path) -> Vec<Answer> {
    read_answers(pair_state)
}

/// Takes the person's answers: the sync that calls this carries them out.
pub fn take_answers(pair_state: &Path) -> Vec<Answer> {
    let answers = read_answers(pair_state);
    let _ = fs::remove_file(pair_state.join(DECISION_FILE));
    answers
}

impl Links {
    /// Notes the person's answers on the held items they were given for
    /// (see [`Answer`]). Returns how many items got one.
    pub fn answer(&mut self, answers: &[Answer]) -> usize {
        let mut count = 0;
        for answer in answers {
            if let Some(held) = self.held.iter_mut().find(|held| held.decision.is_none() && **held == answer.item) {
                held.decision = Some(answer.decision);
                count += 1;
            }
        }
        count
    }
}

/// Makes the next sync of a pair look through every Drive folder.
pub fn ask_full_look(pair_state: &Path) {
    let _ = fs::create_dir_all(pair_state);
    let _ = util::touch(&pair_state.join(FULL_LOOK_FILE));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(uid: &str, ino: u64) -> Node {
        Node { uid: uid.into(), size: 5, mtime: 10, changed: 10, ino, ..Node::default() }
    }

    fn here(ino: u64) -> Local {
        Local { dir: false, size: 5, mtime: 10, changed: 10, ino, dev: 1 }
    }

    fn dir_here(ino: u64) -> Local {
        Local { dir: true, ino, dev: 1, ..Local::default() }
    }

    fn sample() -> Links {
        let mut links = Links::new(&[], "root", (1, 1));
        links.insert("A", Node::folder("a", Some(&dir_here(2))));
        links.insert("A/x.txt", file("x", 3));
        links.insert("A/sub", Node::folder("s", Some(&dir_here(4))));
        links.insert("A/sub/y.txt", file("y", 5));
        assert_eq!(links.insert("A-b/z.txt", file("z", 6)), 1); // sorts between "A" and "A/…": must never count as below A
        links.insert("top.txt", file("t", 7));
        links
    }

    #[test]
    fn paths() {
        assert_eq!((parent_of("a/b/c"), name_of("a/b/c"), parent_of("a"), name_of("a")), ("a/b", "c", "", "a"));
        assert_eq!((join("", "a"), join("a", "b")), ("a".to_string(), "a/b".to_string()));
        assert!(at_or_below("a/b", "a") && at_or_below("a", "a") && at_or_below("a", ""));
        assert!(!at_or_below("ab", "a") && !at_or_below("a", "a/b") && !at_or_below("a-b/c", "a"));
        assert_eq!((depth(""), depth("a"), depth("a/b/c")), (0, 1, 3));
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_name("a b.txt") && valid_name(".hidden") && valid_name("…"));
        assert!(!valid_name(&"x".repeat(256)) && valid_name(&"x".repeat(255)));
    }

    #[test]
    fn what_is_remembered_can_be_found_moved_and_forgotten() {
        let mut links = sample();
        assert_eq!(links.path_of("y"), Some("A/sub/y.txt"));
        assert_eq!((links.path_of("root"), links.path_of(""), links.path_of("nope")), (Some(""), None, None));
        assert_eq!((links.folder_uid(""), links.folder_uid("A/sub"), links.folder_uid("top.txt")), (Some("root"), Some("s"), None));
        // the folder on the way to a file is remembered with it, without an id
        assert!(links.get("A-b").is_some_and(|node| node.dir && node.uid.is_empty()) && links.folder_uid("A-b").is_none());
        let names = |links: &Links, dir: &str| links.children(dir).map(|(name, _)| name.to_string()).collect::<Vec<_>>();
        assert_eq!(names(&links, ""), ["A", "A-b", "top.txt"]);
        assert_eq!(names(&links, "A"), ["sub", "x.txt"]);
        assert_eq!(names(&links, "A/sub"), ["y.txt"]);
        assert!(names(&links, "top.txt").is_empty() && names(&links, "none").is_empty());
        assert_eq!((links.files_at("A"), links.files_at(""), links.files_at("top.txt"), links.files_at("A-b")), (2, 4, 1, 1));
        assert_eq!(links.folders().collect::<Vec<_>>(), ["", "A", "A-b", "A/sub"]);

        // a folder is renamed with everything in it, and nothing else
        links.resend.insert("A/sub/y.txt".into());
        assert!(links.rename("A", "B"));
        assert_eq!(names(&links, ""), ["A-b", "B", "top.txt"]);
        assert_eq!((links.path_of("y"), links.path_of("a"), links.path_of("z")), (Some("B/sub/y.txt"), Some("B"), Some("A-b/z.txt")));
        assert!(links.resend.contains("B/sub/y.txt") && links.resend.len() == 1);
        // never onto something, into itself, or from nothing
        assert!(!links.rename("B", "A-b") && !links.rename("B", "B/in") && !links.rename("none", "C") && !links.rename("B", "B"));
        assert!(links.rename("B/sub/y.txt", "y.txt") && links.path_of("y") == Some("y.txt") && links.resend.contains("y.txt"));

        // an id is remembered in one place only
        links.insert("copy.txt", file("t", 9));
        assert_eq!(links.path_of("t"), Some("copy.txt"));
        assert!(links.get("top.txt").is_some_and(|node| node.uid.is_empty()));
        links.set_uid("top.txt", "t2");
        assert_eq!(links.path_of("t2"), Some("top.txt"));

        // forgetting a folder forgets what is in it
        let taken: Vec<String> = links.take("B").into_iter().map(|(path, _)| path).collect();
        assert_eq!(taken, ["B", "B/sub", "B/x.txt"]);
        assert!(links.path_of("a").is_none() && links.path_of("x").is_none() && links.path_of("z").is_some());
        links.forget("y.txt");
        assert!(links.resend.is_empty() && links.get("y.txt").is_none());
        assert!(links.take("").is_empty() && links.get("top.txt").is_some(), "the synced folder itself is never forgotten");
    }

    #[test]
    fn it_survives_being_written_and_read() {
        let dir = util::test_dir("links-file");
        let mut links = sample();
        links.seeded = true;
        links.set_seen("A", 77);
        links.set_tot("A", Some(Totals { size: 9, items: 3 }));
        links.set_tot("", Some(Totals { size: 10, items: 6 }));
        links.resend.insert("top.txt".into());
        links.save(&dir).unwrap();
        let read = Links::load(&dir).unwrap();
        assert_eq!(read.nodes, links.nodes);
        assert_eq!((read.path_of("y"), read.seen("A"), read.tot("A"), read.tot("")), (Some("A/sub/y.txt"), 77, Some(Totals { size: 9, items: 3 }), links.root_tot));
        assert!(read.seeded && read.resend.contains("top.txt") && read.root_uid == "root" && (read.local_fs, read.local_ino) == (1, 1));
        // totals above a path are dropped when something below changed
        let mut read = read;
        read.set_tot("A/sub", Some(Totals { size: 1, items: 1 }));
        read.totals_changed("A/sub/new.txt");
        assert_eq!((read.tot("A/sub"), read.tot("A"), read.tot("")), (None, None, None));
        read.set_tot("A/sub", Some(Totals { size: 1, items: 1 }));
        read.set_tot("A", Some(Totals { size: 2, items: 2 }));
        read.set_tot("", Some(Totals { size: 3, items: 3 }));
        read.forget_totals("A");
        assert_eq!((read.tot("A/sub"), read.tot("A"), read.tot("")), (Some(Totals { size: 1, items: 1 }), None, None));
        // a file of another version of this program, or a damaged one, is not used
        let text = fs::read_to_string(dir.join(LINKS_FILE)).unwrap();
        fs::write(dir.join(LINKS_FILE), text.replacen("\"version\":1", "\"version\":2", 1)).unwrap();
        assert!(Links::load(&dir).is_none());
        fs::write(dir.join(LINKS_FILE), "{").unwrap();
        assert!(Links::load(&dir).is_none());
        // nor one that names something outside the synced folder
        for bad in ["../outside.txt", "A//x", "/etc/passwd", "A/./x", ""] {
            let mut odd = sample();
            odd.nodes.insert(bad.to_string(), file("o", 9));
            odd.save(&dir).unwrap();
            assert!(Links::load(&dir).is_none(), "{bad:?}");
            let mut odd = sample();
            odd.held.push(HeldItem { path: bad.to_string(), ..HeldItem::default() });
            odd.save(&dir).unwrap();
            assert!(Links::load(&dir).is_none(), "held {bad:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_is_in_step_only_while_nothing_touched_it() {
        let node = Node::file_in_step("u", &here(3), 9);
        assert!(node.untouched(&here(3)) && node.same_content(&here(3)));
        // renamed or its permissions changed: the content is the same, but it is looked at again
        let renamed = Local { changed: 11, ..here(3) };
        assert!(!node.untouched(&renamed) && node.same_content(&renamed));
        let edited = Local { mtime: 11, changed: 11, ..here(3) };
        assert!(!node.untouched(&edited) && !node.same_content(&edited));
        let grown = Local { size: 6, ..here(3) };
        assert!(!node.untouched(&grown) && !node.same_content(&grown));
        // a file that waits for its upload is never in step
        let waiting = Node::file_waiting("u", &here(3));
        assert!(!waiting.untouched(&here(3)) && !waiting.same_content(&here(3)));
        let mut later = waiting.clone();
        later.set_in_step(&edited);
        assert!(later.untouched(&edited) && later.uid == "u");
        // a folder never is
        assert!(!Node::folder("d", None).same_content(&dir_here(1)));
    }

    fn scan_of(entries: &[(&str, Local)]) -> Scan {
        Scan { entries: entries.iter().map(|(path, here)| (path.to_string(), *here)).collect(), unreadable: Vec::new() }
    }

    #[test]
    fn what_was_renamed_or_moved_here_is_recognized() {
        let links = sample();
        let all = [
            ("A", dir_here(2)),
            ("A/x.txt", here(3)),
            ("A/sub", dir_here(4)),
            ("A/sub/y.txt", here(5)),
            ("A-b", dir_here(8)),
            ("A-b/z.txt", here(6)),
            ("top.txt", here(7)),
        ];
        assert!(vanished(&links, &scan_of(&all)).is_empty() && local_moves(&links, &scan_of(&all)).is_empty());

        // a file renamed, another moved into another folder
        let mut now = all.to_vec();
        now[1].0 = "A/renamed.txt";
        now[6].0 = "A/sub/top.txt";
        let scan = scan_of(&now);
        assert_eq!(vanished(&links, &scan), ["A/x.txt", "top.txt"]);
        assert_eq!(local_moves(&links, &scan), [("top.txt".to_string(), "A/sub/top.txt".to_string()), ("A/x.txt".to_string(), "A/renamed.txt".to_string())]);

        // a folder renamed: one move, whatever is in it
        let scan = scan_of(&[
            ("New", dir_here(2)),
            ("New/x.txt", here(3)),
            ("New/sub", dir_here(4)),
            ("New/sub/y.txt", here(5)),
            ("A-b", dir_here(8)),
            ("A-b/z.txt", here(6)),
            ("top.txt", here(7)),
        ]);
        assert_eq!(vanished(&links, &scan), ["A"]);
        assert_eq!(local_moves(&links, &scan), [("A".to_string(), "New".to_string())]);

        // a file that was changed as well is not the same file for sure
        let mut now = all.to_vec();
        now[1] = ("A/renamed.txt", Local { mtime: 11, changed: 11, ..here(3) });
        assert!(local_moves(&links, &scan_of(&now)).is_empty());
        // nor is another file that got the inode of a deleted one
        now[1] = ("A/other.txt", Local { size: 99, ..here(3) });
        assert!(local_moves(&links, &scan_of(&now)).is_empty());
        // nor a folder with the inode but without what was in it
        let mut now = all.to_vec();
        now[0].0 = "Fresh";
        now.retain(|(path, _)| !path.starts_with("A/"));
        assert!(local_moves(&links, &scan_of(&now)).is_empty());
        // two names for one file (hard links): not sure which one it is
        let mut now = all.to_vec();
        now[6].0 = "one.txt";
        now.push(("two.txt", here(7)));
        assert!(local_moves(&links, &scan_of(&now)).is_empty());
        // a deleted file is just gone
        let mut now = all.to_vec();
        now.remove(6);
        let scan = scan_of(&now);
        assert_eq!(vanished(&links, &scan), ["top.txt"]);
        assert!(local_moves(&links, &scan).is_empty());
        // and so is one in whose place a folder is now (and everything of a folder that became a file)
        let mut now = all.to_vec();
        now[6].1 = dir_here(70);
        now[2].1 = here(40);
        now.remove(3);
        assert_eq!(vanished(&links, &scan_of(&now)), ["A/sub", "top.txt"]);
        // nothing is said about what lies in a folder that cannot be read
        let mut scan = scan_of(&all[..1]);
        scan.entries.insert("A-b".into(), dir_here(8));
        scan.entries.insert("A-b/z.txt".into(), here(6));
        scan.entries.insert("top.txt".into(), here(7));
        scan.unreadable.push("A".into());
        assert!(vanished(&links, &scan).is_empty() && scan.unknown("A/sub/y.txt") && !scan.unknown("A-b/z.txt"));
    }

    #[test]
    fn a_folder_is_looked_through_by_its_rules() {
        let dir = util::test_dir("links-scan");
        for path in ["Docs/a.txt", "Docs/deep/b.txt", "Docs/skip/c.txt", "Docs/draft.tmp", "top.txt"] {
            fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            fs::write(dir.join(path), "x").unwrap();
        }
        fs::create_dir_all(dir.join("Empty")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.join("Docs/link")).unwrap();
        std::os::unix::fs::symlink(dir.join("Docs"), dir.join("LinkedDir")).unwrap();
        let found = scan(&dir, &|name| name != "skip", &|name| !name.as_encoded_bytes().ends_with(b".tmp")).unwrap();
        let paths: Vec<&str> = found.entries.keys().map(String::as_str).collect();
        assert_eq!(paths, ["Docs", "Docs/a.txt", "Docs/deep", "Docs/deep/b.txt", "Empty", "top.txt"]);
        assert_eq!(found.below("Docs").map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["Docs/a.txt", "Docs/deep", "Docs/deep/b.txt"]);
        assert_eq!((found.below("").count(), found.below("Empty").count(), found.below("top.txt").count()), (6, 0, 0));
        assert!(found.entries["Docs"].dir && !found.entries["top.txt"].dir && found.entries["top.txt"].size == 1 && found.unreadable.is_empty());
        assert_eq!(Some(found.entries["top.txt"]), Local::at(&dir.join("top.txt")));
        assert!(Local::at(&dir.join("Docs/link")).is_none() && Local::at(&dir.join("missing")).is_none());
        // a folder that cannot be read is named; the folder itself must be readable
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("Docs/deep"), fs::Permissions::from_mode(0o000)).unwrap();
        let found = scan(&dir, &|_| true, &|_| true).unwrap();
        // (a superuser reads everything)
        if fs::read_dir(dir.join("Docs/deep")).is_err() {
            assert_eq!(found.unreadable, ["Docs/deep"]);
            assert!(found.entries.contains_key("Docs/deep") && !found.entries.contains_key("Docs/deep/b.txt"));
        }
        fs::set_permissions(dir.join("Docs/deep"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scan(&dir.join("missing"), &|_| true, &|_| true).is_err());
        // a folder is told from another one, and from one made anew in its place
        let docs = folder_identity(&dir.join("Docs")).unwrap();
        assert_eq!(folder_identity(&dir.join("Docs")), Some(docs));
        assert_ne!(folder_identity(&dir.join("Empty")), Some(docs));
        assert!(folder_identity(&dir.join("top.txt")).is_none() && folder_identity(&dir.join("missing")).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn listing_entries() {
        let node = serde_json::json!({
            "uid": "v~f", "parentUid": "v~p", "name": {"ok": true, "value": "a.txt"}, "type": "file", "totalStorageSize": 70,
            "activeRevision": {"uid": "v~f~r", "claimedSize": 6}
        });
        let remote = Remote::parse(&node).unwrap();
        assert_eq!((remote.uid.as_str(), remote.parent.as_str(), remote.name.as_deref()), ("v~f", "v~p", Some("a.txt")));
        assert!(remote.file && !remote.dir && !remote.trashed && remote.rev != 0);
        assert_eq!((remote.size, remote.storage), (Some(6), 70));
        let folder = Remote::parse(&serde_json::json!({"uid": "v~d", "name": {"ok": false}, "type": "folder", "trashTime": "2026-01-01T00:00:00Z"})).unwrap();
        assert!(folder.dir && !folder.file && folder.name.is_none() && folder.trashed && folder.rev == 0 && folder.parent.is_empty());
        let photo = Remote::parse(&serde_json::json!({"uid": "v~x", "name": "p.jpg", "type": "photo"})).unwrap();
        assert!(!photo.dir && !photo.file);
        assert!(Remote::parse(&serde_json::json!({"name": "no id"})).is_none());
    }

    #[test]
    fn what_is_held_waits_for_a_decision() {
        let dir = util::test_dir("links-held");
        assert!(Held::load(&dir).items.is_empty() && decide(&dir, Decision::Remove, &[]).unwrap() == 0);
        let item = |path: &str, dir: bool, files: u64| HeldItem { path: path.into(), dir, files, ..HeldItem::default() };
        let mut links = sample();
        links.hold(item("A/x.txt", false, 1), 100);
        links.hold(item("A/x.txt", false, 1), 200);
        links.hold(item("B", true, 40), 300);
        links.hold(item("", true, 9), 300); // never the synced folder itself
        assert_eq!((links.held.len(), links.held_found), (2, 100));
        assert!(links.holds("B/deep/file") && links.holds("A/x.txt") && !links.holds("A") && !links.holds("A/x.txt.bak") && !links.holds(""));
        // a folder takes the place of what was held inside it
        links.hold(item("A", true, 7), 400);
        assert_eq!(links.held.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["B", "A"]);
        assert_eq!((links.held_view().files(), links.held_found), (47, 100));

        // it is written with what is remembered, and shown from a file of its own
        links.save(&dir).unwrap();
        links.held_view().save(&dir).unwrap();
        assert_eq!(Links::load(&dir).unwrap().held, links.held);
        assert_eq!(Held::load(&dir), links.held_view());

        // an answer is for exactly the items that were shown
        assert_eq!(undecided(&dir).len(), 2);
        assert_eq!(decide(&dir, Decision::Keep, &["B".to_string(), "nothing/here".to_string()]).unwrap(), 1);
        assert_eq!(undecided(&dir).iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["A"], "what was answered waits for the sync, not for the person");
        assert_eq!(decide(&dir, Decision::Keep, &["B".to_string()]).unwrap(), 0, "it is answered once");
        assert_eq!(decide(&dir, Decision::Remove, &[]).unwrap(), 1, "all that still waits");
        assert!(undecided(&dir).is_empty());
        let answers = answers_waiting(&dir);
        assert_eq!(answers.iter().map(|a| (a.item.path.as_str(), a.decision)).collect::<Vec<_>>(), [("B", Decision::Keep), ("A", Decision::Remove)]);
        assert_eq!(take_answers(&dir), answers);
        assert!(take_answers(&dir).is_empty() && !dir.join(DECISION_FILE).exists(), "they are taken once");
        // the sync notes them on what is held; an answer about an item that changed since is for nothing
        let mut other = links.clone();
        other.held[1].files = 8;
        assert_eq!(other.answer(&answers), 1);
        assert_eq!((other.held[0].decision, other.held[1].decision), (Some(Decision::Keep), None));
        assert_eq!(links.answer(&answers), 2);
        assert_eq!(links.answer(&answers), 0, "what has an answer does not get another");
        // what has an answer does not wait for one
        links.held_view().save(&dir).unwrap();
        assert_eq!((Held::load(&dir).waiting().count(), Held::load(&dir).files(), undecided(&dir).len()), (0, 0, 0));
        assert_eq!(decide(&dir, Decision::Keep, &[]).unwrap(), 0);
        // a rename takes what is held along
        let mut moved = sample();
        moved.hold(item("A/sub/x.txt", false, 1), 1);
        moved.hold(item("Aside/y.txt", false, 1), 1);
        assert!(moved.rename("A", "Z"));
        assert_eq!(moved.held.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["Z/sub/x.txt", "Aside/y.txt"]);

        links.release("B");
        links.release("A");
        assert!(links.held.is_empty() && links.held_found == 0);
        links.held_view().save(&dir).unwrap();
        assert!(!dir.join(HELD_FILE).exists() && decide(&dir, Decision::Remove, &[]).unwrap() == 0);
        links.held_view().save(&dir).unwrap();
        ask_full_look(&dir);
        assert!(dir.join(FULL_LOOK_FILE).exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
