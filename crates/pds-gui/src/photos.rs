//! Photos: the account's photo timeline grouped by day, and its albums,
//! through the official CLI. Layout and wording follow VoxHash's
//! proton-drive-desktop (a list of albums and days, "N items · N photos").
//!
//! `photo timeline` only gives each photo's id and capture time; reading the
//! details of every photo (`-d`) takes minutes on a large library, so names,
//! sizes and previews are read only for the day (or album) that is opened, a
//! few at a time.
//!
//! Previews: the CLI has no thumbnail command, so each photo of the open day
//! is downloaded into the cache (`~/.cache/proton-drive-sync/photos`) and a
//! small preview is made from it. Previews are kept; the downloaded photos are
//! kept up to `ORIGINALS_CACHE_BYTES` (oldest removed first), so opening one
//! in the image viewer is instant. Videos are not downloaded for a preview.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use adw::prelude::*;
use chrono::{DateTime, Local, NaiveDate};
use gtk::{gio, glib};
use serde_json::Value;

use pds_core::cli::{self, Cancel, Cli, CliError};
use pds_core::{paths, util};

use crate::common::{self, run_bg, Auth, Ctx};

/// Photos read (details and previews) at once while a day is open.
const PREVIEW_WORKERS: usize = 3;
/// Photos handed to one `photo download` run.
const DOWNLOAD_BATCH: usize = 50;
/// Downloaded photos kept in the cache for previews and the image viewer.
const ORIGINALS_CACHE_BYTES: u64 = 2 << 30;
/// Longest side of a preview, in pixels (shown at half that on a HiDPI screen).
const PREVIEW_SIZE: i32 = 360;
/// Photo tag of videos in Proton Drive's timeline.
const VIDEO_TAG: u64 = 2;

#[derive(Debug, Clone)]
struct Photo {
    /// `/photos/<uid>`
    path: String,
    taken: Option<DateTime<Local>>,
    name: Option<String>,
    size: Option<u64>,
    video: bool,
}

/// A video, by its timeline tag or its media type.
fn is_video(node: &Value) -> bool {
    node.get("tags").and_then(Value::as_array).is_some_and(|tags| tags.iter().any(|t| t.as_u64() == Some(VIDEO_TAG)))
        || node.get("mediaType").and_then(Value::as_str).is_some_and(|m| m.starts_with("video/"))
}

impl Photo {
    fn from_node(node: &Value) -> Option<Photo> {
        Some(Photo {
            path: cli::photo_path(node)?,
            taken: cli::capture_time(node).and_then(local_time),
            name: cli::node_name(node),
            size: cli::node_size(node),
            video: is_video(node),
        })
    }

    fn title(&self) -> String {
        match (&self.name, self.taken) {
            (Some(name), _) => name.clone(),
            (None, Some(t)) => format!("Photo {}", t.format("%H:%M:%S")),
            (None, None) => "Photo".to_string(),
        }
    }

    fn subtitle(&self) -> String {
        let when = self.taken.map(|t| t.format("%b %d, %Y %H:%M").to_string()).unwrap_or_default();
        let size = if self.size.is_some() { util::format_size(self.size) } else { String::new() };
        [when, size].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
    }
}

#[derive(Debug, Clone)]
struct Album {
    path: String,
    name: String,
    count: Option<u64>,
}

fn local_time(rfc3339: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(rfc3339).ok().map(|t| t.with_timezone(&Local))
}

fn day_label(day: NaiveDate) -> String {
    day.format("%b %d, %Y").to_string()
}

fn count_text(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// Where previews and downloaded photos are kept.
fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| paths::home().join(".cache"))
        .join("proton-drive-sync/photos")
}

/// A file name for a photo, from its id (`/photos/<uid>`).
fn cache_key(path: &str) -> String {
    let uid = path.strip_prefix("/photos/").unwrap_or(path);
    uid.chars().map(|c| if c.is_ascii_alphanumeric() || "-_=~".contains(c) { c } else { '_' }).collect()
}

fn preview_file(cache: &Path, path: &str) -> PathBuf {
    cache.join("previews").join(format!("{}.img", cache_key(path)))
}

fn note_file(cache: &Path, path: &str) -> PathBuf {
    cache.join("previews").join(format!("{}.txt", cache_key(path)))
}

/// What a preview worker found out about one photo.
#[derive(Debug, Clone, Default, PartialEq)]
struct Preview {
    name: Option<String>,
    size: Option<u64>,
    /// The preview picture, when one could be made.
    picture: Option<PathBuf>,
    video: bool,
}

