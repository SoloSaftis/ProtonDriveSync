//! Shows the sync state on the desktop: the state files read by the GUI and
//! the Dolphin plugin, the icon of the folder's entry in Dolphin's sidebar,
//! and, when the plugin is not installed, badge icons on the folders.
//!
//! Which state a folder shows as a whole is decided in [`crate::shown`]:
//! the run's own state (the `status` file) is only one part of it.

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};

use regex::Regex;

use crate::paths;
use crate::status::State;
use crate::util::write_atomic;

/// First line of the `.directory` files this program writes, so it never
/// touches one the user made.
const ICON_TAG: &str = "# managed by proton-drive-sync";

static ICON_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<bookmark:icon name="[^"]*"/>"#).unwrap());

/// The Dolphin overlay plugin draws emblems on every file and folder; when it
/// is installed the `.directory` folder icons are not needed and get removed.
pub fn plugin_installed() -> bool {
    Path::new("/usr/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so").exists()
        || paths::home().join(".local/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so").exists()
}

/// File name of the Dolphin overlay plugin.
const PLUGIN_FILE: &str = "protondrivesync.so";

/// Whether a process's memory map (`/proc/PID/maps`) holds a copy of the
/// emblem plugin whose file has since been replaced: an update installed a
/// new plugin while that process was open.
fn maps_replaced_plugin(maps: &str) -> bool {
    maps.lines().any(|line| {
        line.split_once('/').is_some_and(|(_, path)| {
            path.strip_suffix(" (deleted)").is_some_and(|p| p.ends_with(&format!("/{PLUGIN_FILE}")))
        })
    })
}

/// Whether a process's memory map shows that it loaded Dolphin's emblem
/// plugins (any of them: Dolphin brings its own) but not this one: Dolphin
/// was started with a plugin folder that leaves this one out.
fn maps_lack_plugin(maps: &str) -> bool {
    let mut overlay = false;
    for line in maps.lines() {
        let Some((_, path)) = line.split_once('/') else { continue };
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        if path.ends_with(&format!("/{PLUGIN_FILE}")) {
            return false;
        }
        overlay |= path.contains("/kf6/overlayicon/");
    }
    overlay
}

/// The memory maps of the running Dolphin windows (processes).
fn dolphin_maps() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter(|e| fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim_end() == "dolphin"))
        .filter_map(|e| fs::read_to_string(e.path().join("maps")).ok())
        .collect()
}

/// How many Dolphin windows (processes) still use an older copy of the
/// emblem plugin. They keep showing its older emblems until Dolphin is
/// closed and opened again (a plugin is loaded once per process).
pub fn dolphins_with_old_plugin() -> usize {
    dolphin_maps().iter().filter(|m| maps_replaced_plugin(m)).count()
}

/// How many Dolphin windows (processes) show no sync emblems although the
/// plugin is installed: Dolphin did not look in its folder (another add-on
/// started it with `QT_PLUGIN_PATH` set to its own folder only, or the
/// session started before the install).
pub fn dolphins_without_plugin() -> usize {
    if !plugin_installed() {
        return 0;
    }
    dolphin_maps().iter().filter(|m| maps_lack_plugin(m)).count()
}

pub fn status_icon(state: State) -> PathBuf {
    paths::data_dir().join("icons").join(format!("{}.png", state.as_str()))
}

/// `file://` URI of an absolute path, percent-encoded like Python's `Path.as_uri`.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/_.-~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// Writes the state files of one synced folder.
pub fn write_state(state_dir: &Path, local: &Path, state: State) {
    let _ = fs::create_dir_all(state_dir);
    let _ = write_atomic(&state_dir.join("root"), format!("{}\n", local.display()).as_bytes());
    let _ = write_atomic(&state_dir.join("status"), format!("{}\n", state.as_str()).as_bytes());
}

