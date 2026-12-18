//! Thin wrapper around Proton's official `proton-drive` CLI.
//!
//! Ported from `proton_drive_desktop/cli.py` of VoxHash's proton-drive-desktop
//! (MIT): JSON mode for metadata commands, and a pseudo-terminal for transfers
//! so the CLI prints its progress lines, which are scraped into events.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::paths;

pub const CLI_DOWNLOAD_URL: &str = "https://proton.me/download/drive/cli/index.html";
pub const CLI_HELP_URL: &str = "https://proton.me/support/drive-cli";
pub const DRIVE_WEB_URL: &str = "https://drive.proton.me";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// The `proton-drive` program is not installed.
    NotFound,
    /// The CLI has no login session.
    NotLoggedIn,
    /// Stopped by the user.
    Cancelled,
    /// The CLI reported a failure; the text is its output.
    Failed(String),
    /// The CLI printed something that is not the expected JSON.
    BadOutput(String),
    /// The CLI could not be run.
    Io(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::NotFound => write!(f, "The proton-drive program was not found. Install Proton's Drive CLI or set its path in Settings."),
            CliError::NotLoggedIn => write!(f, "Not signed in to Proton Drive. Sign in to continue."),
            CliError::Cancelled => write!(f, "Cancelled"),
            CliError::Failed(text) => write!(f, "{text}"),
            CliError::BadOutput(text) => write!(f, "Unexpected output from proton-drive: {text}"),
            CliError::Io(text) => write!(f, "Could not run proton-drive: {text}"),
        }
    }
}

impl std::error::Error for CliError {}

pub type CliResult<T> = Result<T, CliError>;

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap());
static PROGRESS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]?\s*(\d+(?:\.\d+)?)%\s+(.+?)\s+\(([^)]+)\)\s*$").unwrap());
static QUEUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:ℹ\s*)?(Uploaded|Downloaded)\s+(\d+)\s*\|\s*Queued\s+(\d+)\s*$").unwrap());
static SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*(Uploaded|Downloaded):\s+(.+)$").unwrap());
static DONE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[✅✔]\s*(.+?)\s*$").unwrap());
static NEWER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)A newer version is available:\s*(\d+\.\d+\.\d+)\s*\(you have\s*(\d+\.\d+\.\d+)\)").unwrap()
});
static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+\.\d+\.\d+)").unwrap());
static GONE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)node not found|file or folder not found|not found|does not exist|no such (file|node|item)|path does not exist|code[=:\s]*2501",
    )
    .unwrap()
});
static TRANSIENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)timed?\s*out|timeout|temporarily|please retry|try again|",
        r"connection reset|connection refused|connection aborted|",
        r"broken pipe|\beof\b|network is unreachable|temporary failure|",
        r"name resolution|dns (error|failure)|",
        r"\b429\b|\b502\b|\b503\b|\b504\b|",
        r"500 internal|service unavailable|code[=:\s]*200501|",
        r"database is locked|sqlite_busy"
    ))
    .unwrap()
});
static FAILED_ZERO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(failed|errors?):?\s+0\b").unwrap());

pub fn strip_ansi(text: &str) -> String {
    ANSI_RE.replace_all(text, "").into_owned()
}

/// The CLI says there is no login session.
pub fn is_auth_failure(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("need to login") || lower.contains("not logged in")
}

/// An upload failed only because no preview picture could be made of a file
/// (the CLI then names its `--skip-thumbnails` option).
pub fn is_thumbnail_failure(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("skip-thumbnails") || lower.contains("failed to generate thumbnail")
}

/// The CLI says the remote item does not exist.
pub fn is_not_found(text: &str) -> bool {
    GONE_RE.is_match(text)
}

/// A network or server hiccup that is worth another attempt.
pub fn is_transient(text: &str) -> bool {
    !is_auth_failure(text) && TRANSIENT_RE.is_match(text)
}

static MISSING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\W*(item|node|file or folder) not found\b|code[=:\s]*2501").unwrap());

/// The CLI says, in its own words for exactly that, that the item asked for
/// is not on Drive. Stricter than [`is_not_found`], which also takes other
/// errors that mention something missing: this one decides whether a local
/// copy is removed, so a sign-in problem, a network hiccup or any other
/// wording never counts.
pub fn is_missing_node(text: &str) -> bool {
    !is_auth_failure(text) && !is_transient(text) && MISSING_RE.is_match(text)
}

/// The CLI refused a rename, a move or a new folder because an item of that
/// name is already there.
pub fn is_name_taken(text: &str) -> bool {
    text.to_lowercase().contains("already exists")
}

/// How often a command that found the CLI's database busy is run again, and
/// the wait before the first retry (it grows with each one).
const BUSY_RETRIES: u32 = 6;
const BUSY_WAIT: Duration = Duration::from_millis(400);

/// The CLI could not use its local database because another of its processes
/// was writing to it.
pub fn is_busy(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("database is locked") || lower.contains("sqlite_busy")
}

/// A transfer output line that reports a failure: it starts with `Failed` or
/// `Error` (after any symbol the CLI puts in front), except counters such as
/// `Failed: 0` and the per-item lists (`  - name`), where a file may simply be
/// called "Error log.txt".
pub fn is_failure_line(line: &str) -> bool {
    if line.trim_start().starts_with("- ") {
        return false;
    }
    let lower = line.trim_start_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    (lower.starts_with("failed") || lower.starts_with("error")) && !FAILED_ZERO_RE.is_match(&lower)
}

/// One scraped line of transfer output.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TransferProgress {
    pub percent: Option<f64>,
    pub name: String,
    pub size_label: String,
    pub completed: Option<u64>,
    pub queued: Option<u64>,
    pub summary: String,
}

impl TransferProgress {
    pub fn status_text(&self) -> String {
        if !self.summary.is_empty() {
            return self.summary.clone();
        }
        if let Some(percent) = self.percent {
            let mut text = if self.name.is_empty() { String::new() } else { format!("{} — ", self.name) };
            text.push_str(&format!("{percent:.1}%"));
            if !self.size_label.is_empty() {
                text.push_str(&format!(" ({})", self.size_label));
            }
            return text;
        }
        if let (Some(done), Some(queued)) = (self.completed, self.queued) {
            return format!("{done} done, {queued} queued");
        }
        self.name.clone()
    }
}

/// Parses one spinner / queue / summary line of `proton-drive` transfer output.
pub fn parse_transfer_line(line: &str) -> Option<TransferProgress> {
    let cleaned = strip_ansi(line);
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "Transfer summary:" {
        return None;
    }
    if let Some(c) = PROGRESS_RE.captures(cleaned) {
        return Some(TransferProgress {
            percent: c[1].parse().ok(),
            name: c[2].trim().to_string(),
            size_label: c[3].trim().to_string(),
            ..Default::default()
        });
    }
    if let Some(c) = QUEUE_RE.captures(cleaned) {
        return Some(TransferProgress {
            completed: c[2].parse().ok(),
            queued: c[3].parse().ok(),
            ..Default::default()
        });
    }
    if let Some(c) = SUMMARY_RE.captures(cleaned) {
        return Some(TransferProgress { summary: format!("{}: {}", &c[1], c[2].trim()), ..Default::default() });
    }
    if let Some(c) = DONE_RE.captures(cleaned) {
        return Some(TransferProgress { name: c[1].trim().to_string(), percent: Some(100.0), ..Default::default() });
    }
    None
}

/// Parsed `proton-drive version` output.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VersionInfo {
    pub raw: String,
    pub cli_version: String,
    pub latest: bool,
    pub newest_version: String,
}

impl VersionInfo {
    pub fn update_available(&self) -> bool {
        !self.latest && !self.newest_version.is_empty() && self.newest_version != self.cli_version
    }

