//! The app's own icons, carried inside the program so the window, the
//! taskbar and the tray show them even before anything is installed.
//!
//! They are written once to a small icon theme in the runtime folder
//! (`$XDG_RUNTIME_DIR/proton-drive-sync/icons`), which GTK and the tray host
//! are told to search. Installed copies in `~/.local/share/icons` work too.

use std::path::{Path, PathBuf};

/// The app icon (a folder with a cloud, drawn for this project), named after
/// the application id.
pub const APP_ICON: &str = pds_core::APP_ID;
const APP_ICON_SVG: &str = include_str!("../../../data/icons/apps/io.github.solosaftis.ProtonDriveSync.svg");

/// A folder, in the app icon's purple (drawn for this project), for the
/// folders in the window's lists: icon themes' folders differ a lot, and
/// some follow a desktop accent color that GTK apps do not see.
pub const FOLDER_ICON: &str = "protonsync-folder";
const FOLDER_ICON_SVG: &str = include_str!("../../../data/icons/places/protonsync-folder.svg");

const EMBLEMS: [(&str, &str); 4] = [
    ("emblem-protonsync-synced", include_str!("../../../data/icons/emblem-protonsync-synced.svg")),
    ("emblem-protonsync-syncing", include_str!("../../../data/icons/emblem-protonsync-syncing.svg")),
    ("emblem-protonsync-failed", include_str!("../../../data/icons/emblem-protonsync-failed.svg")),
    ("emblem-protonsync-paused", include_str!("../../../data/icons/emblem-protonsync-paused.svg")),
];

/// Arrows for the files on the Activity page (shipped, so every icon theme
/// shows the same ones).
pub const DOWNLOADED_ICON: &str = "protonsync-download-symbolic";
pub const UPLOADED_ICON: &str = "protonsync-upload-symbolic";
/// Renamed or moved, and moved to the trash, to follow the other side.
pub const RENAMED_ICON: &str = "protonsync-rename-symbolic";
pub const TRASHED_ICON: &str = "protonsync-trash-symbolic";
/// The Help page's icon (themes differ a lot in theirs).
pub const HELP_ICON: &str = "protonsync-help-symbolic";
/// A check mark: some icon themes have no `emblem-ok-symbolic`.
pub const CHECK_ICON: &str = "protonsync-check-symbolic";
const ACTIONS: [(&str, &str); 6] = [
    (RENAMED_ICON, include_str!("../../../data/icons/actions/protonsync-rename-symbolic.svg")),
    (TRASHED_ICON, include_str!("../../../data/icons/actions/protonsync-trash-symbolic.svg")),
    (CHECK_ICON, include_str!("../../../data/icons/actions/protonsync-check-symbolic.svg")),
    (HELP_ICON, include_str!("../../../data/icons/actions/protonsync-help-symbolic.svg")),
    (DOWNLOADED_ICON, include_str!("../../../data/icons/actions/protonsync-download-symbolic.svg")),
    (UPLOADED_ICON, include_str!("../../../data/icons/actions/protonsync-upload-symbolic.svg")),
];

/// Tray pictures per sync state (rendered by scripts/make-status-icons.py):
/// the app icon with the state's badge: a green check when everything is
/// synced, and others while syncing, after a failure or while syncing is
/// stopped.
const TRAY: [(&str, [&[u8]; 3]); 4] = [
    ("synced", [
        include_bytes!("../../../data/icons/tray/synced-32.png"),
        include_bytes!("../../../data/icons/tray/synced-64.png"),
        include_bytes!("../../../data/icons/tray/synced-128.png"),
    ]),
    ("syncing", [
        include_bytes!("../../../data/icons/tray/syncing-32.png"),
        include_bytes!("../../../data/icons/tray/syncing-64.png"),
        include_bytes!("../../../data/icons/tray/syncing-128.png"),
    ]),
    ("failed", [
        include_bytes!("../../../data/icons/tray/failed-32.png"),
        include_bytes!("../../../data/icons/tray/failed-64.png"),
        include_bytes!("../../../data/icons/tray/failed-128.png"),
    ]),
    ("paused", [
        include_bytes!("../../../data/icons/tray/paused-32.png"),
        include_bytes!("../../../data/icons/tray/paused-64.png"),
        include_bytes!("../../../data/icons/tray/paused-128.png"),
    ]),
];