/// Returns `xml` with the icon of the sidebar entry for `local` replaced, or
/// `None` if there is no such entry or nothing to change.
fn with_sidebar_icon(xml: &str, local: &Path, icon: &Path) -> Option<String> {
    let start = xml.find(&format!("<bookmark href=\"{}\">", file_uri(local)))?;
    let end = start + xml[start..].find("</bookmark>")?;
    let block = &xml[start..end];
    let replacement = format!("<bookmark:icon name=\"{}\"/>", icon.display());
    if !ICON_RE.is_match(block) {
        return None;
    }
    let new_block = ICON_RE.replace(block, regex::NoExpand(&replacement));
    (new_block != block).then(|| format!("{}{}{}", &xml[..start], new_block, &xml[end..]))
}

/// Points the Places (sidebar) entry for `local` at the icon for the state.
fn set_sidebar_icon(local: &Path, icon: &Path) {
    set_sidebar_icon_in(&paths::home().join(".local/share/user-places.xbel"), local, icon);
}

/// The same, in the Places file `places`. The file is the person's own and
/// is written by the window and by a running sync, which are two programs:
/// each writes a complete copy under a name of its own and renames it into
/// place, so the file is never half-written and never a mix of two.
fn set_sidebar_icon_in(places: &Path, local: &Path, icon: &Path) {
    let Ok(xml) = fs::read_to_string(places) else { return };
    let Some(updated) = with_sidebar_icon(&xml, local, icon) else { return };
    let mut name = places.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".pds-{}.tmp", std::process::id()));
    let tmp = places.with_file_name(name);
    let written = fs::write(&tmp, updated.as_bytes()).and_then(|()| {
        // (the file keeps who may read it)
        if let Ok(md) = fs::metadata(places) {
            fs::set_permissions(&tmp, md.permissions())?;
        }
        fs::rename(&tmp, places)
    });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Badge icons on `local` and its top-level folders through `.directory`
/// files. When the plugin is installed it draws the badges itself: the
/// top-level folders' files are removed again, and the synced folder keeps
/// the app icon (`.directory` is never uploaded).
fn sync_directory_icons(local: &Path, icon: &Path, plugin: bool) -> Vec<PathBuf> {
    let content = format!("{ICON_TAG}\n[Desktop Entry]\nIcon={}\n", icon.display());
    let root_content = if plugin { format!("{ICON_TAG}\n[Desktop Entry]\nIcon={}\n", crate::APP_ID) } else { content.clone() };
    let Ok(entries) = fs::read_dir(local) else { return Vec::new() };
    let mut targets: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    targets.sort();
    targets.insert(0, local.to_path_buf());

    let mut changed = Vec::new();
    for dir in targets {
        let file = dir.join(".directory");
        let current = fs::read(&file).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        if current.as_ref().is_some_and(|c| !c.starts_with(ICON_TAG)) {
            continue; // the user's own .directory
        }
        let want = if dir == local { Some(root_content.as_str()) } else { (!plugin).then_some(content.as_str()) };
        if current.as_deref() == want {
            continue; // nothing to do
        }
        let Ok(md) = fs::metadata(&dir) else { continue };
        let done = match want {
            Some(text) => fs::write(&file, text),
            None => fs::remove_file(&file),
        };
        if done.is_err() {
            continue;
        }
        // keep the folder's own date
        if let (Ok(accessed), Ok(modified), Ok(handle)) = (md.accessed(), md.modified(), File::open(&dir)) {
            let _ = handle.set_times(FileTimes::new().set_accessed(accessed).set_modified(modified));
        }
        changed.push(dir);
    }
    changed
}

