//! Drive's change stream: which items changed on Drive, by their ids.
//!
//! Proton's CLI has no command for it, so a second program reads it: the
//! events helper (`helper/` in this repository), built from the source of
//! Proton's CLI with two commands added, `events list` and `events watch`.
//! It only reads. It is not Proton's CLI: it names itself to Proton's
//! servers as an external application and keeps a login of its own.
//!
//! A sync asks the helper what changed after the position it remembered
//! ([`Position`]) and looks at exactly those Drive folders
//! (`engine/changes.rs`). The position moves on only once they were looked
//! at, so a change is never told once and then lost. [`watch`] keeps the
//! helper's `events watch` running and starts a sync when it prints a
//! change, or when something changes in a synced folder here.
//!
//! Nothing here is used unless the settings name the helper
//! ([`crate::config::Config::events_path`]).

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{Cli, CliError, CliResult};
use crate::links::{self, Links};
use crate::{paths, util};

/// In a pair's state folder: where in the change stream the pair is.
pub const POSITION_FILE: &str = "drive-events.json";
/// The helper's file name.
pub const PROGRAM: &str = "proton-drive-events";
/// In the state folder: the next sync was started because something
/// changed, and looks only where it changed (see [`crate::engine::run`]).
pub const QUICK_FILE: &str = "quick-run";
/// In the base state directory while the events helper is found not to be
/// signed in (by the watcher or a sync); gone once it answers again. The
/// window and the tray show it, as nothing else would: every sync then
/// looks through far more Drive folders.
pub const SIGNED_OUT_FILE: &str = "events-signed-out";

/// Notes whether the events helper was just found signed out.
pub fn note_signed_out(state_dir: &Path, signed_out: bool) {
    let path = state_dir.join(SIGNED_OUT_FILE);
    if !signed_out {
        let _ = fs::remove_file(&path);
    } else if !path.exists() {
        let _ = fs::create_dir_all(state_dir);
        let _ = util::touch(&path);
    }
}

/// Whether the events helper was last found signed out.
pub fn signed_out(state_dir: &Path) -> bool {
    state_dir.join(SIGNED_OUT_FILE).exists()
}

/// A place in the change stream of one tree on Drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// The tree (the id of the volume the Drive folder is in).
    pub scope: String,
    /// The last event that was dealt with.
    pub id: String,
}

impl Position {
    pub fn load(pair_state: &Path) -> Option<Position> {
        let text = fs::read_to_string(pair_state.join(POSITION_FILE)).ok()?;
        serde_json::from_str::<Position>(&text).ok().filter(|at| !at.scope.is_empty() && !at.id.is_empty())
    }

    pub fn save(&self, pair_state: &Path) -> io::Result<()> {
        let text = serde_json::to_string(self).map_err(io::Error::other)?;
        util::write_atomic(&pair_state.join(POSITION_FILE), text.as_bytes())
    }

    pub fn forget(pair_state: &Path) {
        let _ = fs::remove_file(pair_state.join(POSITION_FILE));
    }
}

/// One item that changed on Drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub node: String,
    /// The folder it is in now (was in, for a deleted one); empty if not told.
    pub parent: String,
}

/// What the helper answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub scope: String,
    /// The position to ask from next time.
    pub latest: String,
    /// Drive no longer tells what changed since the position asked from.
    pub refresh: bool,
    /// The tree is gone.
    pub removed: bool,
    pub events: Vec<Event>,
}

impl Batch {
    fn parse(value: &Value) -> Option<Batch> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
        let events = value
            .get("events")?
            .as_array()?
            .iter()
            .filter_map(|event| {
                let node = event.get("nodeUid").and_then(Value::as_str).filter(|uid| !uid.is_empty())?;
                let parent = event.get("parentNodeUid").and_then(Value::as_str).unwrap_or_default();
                Some(Event { node: node.to_string(), parent: parent.to_string() })
            })
            .collect();
        Some(Batch { scope: text("scope").filter(|scope| !scope.is_empty())?, latest: text("latestEventId")?, refresh: flag("refresh"), removed: flag("removed"), events })
    }

    /// The Drive folders, where they are here, that have to be looked at:
    /// the folder each changed item is in now, and the folder it was in
    /// when it was last seen (it may have been moved away). An item in a
    /// folder that is not remembered is found when that folder is: it is
    /// new, and everything in a new folder is looked at.
    pub fn folders(&self, links: &Links) -> BTreeSet<String> {
        let mut folders = BTreeSet::new();
        for event in &self.events {
            if let Some(path) = links.path_of(&event.parent) {
                folders.insert(path.to_string());
            }
            if let Some(path) = links.path_of(&event.node).filter(|path| !path.is_empty()) {
                folders.insert(links::parent_of(path).to_string());
            }
        }
        folders
    }
}

/// Whether the item `uid` is in the tree `scope` (an id is the volume's id,
/// `~`, and the item's own).
pub fn in_scope(uid: &str, scope: &str) -> bool {
    uid.strip_prefix(scope).is_some_and(|rest| rest.starts_with('~'))
}

/// A line of `events watch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// Something changed on Drive.
    Change,
    /// Where the stream is now: nothing changed, but the helper has asked Drive.
    Position,
    /// Not about the stream.
    Other,
    /// The tree is gone: the helper stops.
    Removed,
}

pub fn parse_line(line: &str) -> Line {
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else { return Line::Other };
    match value.get("type").and_then(Value::as_str) {
        Some("node_created" | "node_updated" | "node_deleted" | "refresh") => Line::Change,
        Some("removed") => Line::Removed,
        Some("position") => Line::Position,
        _ => Line::Other,
    }
}