    pub fn summary(&self) -> String {
        if self.cli_version.is_empty() {
            self.raw.lines().next().unwrap_or("Official CLI").to_string()
        } else if self.update_available() {
            format!("CLI {} — {} available", self.cli_version, self.newest_version)
        } else if self.latest {
            format!("CLI {} — latest", self.cli_version)
        } else {
            format!("CLI {}", self.cli_version)
        }
    }
}

pub fn parse_version_output(text: &str) -> VersionInfo {
    let raw = text.trim().to_string();
    let lines: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let app = lines.iter().find_map(|l| l.strip_prefix("Proton Drive CLI ")).unwrap_or("").trim();
    let after_at = app.split_once('@').map_or(app, |(_, v)| v);
    let mut cli_version = SEMVER_RE.captures(after_at).map(|c| c[1].to_string()).unwrap_or_default();
    let latest = lines.contains(&"You are running the latest version.");
    let mut newest_version = if latest { cli_version.clone() } else { String::new() };
    if let Some(c) = lines.iter().find_map(|l| NEWER_RE.captures(l)) {
        newest_version = c[1].to_string();
        if cli_version.is_empty() {
            cli_version = c[2].to_string();
        }
    }
    VersionInfo { raw, cli_version, latest, newest_version }
}

/// A value the CLI wraps as `{"ok": true, "value": …}` when it had to be
/// decrypted, or gives as a plain string.
pub fn result_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(map) => match (map.get("ok").and_then(Value::as_bool), map.get("value").and_then(Value::as_str)) {
            (Some(true), Some(v)) if !v.is_empty() => Some(v.to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// The node's name, if it could be decrypted.
pub fn node_name(node: &Value) -> Option<String> {
    result_value(node.get("name")?)
}

pub fn node_type(node: &Value) -> &str {
    node.get("type").and_then(Value::as_str).unwrap_or("")
}

/// The node's id on Drive.
pub fn node_uid(node: &Value) -> Option<&str> {
    node.get("uid").and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The id of the folder a node lies in (none for the top folder).
pub fn node_parent(node: &Value) -> Option<&str> {
    node.get("parentUid").and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// True if the node is in Drive's trash.
pub fn node_trashed(node: &Value) -> bool {
    node.get("trashTime").is_some_and(|time| !time.is_null())
}

/// The bytes a node takes on Drive, as a folder's [`Totals`] count them.
pub fn node_storage(node: &Value) -> u64 {
    node.get("totalStorageSize").and_then(Value::as_u64).unwrap_or(0)
}

/// A short fingerprint of a file's current version on Drive: another one
/// whenever a new version was put there, the same after a rename or a move.
/// `0` if the node does not tell.
pub fn node_version(node: &Value) -> u64 {
    use sha1::{Digest, Sha1};
    let Some(revision) = node.get("activeRevision") else { return 0 };
    let text = match revision.get("uid").and_then(Value::as_str).filter(|uid| !uid.is_empty()) {
        Some(uid) => uid.to_string(),
        None => {
            let (size, sha1) = node_claimed(node);
            let made = revision.get("creationTime").and_then(Value::as_str).unwrap_or_default();
            if size.is_none() && sha1.is_none() && made.is_empty() {
                return 0;
            }
            format!("{size:?} {sha1:?} {made}")
        }
    };
    let digest = Sha1::digest(text.as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first).max(1)
}

/// What the CLI answers for each item of a `move` or a `trash`:
/// `[{"uid": …, "ok": true}]`, or `"ok": false` with the reason. Its exit
/// status is 0 either way.
/// What sharing an item can give: view it, or also change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareRole {
    Viewer,
    Editor,
}

impl ShareRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ShareRole::Viewer => "viewer",
            ShareRole::Editor => "editor",
        }
    }
}

/// One person an item is shared with, or invited to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharePerson {
    pub email: String,
    /// As Drive says it: viewer, editor, admin...
    pub role: String,
    /// Invited, and has not accepted yet.
    pub pending: bool,
}

/// The item's public link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareLink {
    pub url: String,
    pub role: String,
    /// When it stops working, as Drive says it; empty if never.
    pub expires: String,
    pub has_password: bool,
}

/// Who has access to an item, from `sharing status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShareInfo {
    pub people: Vec<SharePerson>,
    pub link: Option<ShareLink>,
}

impl ShareInfo {
    /// Reads the answer of `sharing status -j`: `members`,
    /// `protonInvitations`, `nonProtonInvitations` and `urlAccess` (or
    /// nothing, for an item that is not shared).
    pub fn from_value(value: &Value) -> ShareInfo {
        let text = |v: &Value, keys: &[&str]| keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str)).unwrap_or("").to_string();
        let role = |v: &Value| {
            let role = text(v, &["role", "Role"]);
            role.to_ascii_lowercase()
        };
        let mut people = Vec::new();
        for (key, pending) in [("members", false), ("protonInvitations", true), ("nonProtonInvitations", true)] {
            for entry in value.get(key).and_then(Value::as_array).into_iter().flatten() {
                let email = text(entry, &["inviteeEmail", "email", "memberEmail"]);
                if !email.is_empty() {
                    people.push(SharePerson { email, role: role(entry), pending });
                }
            }
        }
        let link = value.get("urlAccess").or_else(|| value.get("publicLink")).filter(|v| v.is_object()).and_then(|v| {
            let url = text(v, &["url", "publicUrl", "PublicUrl"]);
            (!url.is_empty()).then(|| ShareLink {
                url,
                role: role(v),
                expires: text(v, &["expirationTime", "expiration"]),
                has_password: v.get("customPassword").is_some_and(|p| p.as_str().is_some_and(|p| !p.is_empty()) || p.as_bool() == Some(true)),
            })
        });
        ShareInfo { people, link }
    }

    pub fn is_shared(&self) -> bool {
        !self.people.is_empty() || self.link.is_some()
    }
}

/// Whether `text` can be given to the CLI as one email address (and not be
/// taken for an option).
pub fn is_email(text: &str) -> bool {
    !text.starts_with('-')
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
        && text.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !host.starts_with('.') && !host.ends_with('.') && !host.contains('@'))
}

fn item_result(value: Value) -> CliResult<()> {
    let Value::Array(items) = &value else {
        return Err(CliError::BadOutput(crate::util::truncate(&value.to_string(), 200)));
    };
    if items.is_empty() {
        return Err(CliError::BadOutput("no result for the item".to_string()));
    }
    for item in items {
        if item.get("ok").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let error = item.get("error").cloned().unwrap_or(Value::Null);
        let taken = error.get("existingNodeUid").is_some() || error.get("code").and_then(Value::as_u64) == Some(2500);
        return Err(CliError::Failed(if taken {
            "An item with that name already exists in the destination folder".to_string()
        } else {
            let said = error.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| error.to_string());
            format!("Drive refused it: {}", crate::util::truncate(&said, 200))
        }));
    }
    Ok(())
}

/// The path that reaches a node of "My files" by its id, however deep it
/// lies. The CLI looks an id up directly, where a path of names costs it one
/// request for each folder on the way.
pub fn uid_path(uid: &str) -> String {
    join_path(crate::config::REMOTE_ROOT, uid)
}

/// Drive's running totals for a folder (`filesystem size`): the bytes
/// everything below it takes and how many files and folders that is, the
/// trashed ones and older versions included. They cannot be compared with a
/// local folder, but as long as they stay the same, nothing was added to the
/// folder on Drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Totals {
    pub size: u64,
    pub items: u64,
}

/// Size in bytes of a file node.
pub fn node_size(node: &Value) -> Option<u64> {
    if !matches!(node_type(node), "file" | "photo") {
        return None;
    }
    let rev = node.get("activeRevision");
    ["claimedSize", "storageSize"]
        .iter()
        .find_map(|key| rev?.get(key)?.as_u64())
        .or_else(|| node.get("totalStorageSize")?.as_u64())
}