/// Name, size and kind (`image`, `video` or `none` when no preview can be
/// made) of a photo already looked at, so the day opens without the CLI.
fn read_note(note: &Path) -> Option<(String, u64, String)> {
    let text = fs::read_to_string(note).ok()?;
    let mut lines = text.lines();
    let name = lines.next()?.to_string();
    let size = lines.next()?.parse().ok()?;
    let kind = lines.next()?.to_string();
    (!name.is_empty()).then_some((name, size, kind))
}

fn write_note(note: &Path, name: &str, size: u64, kind: &str) {
    if name.contains('\n') {
        return;
    }
    let _ = fs::create_dir_all(note.parent().unwrap());
    let _ = util::write_atomic(note, format!("{name}\n{size}\n{kind}\n").as_bytes());
}

/// The downloaded photo in a cache folder.
fn original_in(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| p.is_file())
}

fn guess_video(file: &Path) -> bool {
    let ext = file.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "mov" | "m4v" | "3gp" | "mkv" | "webm" | "avi" | "mts")
}

/// The photo itself, downloading it into the cache unless it is there.
fn ensure_original(cli: &Cli, cancel: &Cancel, cache: &Path, path: &str) -> Result<PathBuf, CliError> {
    static DOWNLOADS: AtomicU32 = AtomicU32::new(0);
    let originals = cache.join("originals");
    let dir = originals.join(cache_key(path));
    if let Some(file) = original_in(&dir) {
        // most recently used: removed last when the cache is trimmed
        let _ = fs::File::open(&dir).and_then(|d| d.set_modified(std::time::SystemTime::now()));
        return Ok(file);
    }
    let tmp = originals.join(format!(".download-{}-{}", std::process::id(), DOWNLOADS.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| CliError::Io(e.to_string()))?;
    let args: Vec<OsString> = vec!["photo".into(), "download".into(), "-c".into(), "rename".into(), path.into(), tmp.clone().into()];
    let result = cli.transfer(&args, cancel, None, &mut |_| {}).and_then(|report| report.error().map_or(Ok(()), Err));
    let moved = result.and_then(|()| {
        original_in(&tmp).ok_or_else(|| CliError::Failed("the photo was not downloaded".into()))?;
        // another download of the same photo may have finished first
        if fs::rename(&tmp, &dir).is_err() && original_in(&dir).is_none() {
            return Err(CliError::Io(format!("cannot write {}", dir.display())));
        }
        original_in(&dir).ok_or_else(|| CliError::Failed("the photo was not downloaded".into()))
    });
    let _ = fs::remove_dir_all(&tmp);
    if moved.is_ok() {
        trim_originals(&originals, ORIGINALS_CACHE_BYTES);
    }
    moved
}

/// Whether a process is still running.
fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Removes the least recently used downloaded photos until the rest fit in
/// `max_bytes`, and downloads left behind by a window that has quit.
fn trim_originals(originals: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(originals) else { return };
    let entries: Vec<fs::DirEntry> = entries.flatten().collect();
    for e in &entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let owner = name.strip_prefix(".download-").and_then(|rest| rest.split('-').next()?.parse::<u32>().ok());
        if owner.is_some_and(|pid| !process_alive(pid)) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    let mut dirs: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .iter()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let used = e.metadata().ok()?.modified().ok()?;
            let size = fs::read_dir(e.path()).ok()?.flatten().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
            Some((used, size, e.path()))
        })
        .collect();
    let mut total: u64 = dirs.iter().map(|d| d.1).sum();
    dirs.sort();
    for (_, size, dir) in dirs {
        if total <= max_bytes {
            break;
        }
        if fs::remove_dir_all(&dir).is_ok() {
            total -= size;
        }
    }
}

/// A small picture of `original` (turned the way the camera recorded it).
fn make_preview(original: &Path, out: &Path) -> Result<(), String> {
    use gtk::gdk_pixbuf::Pixbuf;
    let pixbuf = Pixbuf::from_file_at_scale(original, PREVIEW_SIZE, PREVIEW_SIZE, true).map_err(|e| e.to_string())?;
    let pixbuf = pixbuf.apply_embedded_orientation().unwrap_or(pixbuf);
    let _ = fs::create_dir_all(out.parent().unwrap());
    let tmp = out.with_extension("img.tmp");
    let saved = if pixbuf.has_alpha() { pixbuf.savev(&tmp, "png", &[]) } else { pixbuf.savev(&tmp, "jpeg", &[("quality", "85")]) };
    saved.map_err(|e| e.to_string())?;
    fs::rename(&tmp, out).map_err(|e| e.to_string())
}

