//! Where things live on disk.

use std::env;
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// State files read by the GUI and the file-manager plugin.
/// `$PROTON_SYNC_STATE`, else `~/.local/state/proton-drive-sync`.
pub fn state_dir() -> PathBuf {
    env_path("PROTON_SYNC_STATE").unwrap_or_else(|| home().join(".local/state/proton-drive-sync"))
}

/// `$PROTON_SYNC_CONFIG`, else `$XDG_CONFIG_HOME/proton-drive-sync`, else `~/.config/proton-drive-sync`.
pub fn config_dir() -> PathBuf {
    env_path("PROTON_SYNC_CONFIG")
        .map(|p| if config_override_is_file(&p) { p.parent().map(Path::to_path_buf).unwrap_or_default() } else { p })
        .or_else(|| env_path("XDG_CONFIG_HOME").map(|d| d.join("proton-drive-sync")))
        .unwrap_or_else(|| home().join(".config/proton-drive-sync"))
}

/// `$PROTON_SYNC_CONFIG` may also name the file itself (`…/something.json`).
fn config_override_is_file(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "json") || path.is_file()
}

pub fn config_file() -> PathBuf {
    match env_path("PROTON_SYNC_CONFIG") {
        Some(path) if config_override_is_file(&path) => path,
        _ => config_dir().join("config.json"),
    }
}

/// Installed data files (status icons). `~/.local/share/proton-drive-sync`.
pub fn data_dir() -> PathBuf {
    env_path("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share")).join("proton-drive-sync")
}

pub fn systemd_user_dir() -> PathBuf {
    env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join("systemd/user")
}

pub fn autostart_dir() -> PathBuf {
    env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join("autostart")
}

/// State directory of one synced folder. The pair with id `default` uses the
/// state directory itself, which is the layout of the original Python script.
pub fn pair_state_dir(pair_id: &str) -> PathBuf {
    if pair_id == "default" {
        state_dir()
    } else {
        state_dir().join("pairs").join(pair_id)
    }
}

/// Expands a leading `~` or `~/`.
pub fn expand_tilde(text: &str) -> PathBuf {
    let text = text.trim();
    if text == "~" {
        home()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(text)
    }
}

/// Shortens a path below the home directory to `~/…` for display.
pub fn display_path(path: &Path) -> String {
    match path.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde() {
        assert_eq!(expand_tilde("~"), home());
        assert_eq!(expand_tilde(" ~/a b "), home().join("a b"));
        assert_eq!(expand_tilde("/x/~"), PathBuf::from("/x/~"));
        assert_eq!(display_path(&home().join("ProtonDrive")), "~/ProtonDrive");
        assert_eq!(display_path(Path::new("/srv/x")), "/srv/x");
    }

    #[test]
    fn default_pair_uses_the_state_dir_itself() {
        assert_eq!(pair_state_dir("default"), state_dir());
        assert_eq!(pair_state_dir("work"), state_dir().join("pairs/work"));
    }
}