/// Size and SHA-1 the uploader claimed for the file's current revision.
pub fn node_claimed(node: &Value) -> (Option<u64>, Option<String>) {
    let rev = node.get("activeRevision");
    let size = rev.and_then(|r| r.get("claimedSize")).and_then(Value::as_u64);
    let sha1 = rev
        .and_then(|r| r.get("claimedDigests"))
        .and_then(|d| d.get("sha1"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    (size, sha1)
}

/// When the file's current version was put on Drive (Unix seconds, by
/// Drive's clock).
pub fn revision_time(node: &Value) -> Option<i64> {
    let text = node.get("activeRevision")?.get("creationTime")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|time| time.timestamp())
}

/// The sign-in address in a line printed by `auth login`, if there is one.
pub fn login_url(line: &str) -> Option<&str> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest.find(|c: char| c.is_whitespace() || c.is_control()).unwrap_or(rest.len());
    Some(&rest[..end])
}

/// The account's e-mail address, as found on any of its nodes.
pub fn account_email(nodes: &[Value]) -> Option<String> {
    nodes.iter().find_map(|node| {
        node.get("ownedBy")
            .and_then(|o| o.get("email"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| result_value(node.get("keyAuthor")?))
    })
}

/// The id of a pending invitation (`invitation list`).
pub fn invitation_uid(item: &Value) -> Option<String> {
    ["uid", "invitationUid"]
        .iter()
        .find_map(|key| item.get(key)?.as_str().filter(|s| !s.is_empty()))
        .map(str::to_string)
}

/// What an invitation is for: the shared item's name when it can be read.
pub fn invitation_name(item: &Value) -> String {
    item.get("node")
        .and_then(node_name)
        .or_else(|| result_value(item.get("name")?))
        .unwrap_or_else(|| "Invitation".to_string())
}

/// Who sent an invitation, when the CLI tells.
pub fn invitation_sender(item: &Value) -> Option<String> {
    ["addedByEmail", "inviterEmail", "sharedBy"].iter().find_map(|key| result_value(item.get(key)?))
}

/// The path the CLI accepts for an album: its own `path`, else
/// `/albums/<name>`, else `/albums/<uid>`.
pub fn album_path(album: &Value) -> Option<String> {
    if let Some(path) = album.get("path").and_then(Value::as_str).filter(|p| p.starts_with("/albums/") && p.len() > 8) {
        return Some(path.to_string());
    }
    node_name(album)
        .or_else(|| album.get("uid").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
        .map(|name| join_path("/albums", &name))
}

/// The path of a photo: `/photos/<uid>` (photos have no unique names).
pub fn photo_path(node: &Value) -> Option<String> {
    ["uid", "nodeUid"]
        .iter()
        .find_map(|key| node.get(key)?.as_str().filter(|s| !s.is_empty()))
        .map(|uid| format!("/photos/{uid}"))
}

/// When a photo was taken (RFC 3339), from a timeline entry or a photo node.
pub fn capture_time(node: &Value) -> Option<&str> {
    node.get("captureTime")
        .or_else(|| node.get("photo")?.get("captureTime"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Escapes what the CLI treats specially in one path segment.
pub fn escape_segment(name: &str) -> String {
    name.replace('\\', "\\\\").replace('/', "\\/")
}

pub fn join_path(base: &str, name: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), escape_segment(name))
}

/// Splits a remote path at its last unescaped `/` into the parent path and
/// the (unescaped) name. `None` for `/` and for single-segment paths.
pub fn split_remote(path: &str) -> Option<(String, String)> {
    let path = path.trim_end_matches('/');
    let bytes = path.as_bytes();
    let mut last = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1, // skip the escaped character
            b'/' => last = Some(i),
            _ => {}
        }
        i += 1;
    }
    let cut = last.filter(|&at| at > 0)?;
    let mut name = String::new();
    let mut chars = path[cut + 1..].chars();
    while let Some(c) = chars.next() {
        name.push(if c == '\\' { chars.next().unwrap_or('\\') } else { c });
    }
    (!name.is_empty()).then(|| (path[..cut].to_string(), name))
}

/// Remote path of a local path relative to a synced folder.
pub fn remote_path(remote_root: &str, rel: &Path) -> String {
    rel.components().fold(remote_root.trim_end_matches('/').to_string(), |acc, part| {
        format!("{acc}/{}", escape_segment(&part.as_os_str().to_string_lossy()))
    })
}

/// Finds the official CLI: `$PROTON_DRIVE_CLI`, `$PROTON_DRIVE_BIN`, the
/// configured path, `$PATH`, then `~/.local/bin/proton-drive`.
pub fn find_binary(configured: &str) -> CliResult<PathBuf> {
    for name in ["PROTON_DRIVE_CLI", "PROTON_DRIVE_BIN"] {
        if let Some(path) = env::var_os(name).map(PathBuf::from).filter(|p| p.is_file()) {
            return Ok(path);
        }
    }
    let configured = configured.trim();
    if !configured.is_empty() {
        let path = paths::expand_tilde(configured);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Some(dirs) = env::var_os("PATH") {
        if let Some(path) = env::split_paths(&dirs).map(|d| d.join("proton-drive")).find(|p| p.is_file()) {
            return Ok(path);
        }
    }
    let local = paths::home().join(".local/bin/proton-drive");
    if local.is_file() {
        Ok(local)
    } else {
        Err(CliError::NotFound)
    }
}

/// Lets another thread stop a running transfer.
#[derive(Debug, Clone, Default)]
pub struct Cancel {
    inner: Arc<CancelInner>,
}

#[derive(Debug, Default)]
struct CancelInner {
    flag: AtomicBool,
    pid: AtomicI32,
}

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    /// Stops the running transfer (if any) and makes later ones fail at once.
    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::SeqCst);
        signal_group(self.inner.pid.load(Ordering::SeqCst), libc::SIGTERM);
    }
}

/// Signals the process group of a child started in its own session.
fn signal_group(pid: i32, signal: i32) {
    if pid > 0 {
        // SAFETY: plain system calls; a stale pid at worst yields ESRCH.
        unsafe {
            if libc::killpg(pid, signal) != 0 {
                libc::kill(pid, signal);
            }
        }
    }
}

/// What a transfer printed and how it ended.
#[derive(Debug, Clone, Default)]
pub struct TransferReport {
    pub exit_code: i32,
    /// Output lines that report a failure (at most 20 are kept).
    pub failures: Vec<String>,
    /// The items the summary lists as failed, each with the CLI's reason
    /// (`name: reason`; at most 20 are kept).
    pub details: Vec<String>,
    /// The last lines of output, for error messages.
    pub tail: Vec<String>,
}

impl TransferReport {
    pub fn ok(&self) -> bool {
        self.exit_code == 0 && self.failures.is_empty()
    }

    /// The error this report amounts to, if the transfer did not go well.
    pub fn error(&self) -> Option<CliError> {
        if self.ok() {
            return None;
        }
        let tail = self.tail.join("\n");
        if is_auth_failure(&tail) {
            return Some(CliError::NotLoggedIn);
        }
        let text = if !self.failures.is_empty() {
            self.failures.iter().chain(&self.details).cloned().collect::<Vec<_>>().join("\n")
        } else if !tail.is_empty() {
            tail
        } else {
            format!("proton-drive exited with status {}", self.exit_code)
        };
        Some(CliError::Failed(text))
    }
}

const TAIL_LINES: usize = 30;
const MAX_FAILURES: usize = 20;

/// Collects transfer output: splits it into lines at CR and LF, strips
/// terminal escapes, and sorts the lines into progress, failures and log.
struct LineSink<'a, 'b> {
    pending: Vec<u8>,
    report: TransferReport,
    log: Option<&'a mut dyn Write>,
    on_progress: &'b mut dyn FnMut(&TransferProgress),
    /// The lines that follow list the items that failed.
    in_failures: bool,
}