/// Where the installer puts the helper.
pub fn default_path() -> PathBuf {
    paths::home().join(".local/bin").join(PROGRAM)
}

/// The events helper.
#[derive(Debug, Clone)]
pub struct Helper {
    cli: Cli,
}

impl Helper {
    pub fn new(program: PathBuf) -> Helper {
        Helper { cli: Cli::new(program) }
    }

    /// `$PROTON_DRIVE_EVENTS` (for trials), else the path in the settings.
    /// `None` when neither names a file: the change stream is not used.
    pub fn find(configured: &str) -> Option<Helper> {
        if let Some(path) = env::var_os("PROTON_DRIVE_EVENTS").map(PathBuf::from).filter(|path| path.is_file()) {
            return Some(Helper::new(path));
        }
        let configured = configured.trim();
        if configured.is_empty() {
            return None;
        }
        Some(paths::expand_tilde(configured)).filter(|path| path.is_file()).map(Helper::new)
    }

    pub fn program(&self) -> &Path {
        &self.cli.binary
    }

    /// What changed after `since`; without it, only where the stream is now.
    pub fn list(&self, since: Option<&str>) -> CliResult<Batch> {
        let mut args = vec!["events", "list"];
        if let Some(since) = since {
            args.extend(["--since", since]);
        }
        let value = self.cli.run_json(&args)?;
        Batch::parse(&value).ok_or_else(|| CliError::BadOutput(util::truncate(&value.to_string(), 200)))
    }

    /// Whether the helper is signed in (it answers where the stream is).
    pub fn signed_in(&self) -> CliResult<bool> {
        match self.list(None) {
            Ok(_) => Ok(true),
            Err(CliError::NotLoggedIn) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Ends the helper's login.
    pub fn sign_out(&self) -> CliResult<()> {
        self.cli.run_text(&["auth", "logout"]).map(drop)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn signed_out_is_noted_until_the_helper_answers() {
        let dir = crate::util::test_dir("events-signed-out");
        let state = dir.join("state");
        assert!(!signed_out(&state));
        note_signed_out(&state, true);
        note_signed_out(&state, true);
        assert!(signed_out(&state));
        note_signed_out(&state, false);
        assert!(!signed_out(&state));
        note_signed_out(&state, false);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use super::*;
    use crate::links::Node;

    #[test]
    fn a_batch_is_read_and_names_the_folders_to_look_at() {
        let value: Value = serde_json::from_str(
            r#"{"scope":"vol","latestEventId":"e9","refresh":false,"removed":false,"events":[
                {"eventId":"e7","type":"node_created","nodeUid":"vol~new","parentNodeUid":"vol~docs","isTrashed":false},
                {"eventId":"e8","type":"node_updated","nodeUid":"vol~a","parentNodeUid":"vol~other","isTrashed":false},
                {"eventId":"e9","type":"node_deleted","nodeUid":"vol~top","unresolved":"deleted"},
                {"eventId":"e9","type":"node_updated","nodeUid":"vol~far","parentNodeUid":"vol~elsewhere"},
                {"eventId":"e9","type":"node_updated","parentNodeUid":"vol~docs"}]}"#,
        )
        .unwrap();
        let batch = Batch::parse(&value).unwrap();
        assert_eq!((batch.scope.as_str(), batch.latest.as_str(), batch.refresh, batch.removed), ("vol", "e9", false, false));
        assert_eq!(batch.events.len(), 4, "an event without an item's id says nothing");
        assert_eq!(batch.events[2], Event { node: "vol~top".into(), parent: String::new() });

        let mut links = Links::new(&[], "vol~root", (1, 1));
        for (path, uid) in [("Docs", "vol~docs"), ("Docs/sub", "vol~sub"), ("Other", "vol~other")] {
            links.insert(path, Node::folder(uid, None));
        }
        links.insert("Docs/sub/a.txt", Node { uid: "vol~a".into(), ..Node::default() });
        links.insert("top.txt", Node { uid: "vol~top".into(), ..Node::default() });
        // the folder the new item is in; where the moved one is now and where it was; the folder of the deleted one
        let folders: Vec<String> = batch.folders(&links).into_iter().collect();
        assert_eq!(folders, ["", "Docs", "Docs/sub", "Other"]);

        assert!(Batch::parse(&serde_json::json!({"scope": "vol", "events": []})).is_none());
        assert!(Batch::parse(&serde_json::json!({"latestEventId": "e1", "events": []})).is_none());
        assert!(in_scope("vol~root", "vol") && !in_scope("volume~root", "vol") && !in_scope("vol", "vol"));
    }

    #[test]
    fn the_lines_of_a_watch() {
        assert_eq!(parse_line(r#"{"eventId":"e1","type":"node_updated","nodeUid":"v~a","at":"2026-01-01T00:00:00Z"}"#), Line::Change);
        assert_eq!(parse_line(r#"{"type":"refresh","eventId":"e2"}"#), Line::Change);
        assert_eq!(parse_line(r#"{"type":"position","eventId":"e2"}"#), Line::Position);
        assert_eq!(parse_line(r#"{"type":"removed"}"#), Line::Removed);
        assert_eq!(parse_line("Update recommended"), Line::Other);
    }

    #[test]
    fn a_position_is_kept_and_forgotten() {
        let dir = std::env::temp_dir().join(format!("pds-events-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(Position::load(&dir), None);
        let at = Position { scope: "vol".into(), id: "e5".into() };
        at.save(&dir).unwrap();
        assert_eq!(Position::load(&dir), Some(at));
        fs::write(dir.join(POSITION_FILE), r#"{"scope":"","id":"e5"}"#).unwrap();
        assert_eq!(Position::load(&dir), None);
        Position::forget(&dir);
        assert!(!dir.join(POSITION_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