/// Name, size and preview of one photo: from the cache, else by downloading
/// it (videos: only their details). `None` when cancelled.
fn preview(cli: &Cli, cancel: &Cancel, cache: &Path, photo: &Photo) -> Option<Preview> {
    let (picture, note) = (preview_file(cache, &photo.path), note_file(cache, &photo.path));
    if let Some((name, size, kind)) = read_note(&note) {
        let has_picture = picture.is_file();
        if has_picture || kind != "image" {
            return Some(Preview { name: Some(name), size: Some(size), picture: has_picture.then_some(picture), video: kind == "video" });
        }
    }
    if photo.video {
        return Some(match cli.info(&photo.path) {
            Ok(node) => {
                let (name, size) = (cli::node_name(&node), cli::node_size(&node));
                if let (Some(name), Some(size)) = (&name, size) {
                    write_note(&note, name, size, "video");
                }
                Preview { name, size, picture: None, video: true }
            }
            Err(_) => Preview { video: true, ..Preview::default() },
        });
    }
    let original = match ensure_original(cli, cancel, cache, &photo.path) {
        Ok(file) => file,
        Err(CliError::Cancelled) => return None,
        Err(_) if cancel.is_cancelled() => return None,
        Err(_) => return Some(Preview::default()),
    };
    let name = original.file_name().map(|n| n.to_string_lossy().into_owned());
    let size = fs::metadata(&original).ok().map(|m| m.len());
    let video = guess_video(&original);
    let made = !video && make_preview(&original, &picture).is_ok();
    if let (Some(name), Some(size)) = (&name, size) {
        write_note(&note, name, size, if video { "video" } else if made { "image" } else { "none" });
    }
    Some(Preview { name, size, picture: made.then_some(picture), video })
}

/// One photo in the grid.
#[derive(Clone)]
struct Tile {
    title: gtk::Label,
    info: gtk::Label,
    stack: gtk::Stack,
    picture: gtk::Picture,
    icon: gtk::Image,
}

impl Tile {
    fn set_text(&self, photo: &Photo) {
        self.title.set_text(&photo.title());
        self.title.set_tooltip_text(Some(&photo.title()));
        self.info.set_text(&photo.subtitle());
    }

    fn show(&self, preview: &Preview) {
        match &preview.picture {
            Some(file) => {
                self.picture.set_filename(Some(file));
                self.stack.set_visible_child_name("picture");
            }
            None => {
                self.icon.set_icon_name(Some(if preview.video { "video-x-generic" } else { "image-x-generic" }));
                self.icon.set_tooltip_text(Some(if preview.video { "Video: click to play it" } else { "No preview for this file" }));
                self.stack.set_visible_child_name("icon");
            }
        }
    }
}

/// The timeline grouped by the local day the photos were taken, newest first.
/// Photos without a capture time are left out of the days.
fn group_by_day(timeline: &[Photo]) -> Vec<(NaiveDate, Vec<Photo>)> {
    let mut days: Vec<(NaiveDate, Vec<Photo>)> = Vec::new();
    let mut sorted: Vec<&Photo> = timeline.iter().filter(|p| p.taken.is_some()).collect();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.taken));
    for photo in sorted {
        let day = photo.taken.unwrap().date_naive();
        match days.last_mut() {
            Some((d, list)) if *d == day => list.push(photo.clone()),
            _ => days.push((day, vec![photo.clone()])),
        }
    }
    days
}

#[derive(Clone)]
enum View {
    Root,
    Day(NaiveDate),
    Album(Album),
}

struct Inner {
    ctx: Rc<Ctx>,
    view: RefCell<View>,
    loaded: Cell<bool>,
    timeline: RefCell<Option<Vec<Photo>>>,
    albums: RefCell<Vec<Album>>,
    /// The photos shown now (a day or an album).
    shown: RefCell<Vec<Photo>>,
    /// Bumped whenever the list is rebuilt, so late answers are dropped.
    generation: Cell<u64>,
    /// Stops the preview readers of the previous view.
    stop_details: RefCell<Arc<AtomicBool>>,
    /// Their downloads in progress.
    cancels: RefCell<Vec<Cancel>>,
    widget: gtk::Box,
    stack: gtk::Stack,
    /// Albums and days.
    list: gtk::ListBox,
    /// The photos of a day or an album.
    grid: gtk::FlowBox,
    tiles: RefCell<Vec<Tile>>,
    back: gtk::Button,
    crumb: gtk::Label,
    download_all: gtk::Button,
    footer: gtk::Label,
    error: adw::StatusPage,
    sign_in: gtk::Button,
}

#[derive(Clone)]
pub struct Photos(Rc<Inner>);

