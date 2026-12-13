//! Settings (`config.json`): the synced folder pairs and a few options.
//!
//! The pair model (several local folder ↔ Drive folder pairs, a direction and
//! exclude patterns per pair, pause) follows VoxHash's proton-drive-desktop.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::util;

pub const REMOTE_ROOT: &str = "/my-files";
pub const INTERVAL_MINUTES_DEFAULT: u32 = 60;
pub const INTERVAL_MINUTES_MIN: u32 = 5;
pub const INTERVAL_MINUTES_MAX: u32 = 24 * 60;
/// How many Drive folders are looked at at the same time.
pub const PARALLEL_CHECKS_DEFAULT: u32 = 8;
pub const PARALLEL_CHECKS_MAX: u32 = 32;
/// The most files one sync moves to the trash without asking first.
pub const REMOVAL_LIMIT_DEFAULT: u32 = 100;
/// The largest value the settings take for it (0 means: always ask first).
pub const REMOVAL_LIMIT_MAX: u32 = 100_000;

/// Who draws the window's title bar: the row with the app's name and the
/// buttons to close and minimize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TitleBar {
    /// The desktop's on KDE Plasma, the window's own elsewhere.
    #[default]
    Auto,
    /// The desktop's: its buttons, where it has them, with the app's icon
    /// and name, as other windows on KDE Plasma.
    System,
    /// The window's own, as GNOME apps have it.
    BuiltIn,
}

impl TitleBar {
    /// Whether the desktop draws the title bar. `desktop`: what
    /// `XDG_CURRENT_DESKTOP` says (names separated by colons).
    pub fn by_system(self, desktop: &str) -> bool {
        match self {
            TitleBar::Auto => desktop.split(':').any(|name| name.eq_ignore_ascii_case("KDE")),
            TitleBar::System => true,
            TitleBar::BuiltIn => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    /// Download what is missing locally, then upload local changes.
    #[default]
    Both,
    UploadOnly,
    DownloadOnly,
}

impl Direction {
    pub fn downloads(self) -> bool {
        self != Direction::UploadOnly
    }

    pub fn uploads(self) -> bool {
        self != Direction::DownloadOnly
    }
}

/// One local folder kept in sync with one folder on Drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pair {
    pub id: String,
    pub enabled: bool,
    /// Local folder; may start with `~/`.
    pub local: String,
    /// Drive folder: `/my-files` or a folder below it.
    pub remote: String,
    pub direction: Direction,
    /// Glob patterns for names that are not synced, e.g. `node_modules`, `*.iso`.
    pub exclude: Vec<String>,
}

impl Default for Pair {
    fn default() -> Pair {
        Pair {
            id: String::new(),
            enabled: true,
            local: String::new(),
            remote: REMOTE_ROOT.to_string(),
            direction: Direction::Both,
            exclude: Vec::new(),
        }
    }
}

impl Pair {
    pub fn local_path(&self) -> PathBuf {
        paths::expand_tilde(&self.local)
    }