/// Asks Dolphin and other KDE apps to redraw these folders.
fn notify_changed(changed: &[PathBuf]) {
    if changed.is_empty() {
        return;
    }
    let urls: Vec<String> = changed.iter().map(|d| format!("'{}'", file_uri(d).replace('\'', "%27"))).collect();
    let _ = Command::new("gdbus")
        .args(["emit", "--session", "--object-path", "/KDirNotify", "--signal", "org.kde.KDirNotify.FilesChanged"])
        .arg(format!("[{}]", urls.join(", ")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Records the state of one synced folder and, with `integrate`, shows that
/// very state in the file manager. Only right for a state that is the whole
/// answer whatever the files say (`paused`); a run records its state with
/// [`write_state`] and has [`crate::shown`] work out what to show.
pub fn set_status(state_dir: &Path, local: &Path, state: State, integrate: bool) {
    write_state(state_dir, local, state);
    if integrate {
        show_status(local, state);
    }
}

/// Shows `state` in the file manager (the Places entry, the synced folder's
/// icon) without recording it. Changes nothing, and costs next to nothing,
/// when that is what is shown already.
pub fn show_status(local: &Path, state: State) {
    // one at a time: a run shows it from its heartbeat thread too
    static SHOWING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = SHOWING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let icon = status_icon(state);
    if !icon.exists() || !local.is_dir() {
        return;
    }
    set_sidebar_icon(local, &icon);
    notify_changed(&sync_directory_icons(local, &icon, plugin_installed()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dolphin_with_an_older_plugin_is_found() {
        let now = "7f1a2c000000-7f1a2c010000 r--p 00000000 00:1f 4242   /usr/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so\n";
        let old = "7f1a2c000000-7f1a2c010000 r--p 00000000 00:1f 4242   /usr/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so (deleted)\n";
        let other = "7f1a2c000000-7f1a2c010000 r--p 00000000 00:1f 77     /usr/lib/libother.so (deleted)\n7f1a2d000000-7f1a2d001000 rw-p 00000000 00:00 0 [heap]\n";
        assert!(!maps_replaced_plugin(now));
        assert!(maps_replaced_plugin(&format!("{other}{old}")));
        assert!(!maps_replaced_plugin(other));
        assert!(!maps_replaced_plugin(""));
        // a test process is no Dolphin
        let _ = dolphins_with_old_plugin();
    }

    #[test]
    fn dolphin_without_this_plugin_is_found() {
        let iso = "7f1a2c000000-7f1a2c010000 r--p 00000000 00:1f 11   /usr/lib/qt6/plugins/kf6/overlayicon/mountedisooverlay.so\n";
        let ours = "7f1a2d000000-7f1a2d010000 r--p 00000000 00:1f 12   /home/me/.local/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so\n";
        let old = "7f1a2d000000-7f1a2d010000 r--p 00000000 00:1f 12   /usr/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so (deleted)\n";
        let lib = "7f1a2e000000-7f1a2e001000 r--p 00000000 00:1f 13   /usr/lib/libKF6KIOCore.so.6\n";
        assert!(maps_lack_plugin(&format!("{lib}{iso}")));
        assert!(!maps_lack_plugin(&format!("{lib}{iso}{ours}")));
        assert!(!maps_lack_plugin(&format!("{iso}{old}")));
        // not yet loaded any emblem plugin (a Dolphin started in the background): not known
        assert!(!maps_lack_plugin(lib));
        assert!(!maps_lack_plugin(""));
        let _ = dolphins_without_plugin();
    }

    #[test]
    fn uris() {
        assert_eq!(file_uri(Path::new("/home/me/ProtonDrive")), "file:///home/me/ProtonDrive");
        assert_eq!(file_uri(Path::new("/a b/ø'x")), "file:///a%20b/%C3%B8%27x");
    }

    #[test]
    fn sidebar_icon_is_replaced_only_in_the_right_entry() {
        let xml = concat!(
            "<bookmark href=\"file:///home/me/Other\">\n <bookmark:icon name=\"folder\"/>\n</bookmark>\n",
            "<bookmark href=\"file:///home/me/ProtonDrive\">\n <title>Proton Drive</title>\n",
            " <bookmark:icon name=\"/old/syncing.png\"/>\n</bookmark>\n",
            "<bookmark href=\"file:///home/me/Later\">\n <bookmark:icon name=\"folder\"/>\n</bookmark>\n"
        );
        let local = Path::new("/home/me/ProtonDrive");
        let updated = with_sidebar_icon(xml, local, Path::new("/new/$1synced.png")).unwrap();
        assert_eq!(updated, xml.replace("/old/syncing.png", "/new/$1synced.png"));
        assert_eq!(with_sidebar_icon(&updated, local, Path::new("/new/$1synced.png")), None, "already set");
        assert_eq!(with_sidebar_icon(xml, Path::new("/home/me/Missing"), Path::new("/x.png")), None);
    }

    #[test]
    fn the_places_file_is_rewritten_whole_and_only_when_needed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::util::test_dir("desktop-places");
        fs::create_dir_all(&dir).unwrap();
        let places = dir.join("user-places.xbel");
        let entry = |icon: &str| {
            format!(
                "<xbel>\n<bookmark href=\"file:///home/me/Other\">\n <bookmark:icon name=\"folder\"/>\n</bookmark>\n\
                 <bookmark href=\"file:///home/me/ProtonDrive\">\n <bookmark:icon name=\"{icon}\"/>\n</bookmark>\n</xbel>\n"
            )
        };
        let local = Path::new("/home/me/ProtonDrive");
        fs::write(&places, entry("/icons/syncing.png")).unwrap();
        fs::set_permissions(&places, fs::Permissions::from_mode(0o600)).unwrap();

        set_sidebar_icon_in(&places, local, Path::new("/icons/synced.png"));
        assert_eq!(fs::read_to_string(&places).unwrap(), entry("/icons/synced.png"));
        assert_eq!(fs::metadata(&places).unwrap().permissions().mode() & 0o777, 0o600, "who may read it is kept");
        let names = || fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>();
        assert_eq!(names(), ["user-places.xbel"], "nothing is left beside it");

        // nothing to change: the file is not touched (the file manager reads it again whenever it is)
        let before = fs::metadata(&places).unwrap();
        set_sidebar_icon_in(&places, local, Path::new("/icons/synced.png"));
        set_sidebar_icon_in(&places, Path::new("/home/me/Missing"), Path::new("/icons/failed.png"));
        let after = fs::metadata(&places).unwrap();
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!((before.ino(), before.mtime_nsec()), (after.ino(), after.mtime_nsec()));
        }

        // a file that is not there, or not text, is left alone
        set_sidebar_icon_in(&dir.join("missing.xbel"), local, Path::new("/icons/synced.png"));
        fs::write(&places, [0xff, 0xfe, 0x00]).unwrap();
        set_sidebar_icon_in(&places, local, Path::new("/icons/synced.png"));
        assert_eq!(fs::read(&places).unwrap(), [0xff, 0xfe, 0x00]);
        assert_eq!(names(), ["user-places.xbel"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn directory_icons_are_written_and_removed_but_user_files_are_kept() {
        let root = crate::util::test_dir("desktop");
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        fs::write(root.join("B/.directory"), "[Desktop Entry]\nIcon=mine\n").unwrap();
        fs::write(root.join("file.txt"), "x").unwrap();
        let before = fs::metadata(root.join("A")).unwrap().modified().unwrap();

        sync_directory_icons(&root, Path::new("/icons/synced.png"), false);
        let written = fs::read_to_string(root.join("A/.directory")).unwrap();
        assert_eq!(written, "# managed by proton-drive-sync\n[Desktop Entry]\nIcon=/icons/synced.png\n");
        assert!(root.join(".directory").exists());
        assert_eq!(fs::read_to_string(root.join("B/.directory")).unwrap(), "[Desktop Entry]\nIcon=mine\n");
        assert_eq!(fs::metadata(root.join("A")).unwrap().modified().unwrap(), before, "folder date is kept");

        sync_directory_icons(&root, Path::new("/icons/synced.png"), true);
        assert!(!root.join("A/.directory").exists());
        assert_eq!(
            fs::read_to_string(root.join(".directory")).unwrap(),
            format!("# managed by proton-drive-sync\n[Desktop Entry]\nIcon={}\n", crate::APP_ID),
            "the synced folder shows the app icon"
        );
        assert!(root.join("B/.directory").exists());
        assert!(sync_directory_icons(&root, Path::new("/icons/synced.png"), true).is_empty(), "nothing to change twice");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn state_files() {
        let dir = crate::util::test_dir("desktop-state");
        set_status(&dir.join("s"), Path::new("/data/x"), State::Failed, false);
        assert_eq!(fs::read_to_string(dir.join("s/root")).unwrap(), "/data/x\n");
        assert_eq!(fs::read_to_string(dir.join("s/status")).unwrap(), "failed\n");
        fs::remove_dir_all(&dir).unwrap();
    }
}