impl LineSink<'_, '_> {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\r' || byte == b'\n' {
                self.flush();
            } else {
                self.pending.push(byte);
            }
        }
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let raw = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        let cleaned = strip_ansi(&raw);
        let line = cleaned.trim_end();
        if line.trim().is_empty() {
            return;
        }
        let progress = parse_transfer_line(line);
        if let Some(progress) = &progress {
            (self.on_progress)(progress);
            if progress.percent.is_some_and(|p| p < 100.0) {
                return; // spinner updates would flood the log
            }
        }
        if let Some(log) = self.log.as_mut() {
            let _ = writeln!(log, "{line}");
        }
        if let Some(item) = line.trim_start().strip_prefix("- ") {
            if self.in_failures && self.report.details.len() < MAX_FAILURES {
                self.report.details.push(item.trim().to_string());
            }
        } else {
            self.in_failures = is_failure_line(line);
            if self.in_failures && self.report.failures.len() < MAX_FAILURES {
                self.report.failures.push(line.trim().to_string());
            }
        }
        if self.report.tail.len() == TAIL_LINES {
            self.report.tail.remove(0);
        }
        self.report.tail.push(line.trim().to_string());
    }
}

fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize { ws_row: 50, ws_col: 250, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty fills in the two descriptors, which we then own.
    let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just opened and are not owned elsewhere.
    let pair = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&pair.0, &pair.1] {
        // SAFETY: valid descriptor; only sets close-on-exec.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(pair)
}

/// Waits up to `timeout` for the descriptor to become readable.
fn readable(fd: &File, timeout: Duration) -> bool {
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    let rc = unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as i32) };
    rc > 0 && poll.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
}

#[derive(Debug, Clone)]
pub struct Cli {
    pub binary: PathBuf,
}

impl Cli {
    pub fn new(binary: PathBuf) -> Cli {
        Cli { binary }
    }

    /// Looks the CLI up (see [`find_binary`]).
    pub fn find(configured: &str) -> CliResult<Cli> {
        find_binary(configured).map(Cli::new)
    }

    fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args).stdin(Stdio::null());
        cmd
    }

    /// Runs a command and returns its standard output. The CLI keeps a local
    /// database that only one of its processes can write at a time; a command
    /// that ran into another one ("database is locked") is run again shortly.
    pub fn run_text<S: AsRef<OsStr>>(&self, args: &[S]) -> CliResult<String> {
        let mut attempt = 0;
        loop {
            match self.run_text_once(args) {
                Err(CliError::Failed(text)) if is_busy(&text) && attempt < BUSY_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(BUSY_WAIT * attempt);
                }
                other => return other,
            }
        }
    }

    fn run_text_once<S: AsRef<OsStr>>(&self, args: &[S]) -> CliResult<String> {
        let out = self.command(args).output().map_err(|e| CliError::Io(e.to_string()))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() {
            return Ok(stdout);
        }
        // Ended by a stop signal: syncing is being stopped (Pause, Quit, the
        // service stopped or the session ending), which may reach the CLI a
        // moment before this run sees its own signal. Not a failure of Drive.
        if out.status.signal().is_some_and(|sig| sig == libc::SIGTERM || sig == libc::SIGINT) {
            return Err(CliError::Cancelled);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let combined = [stdout, stderr].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
        if is_auth_failure(&combined) {
            Err(CliError::NotLoggedIn)
        } else if combined.is_empty() {
            Err(CliError::Failed(format!("proton-drive exited with {}", out.status)))
        } else {
            Err(CliError::Failed(strip_ansi(&combined)))
        }
    }

    /// Runs a command in JSON mode. `Null` when the CLI prints nothing.
    pub fn run_json<S: AsRef<OsStr>>(&self, args: &[S]) -> CliResult<Value> {
        let mut all: Vec<OsString> = args.iter().map(|a| a.as_ref().to_os_string()).collect();
        all.push("-j".into());
        let stdout = self.run_text(&all)?;
        if stdout.is_empty() || stdout == "undefined" || stdout == "null" {
            return Ok(Value::Null);
        }
        serde_json::from_str(&stdout).map_err(|_| CliError::BadOutput(crate::util::truncate(&stdout, 400)))
    }

    pub fn list(&self, path: &str) -> CliResult<Vec<Value>> {
        match self.run_json(&["filesystem", "list", path])? {
            Value::Null => Ok(Vec::new()),
            Value::Array(items) => Ok(items),
            other => Err(CliError::BadOutput(crate::util::truncate(&other.to_string(), 200))),
        }
    }

    pub fn info(&self, path: &str) -> CliResult<Value> {
        match self.run_json(&["filesystem", "info", path])? {
            value @ Value::Object(_) => Ok(value),
            other => Err(CliError::BadOutput(crate::util::truncate(&other.to_string(), 200))),
        }
    }

    pub fn mkdir(&self, parent: &str, name: &str) -> CliResult<()> {
        self.run_text(&["filesystem", "create-folder", parent, name]).map(drop)
    }

    /// Creates a folder and returns its node, which tells its id.
    pub fn make_folder(&self, parent: &str, name: &str) -> CliResult<Value> {
        match self.run_json(&["filesystem", "create-folder", parent, name])? {
            value @ Value::Object(_) => Ok(value),
            other => Err(CliError::BadOutput(crate::util::truncate(&other.to_string(), 200))),
        }
    }

    pub fn rename(&self, path: &str, new_name: &str) -> CliResult<()> {
        self.run_text(&["filesystem", "rename", path, new_name]).map(drop)
    }

    /// Moves one item into the folder `parent`; it keeps its name. Fails
    /// when Drive refuses, as when an item of that name is there already
    /// (see [`is_name_taken`]).
    pub fn move_to(&self, path: &str, parent: &str) -> CliResult<()> {
        item_result(self.run_json(&["filesystem", "move", path, parent])?)
    }

    /// Moves an item to Drive's trash (never deletes it for good).
    pub fn trash(&self, path: &str) -> CliResult<()> {
        item_result(self.run_json(&["filesystem", "trash", path])?)
    }

    pub fn restore(&self, path: &str) -> CliResult<()> {
        self.run_text(&["filesystem", "restore", path]).map(drop)
    }

    pub fn delete(&self, path: &str) -> CliResult<()> {
        self.run_text(&["filesystem", "delete", path]).map(drop)
    }

    pub fn empty_trash(&self) -> CliResult<()> {
        self.run_text(&["filesystem", "empty-trash"]).map(drop)
    }

    /// Runs a JSON command that answers with an array (nothing = empty).
    fn json_list<S: AsRef<OsStr>>(&self, args: &[S]) -> CliResult<Vec<Value>> {
        match self.run_json(args)? {
            Value::Null => Ok(Vec::new()),
            Value::Array(items) => Ok(items),
            other => Err(CliError::BadOutput(crate::util::truncate(&other.to_string(), 200))),
        }
    }

    /// Every photo of the account, newest first: `nodeUid` and `captureTime`
    /// (`photo timeline`). Without `-d`, which reads every photo's details and
    /// takes minutes on a large library.
    pub fn photo_timeline(&self) -> CliResult<Vec<Value>> {
        self.json_list(&["photo", "timeline"])
    }

    /// Bytes a Drive folder takes, its trashed items included (`filesystem size`).
    pub fn size(&self, path: &str) -> CliResult<u64> {
        let value = self.run_json(&["filesystem", "size", path])?;
        value.get("size").and_then(Value::as_u64).ok_or_else(|| CliError::BadOutput(crate::util::truncate(&value.to_string(), 200)))
    }

    /// Drive's running totals for a folder (see [`Totals`]): one request,
    /// whatever the folder holds.
    pub fn totals(&self, path: &str) -> CliResult<Totals> {
        let value = self.run_json(&["filesystem", "size", path])?;
        match (value.get("size").and_then(Value::as_u64), value.get("numberOfDescendants").and_then(Value::as_u64)) {
            (Some(size), Some(items)) => Ok(Totals { size, items }),
            _ => Err(CliError::BadOutput(crate::util::truncate(&value.to_string(), 200))),
        }
    }

    pub fn album_list(&self) -> CliResult<Vec<Value>> {
        self.json_list(&["album", "list"])
    }

    /// The photos of an album, with their details (`album photos -d`).
    pub fn album_photos(&self, album_path: &str) -> CliResult<Vec<Value>> {
        self.json_list(&["album", "photos", "-d", album_path])
    }

    /// Pending invitations to Drive and Photos shares.
    pub fn invitation_list(&self) -> CliResult<Vec<Value>> {
        self.json_list(&["invitation", "list"])
    }

    pub fn invitation_accept(&self, uid: &str) -> CliResult<()> {
        self.run_text(&["invitation", "accept", uid]).map(drop)
    }

    pub fn invitation_reject(&self, uid: &str) -> CliResult<()> {
        self.run_text(&["invitation", "reject", uid]).map(drop)
    }

    /// Leaves a share someone else owns.
    pub fn sharing_leave(&self, path: &str) -> CliResult<()> {
        self.run_text(&["sharing", "leave", path]).map(drop)
    }

    /// Who has access to an item of My files, and its public link.
    pub fn sharing_status(&self, path: &str) -> CliResult<ShareInfo> {
        Ok(ShareInfo::from_value(&self.run_json(&["sharing", "status", path])?))
    }

    /// Invites people by email with `role` (viewer or editor); Drive sends
    /// them an email. Changes the role of those it is shared with already.
    pub fn sharing_invite(&self, path: &str, emails: &[String], role: ShareRole) -> CliResult<()> {
        let mut args: Vec<&str> = vec!["sharing", "invite", "-r", role.as_str()];
        for email in emails {
            if !is_email(email) {
                return Err(CliError::Failed(format!("Not an email address: {email}")));
            }
            args.extend(["-u", email]);
        }
        args.push(path);
        self.run_text(&args).map(drop)
    }

    /// Takes away one person's access, or their pending invitation.
    pub fn sharing_remove(&self, path: &str, email: &str) -> CliResult<()> {
        if !is_email(email) {
            return Err(CliError::Failed(format!("Not an email address: {email}")));
        }
        self.run_text(&["sharing", "remove", "-e", email, path]).map(drop)
    }

    /// Stops sharing the item with everyone, the public link included.
    pub fn sharing_stop(&self, path: &str) -> CliResult<()> {
        self.run_text(&["sharing", "remove", "-a", path]).map(drop)
    }

    /// Makes (or changes) the item's public link: anyone with it can see the
    /// item (or, as editor, change it).
    pub fn sharing_set_url(&self, path: &str, role: ShareRole) -> CliResult<()> {
        self.run_text(&["sharing", "set-url", "--role", role.as_str(), path]).map(drop)
    }

    pub fn sharing_remove_url(&self, path: &str) -> CliResult<()> {
        self.run_text(&["sharing", "remove-url", path]).map(drop)
    }

    pub fn logout(&self) -> CliResult<()> {
        self.run_text(&["auth", "logout"]).map(drop)
    }

    pub fn version_info(&self) -> CliResult<VersionInfo> {
        let out = self.command(&["version"]).output().map_err(|e| CliError::Io(e.to_string()))?;
        let text = if out.stdout.is_empty() { out.stderr } else { out.stdout };
        Ok(parse_version_output(&String::from_utf8_lossy(&text)))
    }

    /// Runs `auth login` and waits until the sign-in is finished or cancelled.
    /// The CLI prints the address of Proton's sign-in page (and opens it in
    /// the browser itself); `on_url` gets that address as soon as it appears.
    /// `Ok(true)` when the CLI reports success.
    pub fn login(&self, cancel: &Cancel, on_url: &mut dyn FnMut(&str)) -> CliResult<bool> {
        use std::io::BufRead;
        let io_err = |e: io::Error| CliError::Io(e.to_string());
        let mut child = Command::new(&self.binary)
            .args(["auth", "login"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(io_err)?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let mut readers = Vec::new();
        let stdout = child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>);
        let stderr = child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>);
        for stream in [stdout, stderr].into_iter().flatten() {
            let tx = tx.clone();
            readers.push(std::thread::spawn(move || {
                for line in io::BufReader::new(stream).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }));
        }
        drop(tx);
        let mut url_sent = false;
        let status = loop {
            while let Ok(line) = rx.try_recv() {
                if !url_sent {
                    if let Some(url) = login_url(&line) {
                        on_url(url);
                        url_sent = true;
                    }
                }
            }
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::Cancelled);
            }
            match child.try_wait().map_err(io_err)? {
                Some(status) => break status,
                None => std::thread::sleep(std::time::Duration::from_millis(150)),
            }
        };
        for reader in readers {
            let _ = reader.join();
        }
        Ok(status.success())
    }

    /// Runs an upload or download on a pseudo-terminal, so the CLI prints
    /// progress. Every output line that is not a spinner update goes to `log`.
    /// Fails only if the CLI could not be run or was cancelled; whether the
    /// transfer went well is in the report.
    pub fn transfer<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        cancel: &Cancel,
        log: Option<&mut dyn Write>,
        on_progress: &mut dyn FnMut(&TransferProgress),
    ) -> CliResult<TransferReport> {
        if cancel.is_cancelled() {
            return Err(CliError::Cancelled);
        }
        let io_err = |e: io::Error| CliError::Io(e.to_string());
        let (master, slave) = open_pty().map_err(io_err)?;
        let mut child = {
            let mut cmd = Command::new(&self.binary);
            cmd.args(args)
                .stdin(Stdio::from(slave.try_clone().map_err(io_err)?))
                .stdout(Stdio::from(slave.try_clone().map_err(io_err)?))
                .stderr(Stdio::from(slave));
            // SAFETY: setsid is async-signal-safe. A session of its own gives
            // the CLI a process group that can be signalled as a whole.
            unsafe {
                cmd.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
            }
            cmd.spawn().map_err(io_err)?
            // `cmd` is dropped here, closing our copies of the slave side
        };
        let pid = child.id() as i32;
        cancel.inner.pid.store(pid, Ordering::SeqCst);
        if cancel.is_cancelled() {
            signal_group(pid, libc::SIGTERM);
        }

        let mut master = File::from(master);
        let mut sink = LineSink { pending: Vec::new(), report: TransferReport::default(), log, on_progress, in_failures: false };
        let mut buf = [0u8; 8192];
        let mut exited_at: Option<Instant> = None;
        let mut cancelled_at: Option<Instant> = None;
        loop {
            if readable(&master, Duration::from_millis(250)) {
                match master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        sink.feed(&buf[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break, // EIO: every copy of the slave side is closed
                }
            }
            if cancel.is_cancelled() {
                match cancelled_at {
                    None => cancelled_at = Some(Instant::now()),
                    Some(at) if at.elapsed() > Duration::from_secs(3) => signal_group(pid, libc::SIGKILL),
                    Some(_) => {}
                }
            }
            match exited_at {
                // nothing more to read shortly after the exit: done
                Some(at) if at.elapsed() > Duration::from_millis(300) => break,
                Some(_) => {}
                None => {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        exited_at = Some(Instant::now());
                    }
                }
            }
        }
        sink.flush();
        let status = child.wait().map_err(io_err)?;
        cancel.inner.pid.store(0, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return Err(CliError::Cancelled);
        }
        let mut report = sink.report;
        report.exit_code = status.code().unwrap_or(-1);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sharing_status_is_read() {
        use serde_json::json;
        assert_eq!(ShareInfo::from_value(&Value::Null), ShareInfo::default());
        assert!(!ShareInfo::from_value(&json!({"members": [], "protonInvitations": [], "nonProtonInvitations": []})).is_shared());
        let info = ShareInfo::from_value(&json!({
            "members": [{"uid": "m1", "inviteeEmail": "ann@proton.me", "role": "editor", "addedByEmail": "me@pm.me"}],
            "protonInvitations": [{"uid": "i1", "inviteeEmail": "bo@proton.me", "role": "viewer"}],
            "nonProtonInvitations": [{"uid": "x1", "inviteeEmail": "cy@example.com", "role": "Viewer"}],
            "urlAccess": {"uid": "u1", "url": "https://drive.proton.me/urls/ABC#def", "role": "viewer", "expirationTime": "2027-01-01T00:00:00.000Z", "customPassword": "secret"}
        }));
        assert_eq!(info.people.len(), 3);
        assert_eq!(info.people[0], SharePerson { email: "ann@proton.me".into(), role: "editor".into(), pending: false });
        assert!(info.people[1].pending && info.people[2].pending);
        assert_eq!(info.people[2].role, "viewer");
        let link = info.link.unwrap();
        assert_eq!(link.url, "https://drive.proton.me/urls/ABC#def");
        assert!(link.has_password);
        assert_eq!(link.expires, "2027-01-01T00:00:00.000Z");
        let none = ShareInfo::from_value(&json!({"members": [], "urlAccess": null}));
        assert!(none.link.is_none());
    }

    #[test]
    fn only_real_email_addresses_are_given_to_the_cli() {
        for good in ["a@b.c", "first.last+tag@proton.me"] {
            assert!(is_email(good), "{good}");
        }
        for bad in ["", "-u@x.y", "a b@c.d", "a@b", "@b.c", "a@.b", "a@b.", "a@b@c.d", "plain", "a@b.c\n"] {
            assert!(!is_email(bad), "{bad}");
        }
    }

    use super::*;

    #[test]
    fn finds_the_sign_in_address() {
        let line = "Open following URL manually (can be on another device) if browser did not open automatically: https://account.proton.me/desktop/login?x=1#sel=ab\u{1b}[0m";
        assert_eq!(login_url(line), Some("https://account.proton.me/desktop/login?x=1#sel=ab"));
        assert_eq!(login_url("Sign in in your browser. Keep the terminal open."), None);
    }
    use serde_json::json;

    #[test]
    fn transfer_lines() {
        let p = parse_transfer_line("⠋ 36.07% pdl-progress-pipe.bin (6.00 MiB)").unwrap();
        assert_eq!(p.percent, Some(36.07));
        assert_eq!(p.name, "pdl-progress-pipe.bin");
        assert_eq!(p.size_label, "6.00 MiB");
        assert_eq!(p.status_text(), "pdl-progress-pipe.bin — 36.1% (6.00 MiB)");

        let p = parse_transfer_line("ℹ Uploaded 0 | Queued 1").unwrap();
        assert_eq!((p.completed, p.queued), (Some(0), Some(1)));
        let p = parse_transfer_line("ℹ Downloaded 1 | Queued 2").unwrap();
        assert_eq!((p.completed, p.queued), (Some(1), Some(2)));

        let p = parse_transfer_line("  Uploaded: 1 items (4.00 MiB)").unwrap();
        assert_eq!(p.summary, "Uploaded: 1 items (4.00 MiB)");

        let p = parse_transfer_line("✅ pdl-progress-nov.bin").unwrap();
        assert_eq!(p.percent, Some(100.0));
        assert_eq!(p.name, "pdl-progress-nov.bin");

        assert_eq!(parse_transfer_line("Transfer summary:"), None);
        assert_eq!(parse_transfer_line("2026-09-29T22:40:42.843Z INFO [cli] Version"), None);
        assert_eq!(parse_transfer_line("\x1b[2K\x1b[1G⠙ 20.50% sample.bin (1.00 MiB)").unwrap().percent, Some(20.5));
    }

    #[test]
    fn the_failed_items_and_their_reasons_are_kept() {
        let mut on_progress = |_: &TransferProgress| {};
        let mut sink = LineSink {
            pending: Vec::new(),
            report: TransferReport::default(),
            log: None,
            on_progress: &mut on_progress,
            in_failures: false,
        };
        sink.feed(
            concat!(
                "Transfer summary:\n  Uploaded: 3 items (2.00 MiB)\n  Skipped: 1 items\n  - same.txt\n",
                "  Failed: 1 items\n  - scan.tiff: ValidationError: Failed to generate thumbnails (use --skip-thumbnails to upload without thumbnails)\n",
                "1 item(s) failed to upload\n"
            )
            .as_bytes(),
        );
        sink.flush();
        let report = sink.report;
        assert_eq!(report.failures, vec!["Failed: 1 items"]);
        assert_eq!(report.details.len(), 1, "{:?}", report.details);
        let Some(CliError::Failed(text)) = TransferReport { exit_code: 1, ..report }.error() else { panic!("an error is expected") };
        assert!(text.contains("scan.tiff") && is_thumbnail_failure(&text), "{text}");
        assert!(!is_thumbnail_failure("Failed to upload b.bin: quota exceeded"));
    }

    #[test]
    fn totals_and_ids() {
        assert_eq!(uid_path("abc~def=="), "/my-files/abc~def==");
        assert_eq!(node_uid(&json!({"uid": "u1"})), Some("u1"));
        assert_eq!(node_uid(&json!({"uid": ""})), None);
    }

    #[test]
    fn the_time_of_a_files_current_version() {
        let file = json!({"type": "file", "activeRevision": {"claimedSize": 3, "creationTime": "2026-01-02T03:04:05.000Z"}});
        assert_eq!(revision_time(&file), Some(1_767_323_045));
        assert_eq!(revision_time(&json!({"type": "file", "activeRevision": {"creationTime": "soon"}})), None);
        assert_eq!(revision_time(&json!({"type": "folder", "creationTime": "2026-01-02T03:04:05.000Z"})), None);
    }

    #[test]
    fn line_sink_splits_on_cr_and_lf() {
        let mut events = Vec::new();
        let mut log = Vec::new();
        let mut on_progress = |p: &TransferProgress| events.push(p.clone());
        let mut sink = LineSink {
            pending: Vec::new(),
            report: TransferReport::default(),
            log: Some(&mut log),
            on_progress: &mut on_progress,
            in_failures: false,
        };
        sink.feed("\rℹ Uploaded 0 | Queued 1\r⠋ 10.00% sam".as_bytes());
        sink.feed("ple.bin (1.00 MiB)\r⠙ 20.50% sample.bin (1.00 MiB)\n".as_bytes());
        sink.feed(b"Failed to upload b.bin: boom\n\x1b[31mError: 1 item failed\x1b[0m\nFailed: 0\n  - a.bin\npartial");
        sink.flush();
        let report = sink.report;
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].percent, Some(10.0));
        assert_eq!(report.failures, vec!["Failed to upload b.bin: boom", "Error: 1 item failed"]);
        assert!(report.details.is_empty(), "the list after `Failed: 0` names no failures: {:?}", report.details);
        assert_eq!(report.tail.last().unwrap(), "partial");
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("Uploaded 0 | Queued 1") && log.contains("  - a.bin"), "{log}");
        assert!(!log.contains("10.00%"), "spinner updates are not logged: {log}");
    }

    #[test]
    fn failure_lines() {
        assert!(is_failure_line("Failed to download x"));
        assert!(is_failure_line("✖ Error: network"));
        assert!(is_failure_line("  failed: 2 items"));
        assert!(!is_failure_line("Failed: 0 items"));
        assert!(!is_failure_line("Errors: 0"));
        assert!(!is_failure_line("  - Failed attempt.txt"));
        assert!(!is_failure_line("Downloaded: 3 items"));
    }

    #[test]
    fn error_classes() {
        assert!(is_auth_failure("Error: You need to login first"));
        assert!(is_not_found("Node not found"));
        assert!(is_transient("Operation failed: please retry"));
        assert!(is_transient("HTTP 503"));
        assert!(!is_transient("You need to login first, timeout"));
        assert!(!is_transient("Invalid name"));
        let busy = "Error: SQLiteError: database is locked (code SQLITE_BUSY)";
        assert!(is_transient(busy) && is_busy(busy));
        assert!(!is_busy("Invalid name"));
        // only the CLI's own words for "this item does not exist" say that an item is gone
        for gone in ["Item not found", "Node not found: b.txt", "File or folder not found", "Error:\n  Item not found"] {
            assert!(is_missing_node(gone), "{gone}");
        }
        for other in [
            "Trashed node not found",
            "Error: You need to login first",
            "getaddrinfo ENOTFOUND drive-api.proton.me",
            "Host not found, please retry",
            "Item not found (HTTP 503)",
            "Command not found: filesystem info",
            "",
        ] {
            assert!(!is_missing_node(other), "{other}");
        }
        assert!(is_name_taken("A file or folder with that name already exists") && !is_name_taken("Invalid name"));
    }

    #[test]
    fn what_a_node_tells() {
        let file = serde_json::json!({
            "uid": "vol~a", "parentUid": "vol~p", "totalStorageSize": 90, "type": "file",
            "activeRevision": {"uid": "vol~a~rev1", "claimedSize": 6}
        });
        assert_eq!((node_parent(&file), node_trashed(&file), node_storage(&file)), (Some("vol~p"), false, 90));
        let mut newer = file.clone();
        newer["activeRevision"]["uid"] = "vol~a~rev2".into();
        let mut renamed = file.clone();
        renamed["name"] = "other".into();
        assert!(node_version(&file) != 0 && node_version(&file) == node_version(&renamed));
        assert_ne!(node_version(&file), node_version(&newer));
        // without a version id: what is claimed about the version
        let old = serde_json::json!({"type": "file", "activeRevision": {"claimedSize": 6, "creationTime": "2026-01-01T00:00:00.000Z"}});
        let mut other = old.clone();
        other["activeRevision"]["claimedSize"] = 7.into();
        assert!(node_version(&old) != 0 && node_version(&old) != node_version(&other));
        assert_eq!(node_version(&serde_json::json!({"type": "folder"})), 0);
        assert_eq!(node_version(&serde_json::json!({"type": "file", "activeRevision": {}})), 0);
        let trashed = serde_json::json!({"uid": "vol~a", "trashTime": "2026-12-06T01:16:55.000Z"});
        assert!(node_trashed(&trashed) && node_parent(&trashed).is_none());
        assert!(!node_trashed(&serde_json::json!({"trashTime": null})));
        // what a move or a trash answers
        assert_eq!(item_result(serde_json::json!([{"uid": "a", "ok": true}])), Ok(()));
        let taken = item_result(serde_json::json!([{"uid": "a", "ok": false, "error": {"code": 2500, "existingNodeUid": "b"}}]));
        assert!(matches!(&taken, Err(CliError::Failed(text)) if is_name_taken(text)), "{taken:?}");
        let refused = item_result(serde_json::json!([{"uid": "a", "ok": false, "error": {"message": "no permission"}}]));
        assert!(matches!(&refused, Err(CliError::Failed(text)) if text.contains("no permission") && !is_name_taken(text)), "{refused:?}");
        assert!(matches!(item_result(serde_json::json!([])), Err(CliError::BadOutput(_))));
        assert!(matches!(item_result(Value::Null), Err(CliError::BadOutput(_))));
    }

    #[test]
    fn report_errors() {
        let mut r = TransferReport::default();
        assert!(r.ok() && r.error().is_none());
        r.exit_code = 1;
        r.tail = vec!["You need to login first".into()];
        assert_eq!(r.error(), Some(CliError::NotLoggedIn));
        r.tail = vec!["something broke".into()];
        assert_eq!(r.error(), Some(CliError::Failed("something broke".into())));
        r.exit_code = 0;
        r.failures = vec!["Failed x".into()];
        assert_eq!(r.error(), Some(CliError::Failed("Failed x".into())));
    }

    #[test]
    fn versions() {
        let v = parse_version_output(
            "Proton Drive CLI cli-drive@0.9.0+75612299\nProton Drive SDK js@0.22.2+75612299\nYou are running the latest version.",
        );
        assert_eq!(v.cli_version, "0.9.0");
        assert!(v.latest && !v.update_available());
        assert_eq!(v.summary(), "CLI 0.9.0 — latest");
        let v = parse_version_output(
            "Proton Drive CLI cli-drive@0.7.0+06e8c605\nProton Drive SDK js@0.20.0+06e8c605\nA newer version is available: 0.8.0 (you have 0.7.0).\nDownload at https://proton.me/download/drive/cli/index.html",
        );
        assert_eq!((v.cli_version.as_str(), v.newest_version.as_str()), ("0.7.0", "0.8.0"));
        assert!(v.update_available());
        assert_eq!(v.summary(), "CLI 0.7.0 — 0.8.0 available");
        assert_eq!(parse_version_output("garbage").summary(), "garbage");
    }

    #[test]
    fn nodes() {
        let node = json!({
            "name": {"ok": true, "value": "a.vcf"}, "type": "file", "totalStorageSize": 46869,
            "ownedBy": {"email": "me@example.org"},
            "activeRevision": {"storageSize": 46869, "claimedSize": 46809,
                               "claimedDigests": {"sha1": "ABCDEF", "sha1Verified": false}}
        });
        assert_eq!(node_name(&node).as_deref(), Some("a.vcf"));
        assert_eq!(node_size(&node), Some(46809));
        assert_eq!(node_claimed(&node), (Some(46809), Some("abcdef".to_string())));
        assert_eq!(account_email(&[node]).as_deref(), Some("me@example.org"));
        let folder = json!({"name": "Docs", "type": "folder", "keyAuthor": {"ok": true, "value": "k@example.org"}});
        assert_eq!(node_name(&folder).as_deref(), Some("Docs"));
        assert_eq!(node_size(&folder), None);
        assert_eq!(account_email(&[folder]).as_deref(), Some("k@example.org"));
        let broken = json!({"name": {"ok": false, "error": "decrypt"}, "type": "file"});
        assert_eq!(node_name(&broken), None);
    }

    #[test]
    fn remote_paths() {
        assert_eq!(join_path("/my-files/", "a/b"), "/my-files/a\\/b");
        assert_eq!(escape_segment("a\\b"), "a\\\\b");
        assert_eq!(remote_path("/my-files", Path::new("Work/a b/c.txt")), "/my-files/Work/a b/c.txt");
        assert_eq!(remote_path("/my-files/X/", Path::new("")), "/my-files/X");
        assert_eq!(split_remote("/my-files/Work/Sub"), Some(("/my-files/Work".into(), "Sub".into())));
        assert_eq!(split_remote("/my-files/a\\/b/"), Some(("/my-files".into(), "a/b".into())));
        assert_eq!(split_remote("/my-files/x\\\\y"), Some(("/my-files".into(), "x\\y".into())));
        assert_eq!(split_remote("/my-files"), None);
        assert_eq!(split_remote("/"), None);
    }

    /// A stand-in CLI: a shell script, so the PTY plumbing is tested for real.
    fn fake_cli(dir: &Path, body: &str) -> Cli {
        let path = dir.join("proton-drive");
        crate::util::write_executable(&path, &format!("#!/bin/sh\n{body}\n")).unwrap();
        Cli::new(path)
    }

    #[test]
    fn a_command_ended_by_a_stop_signal_is_cancelled() {
        let dir = crate::util::test_dir("cli-stopped");
        for signal in ["TERM", "INT"] {
            let cli = fake_cli(&dir, &format!("kill -{signal} $$; sleep 5"));
            assert_eq!(cli.run_text(&["filesystem", "list"]), Err(CliError::Cancelled), "SIG{signal}");
        }
        // any other death is still a failure, with what it said
        let cli = fake_cli(&dir, "kill -KILL $$");
        assert!(matches!(cli.run_text(&["filesystem", "list"]), Err(CliError::Failed(text)) if text.contains("signal: 9")));
        let cli = fake_cli(&dir, "echo 'server said no'; exit 2");
        assert_eq!(cli.run_text(&["x"]), Err(CliError::Failed("server said no".into())));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transfer_runs_on_a_terminal_and_reports() {
        let dir = crate::util::test_dir("cli-transfer");
        let cli = fake_cli(
            &dir,
            r#"test -t 1 || { echo "Error: not a terminal"; exit 3; }
printf '\r⠋ 50.00%% big.bin (2.00 MiB)\r✅ big.bin\n'
echo "Transfer summary:"
echo "  Downloaded: 1 items (2.00 MiB)"
exit 0"#,
        );
        let mut events = Vec::new();
        let mut log = Vec::new();
        let report = cli
            .transfer(&["filesystem", "download"], &Cancel::new(), Some(&mut log), &mut |p| events.push(p.clone()))
            .unwrap();
        assert!(report.ok(), "{report:?}");
        assert_eq!(events.len(), 3);
        assert_eq!(events[2].summary, "Downloaded: 1 items (2.00 MiB)");
        assert!(String::from_utf8(log).unwrap().contains("Transfer summary:"));

        let cli = fake_cli(&dir, "echo 'Failed to download a.txt: nope'; exit 0");
        let report = cli.transfer(&["x"], &Cancel::new(), None, &mut |_| {}).unwrap();
        assert!(!report.ok());
        assert_eq!(report.error(), Some(CliError::Failed("Failed to download a.txt: nope".into())));

        let cli = fake_cli(&dir, "echo 'You need to login first'; exit 1");
        let report = cli.transfer(&["x"], &Cancel::new(), None, &mut |_| {}).unwrap();
        assert_eq!(report.error(), Some(CliError::NotLoggedIn));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transfer_can_be_cancelled() {
        let dir = crate::util::test_dir("cli-cancel");
        let cli = fake_cli(&dir, "echo started; sleep 30");
        let cancel = Cancel::new();
        let stopper = cancel.clone();
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            stopper.cancel();
        });
        let result = cli.transfer(&["x"], &cancel, None, &mut |_| {});
        thread.join().unwrap();
        assert_eq!(result.unwrap_err(), CliError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(cli.transfer(&["x"], &cancel, None, &mut |_| {}).unwrap_err(), CliError::Cancelled);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_and_text_commands() {
        let dir = crate::util::test_dir("cli-json");
        let cli = fake_cli(
            &dir,
            r#"case "$*" in
  "filesystem list /my-files -j") echo '[{"name":"a","type":"folder"}]' ;;
  "filesystem list /empty -j") echo undefined ;;
  "filesystem list /bad -j") echo 'not json' ;;
  "filesystem info /gone -j") echo "Node not found" >&2; exit 1 ;;
  "filesystem trash /x -j") echo '[{"uid":"u","ok":true}]' ;;
  "filesystem trash /kept -j") echo '[{"uid":"u","ok":false,"error":{"message":"not allowed"}}]' ;;
  "filesystem move /x /full -j") echo '[{"uid":"u","ok":false,"error":{"code":2500,"existingNodeUid":"v"}}]' ;;
  "filesystem move /x /dir -j") echo '[{"uid":"u","ok":true}]' ;;
  "filesystem create-folder /dir new -j") echo '{"uid":"n","type":"folder"}' ;;
  *) echo "You need to login first" >&2; exit 1 ;;