    pub fn state_dir(&self) -> PathBuf {
        paths::pair_state_dir(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Path of the official `proton-drive` program; empty = look it up.
    pub cli_path: String,
    /// Minutes between automatic runs (systemd timer).
    pub interval_minutes: u32,
    /// Automatic runs are skipped while paused.
    pub paused: bool,
    /// Desktop notification when a run fails.
    pub notifications: bool,
    /// Where the GUI saves one-off downloads.
    pub download_folder: String,
    pub pairs: Vec<Pair>,
    /// Storage of the person's Proton plan in GB (1024³ bytes); 0 = not set.
    /// The CLI cannot tell it; the window's storage meter uses it.
    pub storage_plan_gb: u64,
    /// How many Drive folders are compared at the same time (each one is a
    /// `proton-drive` process): 1 to 32.
    pub parallel_checks: u32,
    /// The most local files one sync moves to the trash on its own because
    /// they were deleted on Drive. When Drive deleted more than that since
    /// the last sync, none is removed until the person says so. The same
    /// limit holds the other way: when more files than that were deleted
    /// here, none goes to Drive's trash until the person says so.
    pub removal_limit: u32,
    /// Sync what was deleted, renamed or moved (folder pairs that sync both
    /// ways). Off: as before, nothing is ever renamed, moved or removed, and
    /// a file that is on one side only is copied to the other.
    pub sync_moves_and_deletions: bool,
    /// A file or folder deleted here goes to Drive's trash (where renames,
    /// moves and deletions are synced), if Drive still has it as it was
    /// here. Off: it is fetched from Drive again, as before.
    pub trash_on_drive: bool,
    /// Path of the events helper (see [`crate::events`]), which tells what
    /// changed on Drive within seconds; empty = not used, and a sync finds
    /// changes by looking at Drive as before.
    pub events_path: String,
    /// Start a sync as soon as something changes in a synced folder here
    /// or, with the events helper, on Drive (see [`crate::watch`]). Off:
    /// only the timer starts syncs.
    pub watch: bool,
    /// The window's title bar: the desktop's or the window's own.
    pub title_bar: TitleBar,
    /// Where files removed by a sync go instead of the desktop's trash (not
    /// a setting: the tests use it).
    #[serde(skip)]
    pub trash_home: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            cli_path: String::new(),
            interval_minutes: INTERVAL_MINUTES_DEFAULT,
            paused: false,
            notifications: true,
            download_folder: "~/Downloads".to_string(),
            pairs: Vec::new(),
            storage_plan_gb: 0,
            parallel_checks: PARALLEL_CHECKS_DEFAULT,
            removal_limit: REMOVAL_LIMIT_DEFAULT,
            sync_moves_and_deletions: true,
            trash_on_drive: true,
            events_path: String::new(),
            watch: true,
            title_bar: TitleBar::Auto,
            trash_home: None,
        }
    }
}

/// `/my-files` or a folder below it; anything else becomes `/my-files`.
pub fn normalize_remote(text: &str) -> String {
    let mut remote = text.trim().to_string();
    if !remote.starts_with('/') {
        remote.insert(0, '/');
    }
    while remote.len() > 1 && remote.ends_with('/') && !remote.ends_with("\\/") {
        remote.pop();
    }
    let below = remote.strip_prefix(REMOTE_ROOT).is_some_and(|rest| rest.starts_with('/') && rest.len() > 1);
    if remote == REMOTE_ROOT || below {
        remote
    } else {
        REMOTE_ROOT.to_string()
    }
}

/// Lowercase letters, digits and `-` only, so the id is safe as a directory name.
fn clean_id(text: &str) -> String {
    let id: String =
        text.trim().to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    id.trim_matches('-').to_string()
}

/// An id for a new pair, derived from the folder name.
pub fn new_pair_id(local: &str, taken: &HashSet<String>) -> String {
    let base = clean_id(Path::new(local.trim_end_matches('/')).file_name().and_then(|n| n.to_str()).unwrap_or(""));
    let base = if base.is_empty() || base == "default" { "pair".to_string() } else { base };
    if !taken.contains(&base) {
        return base;
    }
    (2..).map(|n| format!("{base}-{n}")).find(|id| !taken.contains(id)).unwrap()
}

/// The pair the original script synced: `~/ProtonDrive` ↔ `/my-files`, or
/// whatever its environment variables and state files say.
fn legacy_pair() -> Pair {
    let local = std::env::var("PROTON_SYNC_LOCAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| util::read_trimmed(&paths::state_dir().join("root")))
        .unwrap_or_else(|| "~/ProtonDrive".to_string());
    let remote = std::env::var("PROTON_SYNC_REMOTE").unwrap_or_else(|_| REMOTE_ROOT.to_string());
    Pair { id: "default".to_string(), local, remote: normalize_remote(&remote), ..Pair::default() }
}

impl Config {
    /// Makes every value valid. Pairs without a local folder are dropped;
    /// with no pair left, the original script's pair is used.
    pub fn normalize(&mut self) {
        self.interval_minutes = match self.interval_minutes {
            0 => INTERVAL_MINUTES_DEFAULT,
            n => n.clamp(INTERVAL_MINUTES_MIN, INTERVAL_MINUTES_MAX),
        };
        self.cli_path = self.cli_path.trim().to_string();
        self.events_path = self.events_path.trim().to_string();
        self.parallel_checks = match self.parallel_checks {
            0 => PARALLEL_CHECKS_DEFAULT,
            n => n.min(PARALLEL_CHECKS_MAX),
        };
        self.removal_limit = self.removal_limit.min(REMOVAL_LIMIT_MAX);
        if self.download_folder.trim().is_empty() {
            self.download_folder = "~/Downloads".to_string();
        }
        self.pairs.retain(|p| !p.local.trim().is_empty());
        let mut taken = HashSet::new();
        for pair in &mut self.pairs {
            pair.local = pair.local.trim().to_string();
            pair.remote = normalize_remote(&pair.remote);
            pair.exclude = pair.exclude.iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect();
            let id = clean_id(&pair.id);
            pair.id = if id.is_empty() || taken.contains(&id) { new_pair_id(&pair.local, &taken) } else { id };
            taken.insert(pair.id.clone());
        }
        if self.pairs.is_empty() {
            self.pairs.push(legacy_pair());
        }
    }

    /// Problems that make syncing unsafe: a local folder inside another
    /// pair's folder, or two pairs sharing a Drive folder tree.
    pub fn check_pairs(&self) -> Result<(), String> {
        for (i, a) in self.pairs.iter().enumerate() {
            let a_local = a.local_path();
            if !a_local.is_absolute() {
                return Err(format!("The local folder “{}” must be an absolute path.", a.local));
            }
            for b in &self.pairs[i + 1..] {
                let b_local = b.local_path();
                if a_local.starts_with(&b_local) || b_local.starts_with(&a_local) {
                    return Err(format!(
                        "The local folders “{}” and “{}” overlap. Each synced folder must be separate.",
                        a.local, b.local
                    ));
                }
                let (ra, rb) = (format!("{}/", a.remote), format!("{}/", b.remote));
                if ra.starts_with(&rb) || rb.starts_with(&ra) {
                    return Err(format!(
                        "The Drive folders “{}” and “{}” overlap. Each synced folder must use its own Drive folder.",
                        a.remote, b.remote
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn enabled_pairs(&self) -> impl Iterator<Item = &Pair> {
        self.pairs.iter().filter(|p| p.enabled)
    }

    /// Whether renames, moves and deletions are synced for `pair`: it syncs
    /// both ways, and that is not switched off.
    pub fn follows_changes(&self, pair: &Pair) -> bool {
        self.sync_moves_and_deletions && pair.direction.downloads() && pair.direction.uploads()
    }

    pub fn load_from(path: &Path) -> Config {
        let mut config: Config =
            fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        config.normalize();
        config
    }

    /// Like [`Config::load_from`], but a file that exists and cannot be
    /// understood is an error. The sync uses this: falling back to the
    /// default folder pair because of a typo would sync the wrong folders.
    pub fn try_load_from(path: &Path) -> Result<Config, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::load_from(path)),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let mut config: Config =
            serde_json::from_str(&text).map_err(|e| format!("{} is not valid: {e}", path.display()))?;
        config.normalize();
        Ok(config)
    }

    pub fn try_load() -> Result<Config, String> {
        Config::try_load_from(&paths::config_file())
    }

    pub fn load() -> Config {
        Config::load_from(&paths::config_file())
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let mut config = self.clone();
        config.normalize();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut text = serde_json::to_string_pretty(&config).map_err(io::Error::other)?;
        text.push('\n');
        util::write_atomic(path, text.as_bytes())
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&paths::config_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_draws_the_title_bar_on_plasma_unless_told_otherwise() {
        assert!(TitleBar::Auto.by_system("KDE") && TitleBar::Auto.by_system("ubuntu:kde"));
        assert!(!TitleBar::Auto.by_system("GNOME") && !TitleBar::Auto.by_system("") && !TitleBar::Auto.by_system("ubuntu:GNOME"));
        assert!(TitleBar::System.by_system("GNOME") && !TitleBar::BuiltIn.by_system("KDE"));
        // an older settings file has no such entry; a written one is read back
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.title_bar, TitleBar::Auto);
        let chosen: Config = serde_json::from_str(r#"{"title_bar": "built-in"}"#).unwrap();
        assert_eq!(chosen.title_bar, TitleBar::BuiltIn);
        assert!(serde_json::to_string(&chosen).unwrap().contains(r#""title_bar":"built-in""#));
    }

    fn pair(id: &str, local: &str, remote: &str) -> Pair {
        Pair { id: id.into(), local: local.into(), remote: remote.into(), ..Pair::default() }
    }

    #[test]
    fn a_broken_file_is_an_error_for_the_sync() {
        let dir = util::test_dir("config-broken");
        let file = dir.join("config.json");
        assert!(Config::try_load_from(&file).is_ok(), "no file: defaults");
        fs::write(&file, "{ \"pairs\": [ ").unwrap();
        assert!(Config::try_load_from(&file).unwrap_err().contains("not valid"));
        fs::write(&file, r#"{"pairs":[{"local":"/x","remote":"/my-files/X"}]}"#).unwrap();
        assert_eq!(Config::try_load_from(&file).unwrap().pairs[0].local, "/x");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remote_roots() {
        assert_eq!(normalize_remote(""), "/my-files");
        assert_eq!(normalize_remote("my-files/Work/"), "/my-files/Work");
        assert_eq!(normalize_remote("/my-files/"), "/my-files");
        assert_eq!(normalize_remote("/my-filesX"), "/my-files");
        assert_eq!(normalize_remote("/photos"), "/my-files");
        assert_eq!(normalize_remote("/my-files/a\\/"), "/my-files/a\\/");
    }

    #[test]
    fn normalize_fixes_ids_and_values() {
        let mut c = Config {
            interval_minutes: 1,
            pairs: vec![
                pair("", "/data/Work Files/", "my-files/Work"),
                pair("work-files", "/other/Work Files", "/my-files/Other"),
                pair("default", "/x/default", "/my-files/D"),
                pair("x", "  ", "/my-files"),
            ],
            ..Config::default()
        };
        c.pairs[0].exclude = vec![" *.iso ".into(), "".into()];
        c.normalize();
        assert_eq!(c.interval_minutes, INTERVAL_MINUTES_MIN);
        assert_eq!(c.pairs.len(), 3);
        assert_eq!(c.pairs[0].id, "work-files");
        assert_eq!(c.pairs[0].remote, "/my-files/Work");
        assert_eq!(c.pairs[0].exclude, vec!["*.iso".to_string()]);
        assert_eq!(c.pairs[1].id, "work-files-2");
        assert_eq!(c.pairs[2].id, "default");
        let again = c.clone();
        c.normalize();
        assert_eq!(c, again, "normalize is stable");
    }

    #[test]
    fn missing_file_gives_the_original_pair() {
        let c = Config::load_from(Path::new("/nonexistent/config.json"));
        assert_eq!(c.pairs.len(), 1);
        assert_eq!(c.pairs[0].id, "default");
        assert_eq!(c.interval_minutes, 60);
        assert!(c.notifications && !c.paused);
    }

    #[test]
    fn overlap_checks() {
        let mut c = Config {
            pairs: vec![pair("a", "/data/a", "/my-files/A"), pair("b", "/data/b", "/my-files/B")],
            ..Config::default()
        };
        assert!(c.check_pairs().is_ok());
        c.pairs[1].local = "/data/a/sub".into();
        assert!(c.check_pairs().unwrap_err().contains("local folders"));
        c.pairs[1].local = "/data/ab".into();
        assert!(c.check_pairs().is_ok(), "a name prefix is not an overlap");
        c.pairs[1].remote = "/my-files/A/Sub".into();
        assert!(c.check_pairs().unwrap_err().contains("Drive folders"));
        c.pairs[1].remote = "/my-files/AB".into();
        assert!(c.check_pairs().is_ok());
        c.pairs[1].local = "relative".into();
        assert!(c.check_pairs().unwrap_err().contains("absolute"));
    }

    #[test]
    fn round_trip() {
        let dir = util::test_dir("config");
        let file = dir.join("sub/config.json");
        let mut c = Config {
            pairs: vec![Pair { direction: Direction::UploadOnly, ..pair("a", "~/A", "/my-files/A") }],
            paused: true,
            ..Config::default()
        };
        c.save_to(&file).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"upload-only\""), "{text}");
        let loaded = Config::load_from(&file);
        c.normalize();
        assert_eq!(loaded, c);
        assert_eq!(loaded.pairs[0].local_path(), paths::home().join("A"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