/// A PNG as the tray protocol wants it: ARGB32, network byte order, not premultiplied.
fn tray_icon(png: &'static [u8]) -> Option<ksni::Icon> {
    use gtk::{gdk, glib};
    use gtk::prelude::*;
    let texture = gdk::Texture::from_bytes(&glib::Bytes::from_static(png)).ok()?;
    let (width, height) = (texture.width(), texture.height());
    let mut downloader = gdk::TextureDownloader::new(&texture);
    downloader.set_format(gdk::MemoryFormat::A8r8g8b8);
    let (bytes, stride) = downloader.download_bytes();
    let row = width as usize * 4;
    let mut data = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        data.extend_from_slice(bytes.get(y * stride..y * stride + row)?);
    }
    Some(ksni::Icon { width, height, data })
}

/// The tray pictures of every state, decoded once; the tray sends the picture
/// itself, so it shows whatever icon theme the desktop uses.
pub fn tray_pixmaps() -> Vec<(&'static str, Vec<ksni::Icon>)> {
    TRAY.iter().map(|(state, pngs)| (*state, pngs.iter().filter_map(|png| tray_icon(png)).collect())).collect()
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension("svg.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// Writes the icons to the runtime icon theme and returns its folder, or
/// `None` when there is no runtime folder (the installed icons are used then).
pub fn theme_dir() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir())?;
    let root = runtime.join("proton-drive-sync/icons");
    let scalable = root.join("hicolor/scalable");
    let mut files = vec![(scalable.join(format!("apps/{APP_ICON}.svg")), APP_ICON_SVG), (scalable.join(format!("apps/{FOLDER_ICON}.svg")), FOLDER_ICON_SVG)];
    files.extend(EMBLEMS.iter().map(|(name, svg)| (scalable.join(format!("emblems/{name}.svg")), *svg)));
    files.extend(ACTIONS.iter().map(|(name, svg)| (scalable.join(format!("actions/{name}.svg")), *svg)));
    for (path, svg) in files {
        write_if_changed(&path, svg).ok()?;
    }
    // a theme folder needs an index so every icon host accepts it
    write_if_changed(
        &root.join("hicolor/index.theme"),
        "[Icon Theme]\nName=Hicolor\nComment=Proton Drive Sync icons\nDirectories=scalable/apps,scalable/emblems,scalable/actions\n\n\
         [scalable/apps]\nSize=256\nMinSize=8\nMaxSize=512\nType=Scalable\nContext=Applications\n\n\
         [scalable/emblems]\nSize=64\nMinSize=8\nMaxSize=512\nType=Scalable\nContext=Emblems\n\n\
         [scalable/actions]\nSize=16\nMinSize=8\nMaxSize=512\nType=Scalable\nContext=Actions\n",
    )
    .ok()?;
    Some(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_pictures_are_png() {
        for (_, pngs) in TRAY {
            for png in pngs {
                assert!(png.starts_with(b"\x89PNG"));
            }
        }
    }

    /// Every state's tray picture carries that state's badge in the lower
    /// right corner (a green one when synced). The point looked at is inside
    /// the badge's coloured disc and clear of its white sign.
    #[test]
    fn tray_pictures_carry_the_badge_of_their_state() {
        let colours = [("synced", [0x27, 0xae, 0x60]), ("syncing", [0x29, 0x80, 0xb9]), ("failed", [0xda, 0x44, 0x53]), ("paused", [0x7f, 0x8c, 0x8d])];
        let pixmaps = tray_pixmaps();
        assert_eq!(pixmaps.len(), colours.len());
        for (state, colour) in colours {
            let (_, icons) = pixmaps.iter().find(|(s, _)| *s == state).unwrap();
            assert_eq!(icons.len(), 3, "{state}");
            let icon = icons.iter().find(|icon| icon.width == 128 && icon.height == 128).unwrap();
            assert_eq!(icon.data.len(), 128 * 128 * 4, "{state}");
            let at = (64 * 128 + 90) * 4; // x 90, y 64
            let [alpha, rgb @ ..] = [icon.data[at], icon.data[at + 1], icon.data[at + 2], icon.data[at + 3]];
            assert_eq!(alpha, 255, "{state}");
            assert!(rgb.iter().zip(colour).all(|(got, want)| got.abs_diff(want) <= 4), "{state}: {rgb:?}");
        }
    }

    #[test]
    fn icons_are_svg() {
        assert!(APP_ICON_SVG.trim_start().starts_with("<svg"));
        assert!(EMBLEMS.iter().chain(ACTIONS.iter()).all(|(_, svg)| svg.contains("<svg")));
    }
}