impl Photos {
    pub fn new(ctx: &Rc<Ctx>) -> Photos {
        let back = common::icon_button("go-previous-symbolic", "Back");
        let crumb = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::Start).build();
        let download_all = common::icon_button("folder-download-symbolic", "Download these photos");
        let upload = common::icon_button("document-send-symbolic", "Upload photos");
        let refresh = common::icon_button("view-refresh-symbolic", "Refresh");
        let bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        bar.append(&back);
        bar.append(&crumb);
        bar.append(&download_all);
        bar.append(&upload);
        bar.append(&refresh);

        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .activate_on_single_click(true)
            .homogeneous(true)
            .min_children_per_line(2)
            .max_children_per_line(8)
            .column_spacing(12)
            .row_spacing(12)
            .valign(gtk::Align::Start)
            .visible(false)
            .build();
        let views = gtk::Box::new(gtk::Orientation::Vertical, 0);
        views.append(&list);
        views.append(&grid);
        let clamp = adw::Clamp::builder().maximum_size(1100).valign(gtk::Align::Start).child(&views).margin_top(6).margin_bottom(18).margin_start(12).margin_end(12).build();
        let scrolled = gtk::ScrolledWindow::builder().child(&clamp).vexpand(true).build();
        let empty = adw::StatusPage::builder()
            .icon_name("folder-pictures-symbolic")
            .title("No photos")
            .description("Photos you back up to Proton Drive appear here, by the day they were taken. Upload photos from the toolbar.")
            .build();
        let sign_in = gtk::Button::builder().label("Sign in with Proton").halign(gtk::Align::Center).css_classes(["suggested-action", "pill"]).build();
        let error = adw::StatusPage::builder().icon_name("dialog-error-symbolic").child(&sign_in).build();
        let loading = adw::StatusPage::builder()
            .title("Reading your photos…")
            .description("A large photo library takes a little while.")
            .child(&adw::Spinner::new())
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&scrolled, Some("list"));
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&error, Some("error"));
        let footer = gtk::Label::builder().xalign(0.0).css_classes(["pd-footer"]).build();

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&bar);
        widget.append(&stack);
        widget.append(&footer);

        let this = Photos(Rc::new(Inner {
            ctx: ctx.clone(),
            view: RefCell::new(View::Root),
            loaded: Cell::new(false),
            timeline: RefCell::new(None),
            albums: RefCell::new(Vec::new()),
            shown: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            stop_details: RefCell::new(Arc::new(AtomicBool::new(false))),
            cancels: RefCell::new(Vec::new()),
            widget,
            stack,
            list,
            grid,
            tiles: RefCell::new(Vec::new()),
            back,
            crumb,
            download_all,
            footer,
            error,
            sign_in,
        }));

        let p = this.clone();
        refresh.connect_clicked(move |_| {
            // read the timeline again, then show the same day or album
            p.0.timeline.replace(None);
            p.load();
        });
        let p = this.clone();
        this.0.back.connect_clicked(move |_| p.go(View::Root));
        let p = this.clone();
        upload.connect_clicked(move |_| p.upload());
        let p = this.clone();
        this.0.download_all.connect_clicked(move |_| {
            let photos = p.0.shown.borrow().clone();
            p.download(photos);
        });
        let p = this.clone();
        this.0.sign_in.connect_clicked(move |_| p.sign_in());
        let p = this.clone();
        this.0.grid.connect_child_activated(move |_, child| p.open(child.index() as usize));
        this
    }

    pub fn widget(&self) -> gtk::Box {
        self.0.widget.clone()
    }

    pub fn ensure_loaded(&self) {
        if !self.0.loaded.replace(true) {
            self.load();
        }
    }

    /// Stops the downloads for previews (the app is quitting).
    pub fn stop(&self) {
        self.0.stop_details.borrow().store(true, Ordering::Relaxed);
        for cancel in self.0.cancels.borrow_mut().drain(..) {
            cancel.cancel();
        }
    }

    /// Shows the photos of one day (`--page photos:YYYY-MM-DD`).
    pub fn open_day(&self, day: &str) {
        if let Ok(day) = NaiveDate::parse_from_str(day, "%Y-%m-%d") {
            self.0.loaded.set(true);
            self.go(View::Day(day));
        }
    }

    fn go(&self, view: View) {
        *self.0.view.borrow_mut() = view;
        self.load();
    }

    /// Shows the current view, reading what it needs from Drive.
    fn load(&self) {
        let inner = &self.0;
        let generation = inner.generation.get() + 1;
        inner.generation.set(generation);
        inner.stop_details.borrow().store(true, Ordering::Relaxed);
        for cancel in inner.cancels.borrow_mut().drain(..) {
            cancel.cancel();
        }
        let view = inner.view.borrow().clone();
        inner.back.set_sensitive(!matches!(view, View::Root));
        inner.download_all.set_visible(!matches!(view, View::Root));
        inner.crumb.set_text(&match &view {
            View::Root => "Photos".to_string(),
            View::Day(day) => format!("Photos › {}", day_label(*day)),
            View::Album(album) => format!("Photos › {}", album.name),
        });
        inner.footer.set_text("");
        inner.stack.set_visible_child_name("loading");

        let cached = inner.timeline.borrow().clone();
        let cli = inner.ctx.cli();
        let this = self.clone();
        match view {
            View::Album(album) => {
                let path = album.path.clone();
                run_bg(
                    move || cli?.album_photos(&path),
                    move |result: Result<Vec<Value>, CliError>| {
                        if this.0.generation.get() != generation {
                            return;
                        }
                        match result {
                            Ok(nodes) => {
                                let photos: Vec<Photo> = nodes.iter().filter_map(Photo::from_node).collect();
                                this.show_photos(photos, generation);
                            }
                            Err(err) => this.show_error(&err),
                        }
                    },
                );
            }
            View::Root | View::Day(_) => {
                let need_albums = matches!(view, View::Root);
                run_bg(
                    move || {
                        let cli = cli?;
                        let timeline = match cached {
                            Some(t) => t,
                            None => cli.photo_timeline()?.iter().filter_map(Photo::from_node).collect(),
                        };
                        let albums = if need_albums { Some(cli.album_list()?) } else { None };
                        Ok((timeline, albums))
                    },
                    move |result: Result<(Vec<Photo>, Option<Vec<Value>>), CliError>| {
                        if this.0.generation.get() != generation {
                            return;
                        }
                        let (timeline, albums) = match result {
                            Ok(found) => found,
                            Err(err) => return this.show_error(&err),
                        };
                        if let Some(albums) = albums {
                            *this.0.albums.borrow_mut() = albums
                                .iter()
                                .filter_map(|a| {
                                    let path = cli::album_path(a)?;
                                    let name = cli::node_name(a).unwrap_or_else(|| "Album".to_string());
                                    let count = a.get("photoCount").or_else(|| a.get("album")?.get("photoCount")).and_then(Value::as_u64);
                                    Some(Album { path, name, count })
                                })
                                .collect();
                        }
                        this.0.timeline.replace(Some(timeline.clone()));
                        match this.0.view.borrow().clone() {
                            View::Day(day) => {
                                let photos = group_by_day(&timeline).into_iter().find(|(d, _)| *d == day).map(|(_, p)| p).unwrap_or_default();
                                this.show_photos(photos, generation);
                            }
                            _ => this.show_root(&timeline),
                        }
                    },
                );
            }
        }
    }

    fn show_error(&self, err: &CliError) {
        let inner = &self.0;
        let signed_out = *err == CliError::NotLoggedIn;
        if signed_out {
            self.sign_in();
        }
        inner.error.set_title(if signed_out { "Sign in required" } else { "Could not read your photos" });
        inner.error.set_description(Some(&glib::markup_escape_text(&if signed_out {
            "Sign in to see your photos.".to_string()
        } else {
            util::truncate(&err.to_string(), 500)
        })));
        inner.sign_in.set_visible(signed_out);
        inner.stack.set_visible_child_name("error");
    }

    fn clear(&self) {
        self.0.list.remove_all();
        self.0.grid.remove_all();
        self.0.tiles.borrow_mut().clear();
        self.0.shown.borrow_mut().clear();
    }

    /// Albums first, then one row per day, newest first.
    fn show_root(&self, timeline: &[Photo]) {
        let inner = &self.0;
        self.clear();
        let albums = inner.albums.borrow().clone();
        let days = group_by_day(timeline);
        inner.list.set_visible(true);
        inner.grid.set_visible(false);
        let cache = cache_dir();
        if albums.is_empty() && days.is_empty() {
            inner.footer.set_text("0 items");
            inner.stack.set_visible_child_name("empty");
            return;
        }
        for album in &albums {
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&album.name))
                .subtitle(album.count.map(|n| count_text(n as usize, "photo", "photos")).unwrap_or_else(|| "Album".to_string()))
                .activatable(true)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("folder-pictures"));
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let (this, album) = (self.clone(), album.clone());
            row.connect_activated(move |_| this.go(View::Album(album.clone())));
            inner.list.append(&row);
        }
        for (day, photos) in &days {
            let latest = photos.first().and_then(|p| p.taken).map(|t| t.format("%H:%M").to_string()).unwrap_or_default();
            let row = adw::ActionRow::builder()
                .title(day_label(*day))
                .subtitle(format!("{} · latest {latest}", count_text(photos.len(), "photo", "photos")))
                .activatable(true)
                .build();
            // the day's newest photo, if it was previewed before
            match photos.first().map(|p| preview_file(&cache, &p.path)).filter(|f| f.is_file()) {
                Some(file) => {
                    let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Cover).can_shrink(true).css_classes(["pd-day-thumb"]).build();
                    picture.set_filename(Some(&file));
                    let frame = gtk::Box::builder().width_request(40).height_request(40).valign(gtk::Align::Center).overflow(gtk::Overflow::Hidden).css_classes(["pd-day-thumb"]).build();
                    picture.set_hexpand(true);
                    frame.append(&picture);
                    row.add_prefix(&frame);
                }
                None => row.add_prefix(&gtk::Image::from_icon_name("image-x-generic")),
            }
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let (this, day) = (self.clone(), *day);
            row.connect_activated(move |_| this.go(View::Day(day)));
            inner.list.append(&row);
        }
        let items = albums.len() + days.len();
        inner.footer.set_text(&format!("{} · {}", count_text(items, "item", "items"), count_text(timeline.len(), "photo", "photos")));
        inner.stack.set_visible_child_name("list");
    }

    /// The photos as a grid of previews, filled in as they are read.
    fn show_photos(&self, photos: Vec<Photo>, generation: u64) {
        let inner = &self.0;
        self.clear();
        inner.list.set_visible(false);
        inner.grid.set_visible(true);
        if photos.is_empty() {
            inner.footer.set_text("0 photos");
            inner.stack.set_visible_child_name("empty");
            return;
        }
        let cache = cache_dir();
        for photo in &photos {
            let tile = self.tile(photo);
            // a photo looked at before shows at once
            let note = read_note(&note_file(&cache, &photo.path));
            match note {
                Some((_, _, kind)) if kind != "image" || preview_file(&cache, &photo.path).is_file() => {
                    let file = preview_file(&cache, &photo.path);
                    tile.show(&Preview { picture: file.is_file().then_some(file), video: kind == "video", ..Preview::default() });
                }
                _ if photo.video => tile.show(&Preview { video: true, ..Preview::default() }),
                _ => {}
            }
            inner.tiles.borrow_mut().push(tile);
        }
        *inner.shown.borrow_mut() = photos.clone();
        inner.footer.set_text(&count_text(photos.len(), "photo", "photos"));
        inner.stack.set_visible_child_name("list");
        self.read_previews(photos, generation);
    }

    /// A grid cell: the preview (a spinner until it is ready), a download
    /// button over it, and the name and date below.
    fn tile(&self, photo: &Photo) -> Tile {
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Cover).can_shrink(true).hexpand(true).vexpand(true).build();
        let icon = gtk::Image::builder().icon_name("image-x-generic").pixel_size(64).css_classes(["dim-label"]).build();
        let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
        stack.add_named(&adw::Spinner::builder().width_request(32).height_request(32).halign(gtk::Align::Center).valign(gtk::Align::Center).build(), Some("wait"));
        stack.add_named(&picture, Some("picture"));
        stack.add_named(&icon, Some("icon"));
        stack.set_visible_child_name("wait");
        let frame = gtk::Overlay::builder().child(&stack).width_request(168).height_request(168).overflow(gtk::Overflow::Hidden).css_classes(["pd-photo-frame"]).build();
        let download = gtk::Button::builder()
            .icon_name("folder-download-symbolic")
            .tooltip_text("Download")
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(6)
            .margin_end(6)
            .css_classes(["osd", "circular", "pd-photo-download"])
            .build();
        frame.add_overlay(&download);
        let title = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::Middle).max_width_chars(20).css_classes(["pd-photo-name"]).build();
        let info = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(20).css_classes(["dim-label", "caption"]).build();
        let cell = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).tooltip_text("Click to open").build();
        cell.append(&frame);
        cell.append(&title);
        cell.append(&info);
        self.0.grid.append(&cell);
        let (this, path) = (self.clone(), photo.path.clone());
        download.connect_clicked(move |_| {
            // the name may have arrived since the tile was made
            let photo = this.0.shown.borrow().iter().find(|p| p.path == path).cloned();
            if let Some(photo) = photo {
                this.download(vec![photo]);
            }
        });
        let tile = Tile { title, info, stack, picture, icon };
        tile.set_text(photo);
        tile
    }

    /// Reads each photo's name, size and preview, a few at a time, newest
    /// first, and fills the grid in.
    fn read_previews(&self, photos: Vec<Photo>, generation: u64) {
        let Ok(cli) = self.0.ctx.cli() else { return };
        let stop = Arc::new(AtomicBool::new(false));
        *self.0.stop_details.borrow_mut() = stop.clone();
        let queue: Arc<Mutex<VecDeque<(usize, Photo)>>> = Arc::new(Mutex::new(photos.into_iter().enumerate().collect()));
        let (tx, rx) = async_channel::unbounded::<(usize, Preview)>();
        let cache = cache_dir();
        trim_originals(&cache.join("originals"), ORIGINALS_CACHE_BYTES);
        for _ in 0..PREVIEW_WORKERS.min(queue.lock().unwrap().len()) {
            let cancel = Cancel::new();
            self.0.cancels.borrow_mut().push(cancel.clone());
            let (cli, queue, tx, stop, cache) = (Cli::new(cli.binary.clone()), queue.clone(), tx.clone(), stop.clone(), cache.clone());
            std::thread::spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let Some((index, photo)) = queue.lock().unwrap().pop_front() else { return };
                let Some(found) = preview(&cli, &cancel, &cache, &photo) else { return };
                if tx.send_blocking((index, found)).is_err() {
                    return;
                }
            });
        }
        drop(tx);
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Ok((index, found)) = rx.recv().await {
                if this.0.generation.get() != generation {
                    break;
                }
                let mut shown = this.0.shown.borrow_mut();
                let Some(photo) = shown.get_mut(index) else { continue };
                photo.name = found.name.clone().or(photo.name.take());
                photo.size = found.size.or(photo.size);
                photo.video |= found.video;
                if let Some(tile) = this.0.tiles.borrow().get(index) {
                    tile.set_text(photo);
                    tile.show(&found);
                }
            }
        });
    }

    /// Opens a photo in the image viewer (or a video in the player), from the
    /// cache, downloading it first if needed.
    fn open(&self, index: usize) {
        let Some(photo) = self.0.shown.borrow().get(index).cloned() else { return };
        let cache = cache_dir();
        if let Some(file) = original_in(&cache.join("originals").join(cache_key(&photo.path))) {
            common::open_path(&file);
            return;
        }
        self.0.ctx.toast(&format!("Opening {}…", photo.title()));
        let cli = self.0.ctx.cli();
        let this = self.clone();
        run_bg(
            move || ensure_original(&cli?, &Cancel::new(), &cache, &photo.path),
            move |result: Result<PathBuf, CliError>| match result {
                Ok(file) => common::open_path(&file),
                Err(err) => this.0.ctx.toast(&util::truncate(&err.to_string(), 200)),
            },
        );
    }

    /// Downloads photos into the download folder (`photo download -c rename`,
    /// so nothing already there is replaced).
    fn download(&self, photos: Vec<Photo>) {
        if photos.is_empty() {
            return;
        }
        let folder = paths::expand_tilde(&self.0.ctx.config.borrow().download_folder);
        if let Err(e) = std::fs::create_dir_all(&folder) {
            self.0.ctx.toast(&format!("Cannot use {}: {e}", folder.display()));
            return;
        }
        let count = photos.len();
        let label = if count == 1 { photos[0].title() } else { count_text(count, "photo", "photos") };
        self.0.ctx.toast(&format!("Downloading {label}…"));
        let cli = self.0.ctx.cli();
        let this = self.clone();
        let done = format!("Saved to {}", paths::display_path(&folder));
        let paths: Vec<String> = photos.into_iter().map(|p| p.path).collect();
        run_bg(
            move || {
                let cli = cli?;
                for batch in paths.chunks(DOWNLOAD_BATCH) {
                    let mut args: Vec<OsString> = vec!["photo".into(), "download".into(), "-c".into(), "rename".into()];
                    args.extend(batch.iter().map(OsString::from));
                    args.push(folder.clone().into_os_string());
                    let report = cli.transfer(&args, &Cancel::new(), None, &mut |_| {})?;
                    if let Some(err) = report.error() {
                        return Err(err);
                    }
                }
                Ok(())
            },
            move |result: Result<(), CliError>| match result {
                Ok(()) => this.0.ctx.toast(&done),
                Err(err) => this.0.ctx.toast(&util::truncate(&err.to_string(), 200)),
            },
        );
    }

    /// Uploads picked files to My Photos (`photo upload -c skip`: a photo
    /// that is already there is not uploaded again).
    fn upload(&self) {
        let this = self.clone();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Photos and videos"));
        filter.add_mime_type("image/*");
        filter.add_mime_type("video/*");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        gtk::FileDialog::builder().title("Upload to Proton Drive Photos").filters(&filters).build().open_multiple(
            Some(&self.0.ctx.window),
            gio::Cancellable::NONE,
            move |result| {
                let Ok(files) = result else { return };
                let local: Vec<OsString> = (0..files.n_items())
                    .filter_map(|i| files.item(i).and_downcast::<gio::File>()?.path())
                    .map(|p| p.into_os_string())
                    .collect();
                if local.is_empty() {
                    return;
                }
                let count = local.len();
                this.0.ctx.toast(&format!("Uploading {}…", count_text(count, "photo", "photos")));
                let mut args: Vec<OsString> = vec!["photo".into(), "upload".into(), "-c".into(), "skip".into()];
                args.extend(local);
                let cli = this.0.ctx.cli();
                let p = this.clone();
                run_bg(
                    move || {
                        let report = cli?.transfer(&args, &Cancel::new(), None, &mut |_| {})?;
                        report.error().map_or(Ok(()), Err)
                    },
                    move |result: Result<(), CliError>| {
                        match result {
                            Ok(()) => p.0.ctx.toast("Upload finished"),
                            Err(err) => p.0.ctx.toast(&util::truncate(&err.to_string(), 200)),
                        }
                        p.0.timeline.replace(None);
                        p.load();
                    },
                );
            },
        );
    }

    /// Shows the sign-in screen.
    fn sign_in(&self) {
        self.0.loaded.set(false);
        self.0.timeline.replace(None);
        self.0.ctx.set_auth(Auth::SignedOut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_local_and_newest_first() {
        let nodes = serde_json::json!([
            {"nodeUid": "a", "captureTime": "2026-12-04T22:03:03.000Z"},
            {"nodeUid": "b", "captureTime": "2026-12-01T10:00:00.000Z"},
            {"nodeUid": "c", "captureTime": "2026-12-04T08:00:00.000Z"},
            {"nodeUid": "d"}
        ]);
        let photos: Vec<Photo> = nodes.as_array().unwrap().iter().filter_map(Photo::from_node).collect();
        assert_eq!(photos.len(), 4);
        let days = group_by_day(&photos);
        let total: usize = days.iter().map(|(_, p)| p.len()).sum();
        assert_eq!(total, 3, "a photo without a capture time is in no day");
        assert!(days.windows(2).all(|w| w[0].0 > w[1].0));
        for (day, list) in &days {
            assert!(list.iter().all(|p| p.taken.unwrap().date_naive() == *day));
            assert!(list.windows(2).all(|w| w[0].taken >= w[1].taken));
        }
        assert_eq!(photos[0].path, "/photos/a");
        assert!(photos[0].title().starts_with("Photo "));
    }

    #[test]
    fn videos_and_cache_names() {
        assert!(is_video(&serde_json::json!({"nodeUid": "a", "tags": [2]})));
        assert!(is_video(&serde_json::json!({"uid": "a", "mediaType": "video/mp4"})));
        assert!(!is_video(&serde_json::json!({"nodeUid": "a", "tags": [4], "mediaType": "image/jpeg"})));
        assert_eq!(cache_key("/photos/Ab-_=~x/y z"), "Ab-_=~x_y_z");
        assert!(guess_video(Path::new("/x/VID_1.MP4")) && !guess_video(Path::new("/x/IMG_1.jpg")));
    }

    #[test]
    fn notes_and_cache_trimming() {
        let dir = std::env::temp_dir().join(format!("pds-photos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let note = dir.join("previews/a.txt");
        write_note(&note, "IMG 1.jpg", 1234, "image");
        assert_eq!(read_note(&note), Some(("IMG 1.jpg".to_string(), 1234, "image".to_string())));
        assert_eq!(read_note(&dir.join("previews/missing.txt")), None);

        let originals = dir.join("originals");
        for (name, age) in [("old", 300), ("mid", 200), ("new", 100)] {
            fs::create_dir_all(originals.join(name)).unwrap();
            fs::write(originals.join(name).join("photo.jpg"), vec![0u8; 1000]).unwrap();
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            fs::File::open(originals.join(name)).unwrap().set_modified(when).unwrap();
        }
        let mine = format!(".download-{}-0", std::process::id());
        fs::create_dir_all(originals.join(&mine)).unwrap();
        fs::create_dir_all(originals.join(".download-999999999-0")).unwrap();
        trim_originals(&originals, 2000);
        assert!(!originals.join("old").exists(), "least recently used goes first");
        assert!(originals.join("mid").exists() && originals.join("new").exists());
        assert!(originals.join(&mine).exists(), "a download in progress is left alone");
        assert!(!originals.join(".download-999999999-0").exists(), "one left by a window that quit is removed");
        assert_eq!(original_in(&originals.join("new")), Some(originals.join("new/photo.jpg")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn counts() {
        assert_eq!(count_text(1, "photo", "photos"), "1 photo");
        assert_eq!(count_text(15716, "photo", "photos"), "15716 photos");
        assert_eq!(day_label(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap()), "Dec 04, 2026");
    }
}
