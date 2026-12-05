//! How much Drive storage the account uses, for the storage meter at the
//! bottom of the window (as in Proton's Windows and macOS apps).
//!
//! Proton's CLI has no quota command, so the used space is measured with
//! `filesystem size` (trashed items included) of My files and of the Photos
//! library, and kept in `storage.json` in the state folder. The plan's size
//! cannot be read through the CLI at all: the person picks it in Settings
//! (`Config::storage_plan_gb`).

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{Cli, CliError, CliResult};
use crate::util;

/// One GB as Proton counts plan sizes (1024³ bytes).
pub const GB: u64 = 1024 * 1024 * 1024;

/// Plan sizes offered in Settings, in GB (0 = not set). Proton's plans:
/// Free 5 GB (up to 20 GB with rewards), Drive Plus 200 GB, Unlimited 500 GB,
/// Duo 1 TB, Family 3 TB, Visionary 6 TB; and the larger Drive plans.
pub const PLAN_SIZES_GB: [u64; 10] = [0, 5, 20, 200, 500, 1024, 2048, 3072, 6144, 10240];

/// How old a measurement may get before it is taken again.
pub const MAX_AGE_SECS: i64 = 30 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// My files, with its trash.
    pub my_files: u64,
    /// The Photos library (`None`: the account has no photos).
    pub photos: Option<u64>,
    /// Id of the Photos library's root folder, found once from a photo.
    pub photos_root: Option<String>,
    /// Unix time of the measurement.
    pub measured: i64,
}

impl Usage {
    pub fn used(&self) -> u64 {
        self.my_files + self.photos.unwrap_or(0)
    }

    pub fn is_stale(&self, now: i64) -> bool {
        now - self.measured > MAX_AGE_SECS || self.measured > now
    }
}

fn file(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("storage.json")
}

pub fn load(state_dir: &Path) -> Option<Usage> {
    fs::read_to_string(file(state_dir)).ok().and_then(|t| serde_json::from_str(&t).ok())
}

pub fn save(state_dir: &Path, usage: &Usage) {
    if fs::create_dir_all(state_dir).is_ok() {
        if let Ok(text) = serde_json::to_string(usage) {
            let _ = util::write_atomic(&file(state_dir), text.as_bytes());
        }
    }
}

/// The root folder of the Photos library: the parent of any photo.
fn find_photos_root(cli: &Cli) -> CliResult<Option<String>> {
    let timeline = cli.photo_timeline()?;
    let Some(path) = timeline.first().and_then(crate::cli::photo_path) else { return Ok(None) };
    let info = cli.info(&path)?;
    Ok(info.get("parentUid").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
}

/// Measures the space used now. `previous` saves looking up the Photos root.
pub fn measure(cli: &Cli, previous: Option<&Usage>, now: i64) -> CliResult<Usage> {
    let my_files = cli.size(crate::config::REMOTE_ROOT)?;
    let known_root = previous.and_then(|p| p.photos_root.clone());
    let photos_size = |root: &str| cli.size(&format!("/photos/{root}"));
    let (photos, photos_root) = match known_root {
        Some(root) => match photos_size(&root) {
            Ok(size) => (Some(size), Some(root)),
            // the library was replaced: look it up again
            Err(CliError::Failed(_)) => match find_photos_root(cli)? {
                Some(root) => (Some(photos_size(&root)?), Some(root)),
                None => (None, None),
            },
            Err(err) => return Err(err),
        },
        None => match find_photos_root(cli)? {
            Some(root) => (Some(photos_size(&root)?), Some(root)),
            None => (None, None),
        },
    };
    Ok(Usage { my_files, photos, photos_root, measured: now })
}

/// `3 TB`, `200 GB`, `2.5 GB`: a size without a trailing `.0`.
pub fn short_size(bytes: u64) -> String {
    util::format_size(Some(bytes)).replace(".0 ", " ")
}

/// What the meter says: (`2.5 GB of 3 TB used`, `2.9 TB left`, share used
/// 0..1). Without a plan size only the used space is known.
pub fn describe(used: u64, plan_gb: u64) -> (String, Option<String>, Option<f64>) {
    if plan_gb == 0 {
        return (format!("{} used", short_size(used)), None, None);
    }
    let total = plan_gb.saturating_mul(GB);
    let left = total.saturating_sub(used);
    let share = (used as f64 / total as f64).clamp(0.0, 1.0);
    let left_text = if used > total { format!("{} over your plan", short_size(used - total)) } else { format!("{} left", short_size(left)) };
    (format!("{} of {} used", short_size(used), short_size(total)), Some(left_text), Some(share))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_texts() {
        let (used, left, share) = describe(2_670_000_000, 3072);
        assert_eq!(used, "2.5 GB of 3 TB used");
        assert_eq!(left.as_deref(), Some("3 TB left"));
        assert!(share.unwrap() < 0.001);
        assert_eq!(describe(5 * GB, 0), ("5 GB used".to_string(), None, None));
        let (_, left, share) = describe(6 * GB, 5);
        assert_eq!(left.as_deref(), Some("1 GB over your plan"));
        assert_eq!(share, Some(1.0));
        assert_eq!(short_size(200 * GB), "200 GB");
    }

    #[test]
    fn usage_file() {
        let dir = util::test_dir("storage");
        assert_eq!(load(&dir), None);
        let usage = Usage { my_files: 10, photos: Some(5), photos_root: Some("v~r".into()), measured: 100 };
        save(&dir, &usage);
        assert_eq!(load(&dir), Some(usage.clone()));
        assert_eq!(usage.used(), 15);
        assert!(usage.is_stale(100 + MAX_AGE_SECS + 1));
        assert!(!usage.is_stale(100 + 60));
    }
}
