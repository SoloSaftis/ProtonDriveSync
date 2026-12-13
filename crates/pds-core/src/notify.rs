//! Desktop notifications for failed runs, through `notify-send`.
//!
//! Ported from `proton_drive_desktop/notify.py` of VoxHash's
//! proton-drive-desktop (MIT): the same failure is announced at most once
//! every 15 minutes, and a successful run resets that.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::util;

pub const DEBOUNCE_SECONDS: i64 = 900;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct NotifyState {
    key: String,
    at: i64,
}

/// What to tell the user about a failed run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub summary: String,
    pub body: String,
    pub urgency: &'static str,
    /// The icon and the kind of notice, as the desktop names them.
    pub icon: &'static str,
    pub category: &'static str,
    key: String,
}

const FAILED_ICON: &str = "emblem-protonsync-failed";
const FAILED_CATEGORY: &str = "transfer.error";

pub fn failure_notice(detail: &str, auth_expired: bool) -> Notice {
    if auth_expired {
        let body = "Sign in again so your folders can sync.".to_string();
        return Notice {
            summary: "Proton Drive session expired".to_string(),
            key: format!("auth:{body}"),
            body,
            urgency: "critical",
            icon: FAILED_ICON,
            category: FAILED_CATEGORY,
        };
    }
    let first = detail.lines().next().unwrap_or("").trim();
    let body = if first.is_empty() {
        "Open Proton Drive Sync to see the details.".to_string()
    } else if first.chars().count() > 160 {
        format!("{}...", util::truncate(first, 157))
    } else {
        first.to_string()
    };
    Notice {
        summary: "Proton Drive sync failed".to_string(),
        key: format!("worker:{}", util::truncate(first, 200)),
        body,
        urgency: "normal",
        icon: FAILED_ICON,
        category: FAILED_CATEGORY,
    }
}

/// What to tell the user when a sync found files that it holds until the
/// person decides: `files` that are here and no longer on Drive, and `gone`
/// that were deleted here and are still on Drive.
pub fn held_notice(files: u32, gone: u32) -> Notice {
    let there = match files {
        0 => String::new(),
        1 => "1 file here is no longer on Proton Drive. Open Proton Drive Sync to move it to the trash or keep it.".to_string(),
        n => format!("{n} files here are no longer on Proton Drive. Open Proton Drive Sync to move them to the trash or keep them."),
    };
    let here = match gone {
        0 => String::new(),
        1 => "1 file was deleted on this computer and is still on Proton Drive. Open Proton Drive Sync to move it to Drive's trash or get it back.".to_string(),
        n => format!("{n} files were deleted on this computer and are still on Proton Drive. Open Proton Drive Sync to move them to Drive's trash or get them back."),
    };
    let body = [there, here].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
    Notice {
        summary: "Proton Drive Sync needs your decision".to_string(),
        key: format!("held:{files}:{gone}"),
        body,
        urgency: "normal",
        icon: "dialog-question",
        category: "transfer",
    }
}

fn state_file(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("notify-state.json")
}

/// True unless this same notice was already shown within the debounce time.
/// Records the notice as shown when it returns true.
pub fn should_notify(state_dir: &Path, notice: &Notice, now: i64) -> bool {
    let last: NotifyState = fs::read_to_string(state_file(state_dir))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if last.key == notice.key && now - last.at < DEBOUNCE_SECONDS {
        return false;
    }
    let state = NotifyState { key: notice.key.clone(), at: now };
    if let Ok(text) = serde_json::to_string(&state) {
        let _ = util::write_atomic(&state_file(state_dir), text.as_bytes());
    }
    true
}

/// Forget the last notice (after a successful run).
pub fn clear(state_dir: &Path) {
    let _ = fs::remove_file(state_file(state_dir));
}

pub fn send(notice: &Notice) -> bool {
    Command::new("notify-send")
        .arg(format!("--app-name={}", crate::APP_NAME))
        .arg(format!("--urgency={}", notice.urgency))
        .arg(format!("--icon={}", notice.icon))
        .arg(format!("--category={}", notice.category))
        .arg(&notice.summary)
        .arg(&notice.body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Shows a notification for a failed run unless the same one was shown recently.
pub fn notify_failure(state_dir: &Path, detail: &str, auth_expired: bool) {
    let notice = failure_notice(detail, auth_expired);
    if should_notify(state_dir, &notice, util::now_secs()) {
        send(&notice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices() {
        let n = failure_notice("whatever", true);
        assert_eq!(n.summary, "Proton Drive session expired");
        assert_eq!(n.urgency, "critical");
        let n = failure_notice("download Work: timeout\nsecond line", false);
        assert_eq!(n.body, "download Work: timeout");
        assert_eq!(n.urgency, "normal");
        let long = "x".repeat(300);
        let n = failure_notice(&long, false);
        assert_eq!(n.body.chars().count(), 160);
        assert!(n.body.ends_with("..."));
        assert_eq!(failure_notice("", false).body, "Open Proton Drive Sync to see the details.");
        assert!(held_notice(1, 0).body.starts_with("1 file here is no longer on Proton Drive."));
        assert!(held_notice(3, 0).body.starts_with("3 files here are no longer on Proton Drive."));
        assert!(held_notice(3, 0).body.ends_with("or keep them."));
        assert_eq!(held_notice(0, 1).body, "1 file was deleted on this computer and is still on Proton Drive. Open Proton Drive Sync to move it to Drive's trash or get it back.");
        assert!(held_notice(2, 150).body.contains("or keep them. 150 files were deleted on this computer and are still on Proton Drive."));
    }

    #[test]
    fn debounce() {
        let dir = util::test_dir("notify");
        let a = failure_notice("boom", false);
        let b = failure_notice("other", false);
        assert!(should_notify(&dir, &a, 1000));
        assert!(!should_notify(&dir, &a, 1000 + DEBOUNCE_SECONDS - 1));
        assert!(should_notify(&dir, &a, 1000 + DEBOUNCE_SECONDS));
        assert!(should_notify(&dir, &b, 2000), "a different failure is shown at once");
        clear(&dir);
        assert!(should_notify(&dir, &b, 2001), "a success in between resets the debounce");
        fs::remove_dir_all(&dir).unwrap();
    }
}