esac"#,
        );
        assert_eq!(cli.move_to("/x", "/dir"), Ok(()));
        assert!(matches!(cli.move_to("/x", "/full"), Err(CliError::Failed(text)) if is_name_taken(&text)));
        assert_eq!(cli.move_to("/y", "/dir"), Err(CliError::NotLoggedIn));
        assert_eq!(cli.make_folder("/dir", "new").ok().as_ref().and_then(node_uid), Some("n"));
        assert_eq!(cli.list("/my-files").unwrap().len(), 1);
        assert!(cli.list("/empty").unwrap().is_empty());
        assert!(matches!(cli.list("/bad"), Err(CliError::BadOutput(_))));
        assert_eq!(cli.info("/gone"), Err(CliError::Failed("Node not found".into())));
        assert_eq!(cli.trash("/x"), Ok(()));
        // (Proton's program ends well even when Drive refused the item)
        assert_eq!(cli.trash("/kept"), Err(CliError::Failed("Drive refused it: not allowed".into())));
        assert_eq!(cli.restore("/x"), Err(CliError::NotLoggedIn));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn photo_and_sharing_commands() {
        let dir = crate::util::test_dir("cli-photos");
        let cli = fake_cli(
            &dir,
            r#"case "$*" in
  "photo timeline -j") echo '[{"nodeUid":"u1","captureTime":"2026-12-04T22:03:03.000Z","tags":[4]}]' ;;
  "album list -j") echo '[]' ;;
  "album photos -d /albums/Trip -j") echo '[{"uid":"p1","type":"photo"}]' ;;
  "invitation list -j") echo undefined ;;
  "invitation accept i1"|"invitation reject i2"|"sharing leave /shared-with-me/n1") exit 0 ;;
  *) echo "You need to login first" >&2; exit 1 ;;
esac"#,
        );
        let timeline = cli.photo_timeline().unwrap();
        assert_eq!(capture_time(&timeline[0]), Some("2026-12-04T22:03:03.000Z"));
        assert_eq!(photo_path(&timeline[0]).as_deref(), Some("/photos/u1"));
        assert!(cli.album_list().unwrap().is_empty());
        assert_eq!(cli.album_photos("/albums/Trip").unwrap().len(), 1);
        assert!(cli.invitation_list().unwrap().is_empty());
        assert_eq!(cli.invitation_accept("i1"), Ok(()));
        assert_eq!(cli.invitation_reject("i2"), Ok(()));
        assert_eq!(cli.sharing_leave("/shared-with-me/n1"), Ok(()));
        assert_eq!(cli.sharing_leave("/shared-with-me/other"), Err(CliError::NotLoggedIn));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn photo_and_invitation_fields() {
        let album = serde_json::json!({"name": {"ok": true, "value": "Trip/2026"}, "uid": "a1"});
        assert_eq!(album_path(&album).as_deref(), Some("/albums/Trip\\/2026"));
        assert_eq!(album_path(&serde_json::json!({"uid": "a1"})).as_deref(), Some("/albums/a1"));
        assert_eq!(album_path(&serde_json::json!({"path": "/albums/X"})).as_deref(), Some("/albums/X"));
        let photo = serde_json::json!({"uid": "p1", "photo": {"captureTime": "2026-01-02T03:04:05.000Z"}});
        assert_eq!(capture_time(&photo), Some("2026-01-02T03:04:05.000Z"));
        assert_eq!(photo_path(&photo).as_deref(), Some("/photos/p1"));
        let invite = serde_json::json!({"invitationUid": "i1", "node": {"name": {"ok": true, "value": "Plans"}}, "addedByEmail": "a@b"});
        assert_eq!(invitation_uid(&invite).as_deref(), Some("i1"));
        assert_eq!(invitation_name(&invite), "Plans");
        assert_eq!(invitation_sender(&invite).as_deref(), Some("a@b"));
        assert_eq!(invitation_name(&serde_json::json!({})), "Invitation");
    }
}
