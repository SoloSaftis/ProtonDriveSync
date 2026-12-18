//! Activity (what the sync is doing and the files it synced, laid out like
//! Proton Drive's Windows app), My computer (the synced folders and the
//! recent runs) and the sync status line in the sidebar.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use pds_core::engine::{self, Progress};
use pds_core::history::{self, Entry};
use pds_core::status::{self, RunFacts, State};
use pds_core::verdict::Verdict;
use pds_core::{events, paths, recent, util};

use crate::common::{self, Ctx};
use crate::tray::TrayHandle;
use crate::{actions, held, icons, pair_dialog};

thread_local! {
    /// Set by anything that changed what the pages show.
    static REFRESH: Cell<bool> = const { Cell::new(false) };
}

/// Said when syncing has been paused.
pub const PAUSED_TEXT: &str = "Syncing is paused. Click Resume sync to sync again.";

/// Shown while Dolphin windows opened before an update of the emblem plugin are open.
pub const DOLPHIN_NOTICE: &str = "Dolphin windows that were open while Proton Drive was updated still use the \
     older emblems, so their green marks can be wrong. Close every Dolphin window and open Dolphin again.";

/// Shown while a Dolphin window runs without the emblem plugin.
pub const NO_PLUGIN_NOTICE: &str = "A Dolphin window was started without the sync emblem plugin, so it shows no \
     sync marks. If you just installed Proton Drive Sync, log out and in again. If it stays, another Dolphin \
     add-on sets Dolphin's plugin folder: run the installer again (it adds this app's folder there), then \
     close every Dolphin window and open Dolphin again.";

/// Shown while the events helper is found signed out.
pub const EVENTS_NOTICE: &str = "Proton Drive does not tell this computer what changed, so every sync \
     looks through many more Drive folders and takes longer. Sign the events helper in again to fix it.";

/// Files listed on the Activity page (the newest of `recent.json`).
const RECENT_SHOWN: usize = 200;

/// Whether the synced folders' state is also shown in the file manager.
static IN_FILE_MANAGER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turns showing the folders' state in the file manager on or off (off for
/// the screenshots of made-up data). Call it before the pages are made.
pub fn show_in_file_manager(on: bool) {
    IN_FILE_MANAGER.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Makes the pages update at once instead of at their next tick.
pub fn request_refresh() {
    REFRESH.with(|r| r.set(true));
}

#[derive(Debug, Clone, PartialEq, Default)]
struct PairView {
    id: String,
    local: std::path::PathBuf,
    remote: String,
    enabled: bool,
    status: Option<String>,
    last_success: Option<i64>,
}

/// After this many seconds without an answer to "what changed?", the window
/// says it is waiting for Drive (the question takes a few seconds, unless
/// Drive tells the CLI to slow down: then the CLI waits, for minutes).
const SLOW_ANSWER_SECS: i64 = 30;

/// Everything the pages show; widgets are rebuilt only when this changes.
#[derive(Debug, Clone, PartialEq, Default)]
struct Snapshot {
    running: bool,
    paused: bool,
    progress: Option<Progress>,
    /// Drive was asked what changed and has not answered for a while.
    slow_answer: bool,
    /// The events helper is used and was last found signed out.
    events_signed_out: bool,
    pairs: Vec<PairView>,
    history: Vec<Entry>,
    /// When `recent.json` last changed.
    recent_changed: Option<i128>,
    /// The answer to "is everything synced?", worked out in the background.
    verdict: Option<Verdict>,
    /// Dolphin windows still showing an older emblem plugin's marks.
    old_dolphins: usize,
    plain_dolphins: usize,
    /// Files that are here and no longer on Drive, and wait for the
    /// person's decision.
    held: Vec<held::HeldView>,
}

impl Snapshot {
    fn read(ctx: &Ctx) -> Snapshot {
        let state_dir = paths::state_dir();
        let config = pds_core::config::Config::load();
        *ctx.config.borrow_mut() = config.clone();
        let running = engine::is_running(&state_dir);
        let mut history = history::load(&state_dir);
        history.reverse();
        history.truncate(6);
        let progress = if running { Progress::load(&state_dir) } else { None };
        let slow_answer = progress.as_ref().is_some_and(|p| asking_drive(p) && util::now_secs() - p.updated > SLOW_ANSWER_SECS);
        Snapshot {
            running,
            paused: config.paused,
            progress,
            slow_answer,
            events_signed_out: !config.events_path.is_empty() && events::signed_out(&state_dir),
            pairs: config
                .pairs
                .iter()
                .map(|pair| {
                    let dir = pair.state_dir();
                    PairView {
                        id: pair.id.clone(),
                        local: pair.local_path(),
                        remote: pair.remote.clone(),
                        enabled: pair.enabled,
                        status: util::read_trimmed(&dir.join("status")),
                        last_success: util::mtime_secs(&dir.join("last-success")),
                    }
                })
                .collect(),
            history,
            recent_changed: util::mtime_nanos(&state_dir.join("recent.json")),
            verdict: None,
            old_dolphins: 0,
            plain_dolphins: 0,
            held: held::read(&config),
        }
    }

    /// The last run was asked to stop before it finished (not a failure).
    fn last_stopped(&self) -> bool {
        self.history.first().is_some_and(|last| last.stopped)
    }

    /// (`synced` | `syncing` | `failed` | `paused`, headline): the state for
    /// the icons and the answer to "is everything synced?" as the headline.
    /// The state follows the rule every synced folder's entry in the file
    /// manager follows too (`status::whole_state`), so they show the same.
    fn overall(&self) -> (&'static str, String) {
        let (state, headline) = self.run_state();
        let Some(verdict) = &self.verdict else { return (state.as_str(), headline.to_string()) };
        if self.paused && self.running {
            return (state.as_str(), headline.to_string()); // Pausing…
        }
        let state = match state {
            State::Paused => State::Paused, // (also when no folder is synced)
            _ => status::whole_state(&self.run_facts(), Some(&verdict.content())),
        };
        (state.as_str(), verdict.headline.clone())
    }

    /// What the runs say about the synced folders together: the folder
    /// furthest from done speaks for all.
    fn run_facts(&self) -> RunFacts {
        let enabled = || self.pairs.iter().filter(|p| p.enabled);
        let any = |status: State| enabled().any(|p| p.status.as_deref() == Some(status.as_str()));
        let status = [State::Paused, State::Failed, State::Syncing]
            .into_iter()
            .find(|&status| any(status))
            .or_else(|| enabled().all(|p| p.status.as_deref() == Some("synced")).then_some(State::Synced));
        RunFacts { paused: self.paused, running: self.running, status, stopped: self.last_stopped() }
    }

    /// What the runs say, before the verdict is known.
    fn run_state(&self) -> (State, &'static str) {
        let run = self.run_facts();
        if !run.paused && !run.running && !self.pairs.iter().any(|p| p.enabled) {
            return (State::Paused, "No folder is synced");
        }
        let headline = match (run.paused, run.running, run.status) {
            (true, true, _) => "Pausing…",
            (true, false, _) => "Paused",
            (false, true, _) => "Syncing",
            // resumed; the run has not reached these folders yet
            (_, _, Some(State::Paused)) => "Starting…",
            (_, _, Some(State::Failed)) => "Sync failed",
            // left as syncing by a run that ended early: stopped on request, or killed
            (_, _, Some(State::Syncing)) if run.stopped => "Stopped; the next sync goes on from there",
            (_, _, Some(State::Syncing)) => "Sync failed",
            (_, _, Some(State::Synced)) => "Synced",
            (_, _, None) => "Waiting for the first sync",
        };
        (status::run_shown(&run), headline)
    }

    fn detail(&self) -> String {
        let Some(verdict) = &self.verdict else { return self.run_detail() };
        let mut text = verdict.detail.clone();
        if let Some(secs) = verdict.last_complete {
            text.push_str(&format!(" Last complete sync {}.", common::ago(secs)));
        }
        if self.running {
            text.push('\n');
            text.push_str(&self.run_detail());
        }
        text
    }

    /// What the run is doing now, or how the last one went.
    fn run_detail(&self) -> String {
        if self.paused && !self.running {
            return "Your files are not being synced. Click Resume sync to sync again.".to_string();
        }
        if let Some(progress) = &self.progress {
            let what = match progress.phase.as_str() {
                "verify" => "Checking",
                "download" => "Downloading",
                "upload" => "Uploading",
                _ => "Working on",
            };
            if asking_drive(progress) {
                return if self.slow_answer {
                    "Waiting for Proton Drive to answer; this can take minutes when Drive asks programs to slow down".to_string()
                } else {
                    "Asking Proton Drive what is new".to_string()
                };
            }
            if progress.phase == "check" {
                return format!("Comparing {} with Drive ({})", progress.item, progress.detail);
            }
            if progress.phase == "download" && progress.detail.is_empty() {
                // the CLI goes through the Drive folder first and says nothing until it fetches something
                return format!("Looking through {} on Proton Drive for new files", progress.item);
            }
            return if progress.detail.is_empty() {
                format!("{what} {}", progress.item)
            } else {
                format!("{what} {}: {}", progress.item, progress.detail)
            };
        }
        if self.running {
            return "Working…".to_string();
        }
        match self.history.first() {
            Some(last) => format!("Last sync {} · {}", common::ago(last.finished), last.summary()),
            None => "No sync has finished yet".to_string(),
        }
    }

    /// The short line in the sidebar, e.g. `Synced (2 minutes ago)`.
    fn side_text(&self) -> String {
        let (state, headline) = self.overall();
        match (&self.verdict, self.history.first()) {
            (Some(v), _) if v.synced => match v.last_complete {
                Some(secs) => format!("Synced ({})", common::ago(secs)),
                None => "Synced".to_string(),
            },
            (None, Some(last)) if state == "synced" && last.ok => format!("Synced ({})", common::ago(last.finished)),
            _ => headline,
        }
    }
}

/// The run is asking Drive what changed since the last sync.
fn asking_drive(progress: &Progress) -> bool {
    progress.phase == "check" && progress.detail == engine::LOOKING_FOR_CHANGES
}

/// `held`: how many files of the pair wait for the person's decision.
fn pair_subtitle(pair: &PairView, running: bool, paused: bool, stopped: bool, held: u64) -> String {
    let state = match pair.status.as_deref() {
        _ if !pair.enabled => "not synced (turned off)".to_string(),
        _ if paused && !running => "syncing paused".to_string(),
        Some("synced") if held == 1 => "1 file waits for your decision".to_string(),
        Some("synced") if held > 1 => format!("{held} files wait for your decision"),
        Some("synced") => "up to date".to_string(),
        Some("syncing") if running => "syncing".to_string(),
        Some("syncing") if stopped => "stopped; the next sync goes on from there".to_string(),
        Some("syncing") => "interrupted".to_string(),
        Some("failed") => "last sync failed".to_string(),
        Some("paused") => "syncing paused".to_string(),
        _ => "not synced yet".to_string(),
    };
    let last = match pair.last_success {
        Some(secs) => format!("last completed {}", common::local_time(secs)),
        None => "never completed".to_string(),
    };
    format!("↔ {} · {state} · {last}", pair.remote)
}

/// Column widths shared by the header and the rows of the file list.
struct Columns {
    folder: gtk::SizeGroup,
    size: gtk::SizeGroup,
    time: gtk::SizeGroup,
}

fn column_label(text: &str, group: &gtk::SizeGroup, width: i32) -> gtk::Label {
    let label = gtk::Label::builder().label(text).xalign(0.0).width_request(width).max_width_chars(16).ellipsize(gtk::pango::EllipsizeMode::End).build();
    group.add_widget(&label);
    label
}

/// The picture and the words for what a sync did with `item`.
fn what_happened(item: &recent::Item) -> (&'static str, String) {
    let here_or_there = |here: &str, there: &str| if item.uploaded { there.to_string() } else { here.to_string() };
    match item.action {
        recent::Action::Copied => (
            if item.uploaded { icons::UPLOADED_ICON } else { icons::DOWNLOADED_ICON },
            here_or_there("Downloaded from Proton Drive", "Uploaded to Proton Drive"),
        ),
        recent::Action::Renamed => {
            let was = item.was.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            (icons::RENAMED_ICON, format!("{} (was: {was})", here_or_there("Renamed here, as on Proton Drive", "Renamed on Proton Drive, as here")))
        }
        recent::Action::Moved => {
            let from = item.was.parent().map(paths::display_path).unwrap_or_default();
            (icons::RENAMED_ICON, format!("{} (from: {from})", here_or_there("Moved here, as on Proton Drive", "Moved on Proton Drive, as here")))
        }
        recent::Action::Trashed => (
            icons::TRASHED_ICON,
            here_or_there("Moved to the trash here: it is no longer on Proton Drive", "Moved to Proton Drive’s trash: it was deleted here"),
        ),
    }
}

/// One synced file: what happened, done mark, type icon, name | folder | size | when.
fn file_row(item: &recent::Item, columns: &Columns) -> gtk::ListBoxRow {
    let line = gtk::Box::builder().spacing(8).margin_top(7).margin_bottom(7).margin_start(10).margin_end(10).build();
    let exists = item.path.exists();
    let (what_icon, what) = what_happened(item);
    let direction = gtk::Image::builder().icon_name(what_icon).tooltip_text(&what).css_classes(["dim-label"]).build();
    let done = gtk::Image::builder().icon_name(icons::CHECK_ICON).tooltip_text("Synced").css_classes(["pd-ok"]).build();
    let icon = if item.path.is_dir() {
        gtk::Image::builder().icon_name(icons::FOLDER_ICON).pixel_size(20).build()
    } else {
        gtk::Image::builder().gicon(&common::file_icon(&item.name())).pixel_size(20).build()
    };
    let place = match item.action {
        recent::Action::Copied if exists => paths::display_path(&item.path),
        recent::Action::Trashed => format!("{}\n{what}", paths::display_path(&item.path)),
        recent::Action::Copied => format!("{} (no longer here)", paths::display_path(&item.path)),
        _ if exists => format!("{}\n{what}", paths::display_path(&item.path)),
        _ => format!("{} (no longer here)\n{what}", paths::display_path(&item.path)),
    };
    // beside the name, in a few words: what it was called, where it came from, or where it went
    let aside = match item.action {
        recent::Action::Copied => String::new(),
        recent::Action::Renamed => format!("was {}", item.was.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()),
        recent::Action::Moved => {
            let from = item.was.parent().and_then(|dir| dir.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            format!("moved from {from}")
        }
        recent::Action::Trashed => if item.uploaded { "to Drive’s trash" } else { "moved to the trash" }.to_string(),
    };
    let name = gtk::Label::builder().xalign(0.0).hexpand(true).tooltip_text(&place).build();
    if aside.is_empty() {
        name.set_label(&item.name());
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    } else {
        // (one label, cut at its end: the name is what stays when there is little room)
        name.set_markup(&format!(
            "{}   <span size=\"small\" alpha=\"60%\">{}</span>",
            gtk::glib::markup_escape_text(&item.name()),
            gtk::glib::markup_escape_text(&aside)
        ));
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    }
    if !exists {
        name.add_css_class("dim-label");
    }
    let parent = item.path.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let folder_name = parent.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| paths::display_path(&parent));
    let folder_label = gtk::Label::builder()
        .label(&folder_name)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(16)
        .css_classes(["pd-folder-link"])
        .build();
    let folder = gtk::Button::builder()
        .child(&folder_label)
        .tooltip_text(format!("Open {}", paths::display_path(&parent)))
        .css_classes(["flat", "pd-folder-button"])
        .width_request(150)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .build();
    columns.folder.add_widget(&folder);
    folder.connect_clicked(move |_| common::open_path(&parent));
    // (a folder, and what went to the trash, has no size to show)
    let size_text = if item.action != recent::Action::Copied && item.size == 0 { String::new() } else { util::format_size(Some(item.size)) };
    let size = column_label(&size_text, &columns.size, 80);
    let when = column_label(&common::ago(item.time), &columns.time, 120);
    when.set_tooltip_text(Some(&common::local_time(item.time)));
    for widget in [direction.upcast_ref::<gtk::Widget>(), done.upcast_ref(), icon.upcast_ref(), name.upcast_ref(), folder.upcast_ref(), size.upcast_ref(), when.upcast_ref()] {
        line.append(widget);
    }
    gtk::ListBoxRow::builder().child(&line).activatable(exists).build()
}

struct Inner {
    ctx: Rc<Ctx>,
    // Activity
    activity: gtk::Box,
    status_title: gtk::Label,
    status_detail: gtk::Label,
    status_icon: gtk::Image,
    progress: gtk::ProgressBar,
    sync_now: gtk::Button,
    pause: gtk::Button,
    problems: gtk::Box,
    problems_text: gtk::Label,
    held_notice: Rc<held::Notice>,
    gone_notice: Rc<held::Notice>,
    dolphin_notice: gtk::Box,
    no_plugin_notice: gtk::Box,
    events_notice: gtk::Box,
    files: gtk::ListBox,
    files_stack: gtk::Stack,
    columns: Columns,
    shown_files: RefCell<Vec<recent::Item>>,
    // My computer
    computer: gtk::ScrolledWindow,
    pairs_group: adw::PreferencesGroup,
    history_group: adw::PreferencesGroup,
    rows: RefCell<Vec<(adw::PreferencesGroup, adw::ActionRow)>>,
    // sidebar
    side: gtk::Button,
    side_icon: gtk::Image,
    side_label: gtk::Label,
    shown: RefCell<Option<Snapshot>>,
    tray: RefCell<Option<TrayHandle>>,
    // the verdict, worked out off the GUI thread
    verdict: RefCell<Option<Verdict>>,
    old_dolphins: Cell<usize>,
    plain_dolphins: Cell<usize>,
    checking: Cell<bool>,
    checked: Cell<Option<std::time::Instant>>,
}

#[derive(Clone)]
pub struct SyncPage(Rc<Inner>);

impl SyncPage {
    pub fn new(ctx: &Rc<Ctx>) -> SyncPage {
        // --- Activity: status and buttons
        let status_icon = gtk::Image::builder().pixel_size(16).valign(gtk::Align::Center).build();
        let status_title = gtk::Label::builder().xalign(0.0).css_classes(["pd-activity-state"]).build();
        let title_line = gtk::Box::builder().spacing(6).build();
        title_line.append(&status_icon);
        title_line.append(&status_title);
        let page_title = gtk::Label::builder().label("Activity").xalign(0.0).css_classes(["pd-activity-title"]).build();
        let status_detail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .lines(4)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["pd-activity-detail"])
            .build();
        let status_text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).hexpand(true).build();
        status_text.append(&page_title);
        status_text.append(&title_line);
        status_text.append(&status_detail);
        let sync_now = gtk::Button::builder().label("Sync now").valign(gtk::Align::Start).css_classes(["flat"]).build();
        let pause = gtk::Button::builder().label("Pause sync").valign(gtk::Align::Start).css_classes(["pd-pause"]).build();
        let header = gtk::Box::builder().spacing(8).build();
        header.append(&status_text);
        header.append(&sync_now);
        header.append(&pause);
        let progress = gtk::ProgressBar::builder().visible(false).css_classes(["pd-progress"]).build();

        let problems_text = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build();
        let problems = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).visible(false).css_classes(["pd-problems"]).build();
        problems.append(&gtk::Label::builder().label("Sync errors").xalign(0.0).css_classes(["heading"]).build());
        problems.append(&problems_text);

        // a plugin is loaded once per process: Dolphin windows opened before an
        // update keep showing the older emblems
        let dolphin_notice = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).visible(false).css_classes(["pd-notice"]).build();
        dolphin_notice.append(&gtk::Label::builder().label("Dolphin shows old sync marks").xalign(0.0).css_classes(["heading"]).build());
        dolphin_notice.append(
            &gtk::Label::builder()
                .label(DOLPHIN_NOTICE)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .build(),
        );

        let no_plugin_notice = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).visible(false).css_classes(["pd-notice"]).build();
        no_plugin_notice.append(&gtk::Label::builder().label("Dolphin shows no sync marks").xalign(0.0).css_classes(["heading"]).build());
        no_plugin_notice.append(
            &gtk::Label::builder()
                .label(NO_PLUGIN_NOTICE)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .build(),
        );

        let events_notice = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).visible(false).css_classes(["pd-notice"]).build();
        events_notice.append(&gtk::Label::builder().label("The events helper is signed out").xalign(0.0).css_classes(["heading"]).build());
        events_notice.append(&gtk::Label::builder().label(EVENTS_NOTICE).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build());
        let events_sign_in = gtk::Button::builder().label("Sign in…").halign(gtk::Align::End).css_classes(["suggested-action"]).build();
        events_notice.append(&events_sign_in);
        {
            let ctx = ctx.clone();
            events_sign_in.connect_clicked(move |button| {
                button.set_sensitive(false);
                button.set_label("Waiting for the browser…");
                let button = button.clone();
                actions::sign_in_events(&ctx, move |_| {
                    button.set_sensitive(true);
                    button.set_label("Sign in…");
                });
            });
        }

        // --- Activity: the files
        let columns = Columns {
            folder: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
            size: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
            time: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
        };
        let head = gtk::Box::builder().spacing(8).margin_start(10).margin_end(10).css_classes(["pd-table-head"]).build();
        let name_head = gtk::Label::builder().label("Name").xalign(0.0).hexpand(true).build();
        let folder_head = gtk::Label::builder().label("Folder").xalign(0.0).width_request(150).margin_start(4).build();
        columns.folder.add_widget(&folder_head);
        head.append(&name_head);
        head.append(&folder_head);
        head.append(&column_label("Size", &columns.size, 80));
        head.append(&column_label("Synced", &columns.time, 120));
        let files = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["pd-activity-list"]).build();
        let files_scroll = gtk::ScrolledWindow::builder().child(&files).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        let empty = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("No files synced yet")
            .description("Files appear here as they are uploaded to or downloaded from Proton Drive.")
            .vexpand(true)
            .build();
        let files_stack = gtk::Stack::new();
        files_stack.add_named(&files_scroll, Some("list"));
        files_stack.add_named(&empty, Some("empty"));

        let activity = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(14)
            .margin_top(18)
            .margin_start(24)
            .margin_end(24)
            .css_classes(["pd-activity"])
            .build();
        let held_notice = held::Notice::new(ctx, held::Kind::NotOnDrive);
        let gone_notice = held::Notice::new(ctx, held::Kind::GoneHere);
        activity.append(&header);
        activity.append(&progress);
        activity.append(&problems);
        activity.append(&held_notice.widget);
        activity.append(&gone_notice.widget);
        activity.append(&dolphin_notice);
        activity.append(&no_plugin_notice);
        activity.append(&events_notice);
        let table = gtk::Box::builder().orientation(gtk::Orientation::Vertical).vexpand(true).build();
        table.append(&head);
        table.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        table.append(&files_stack);
        activity.append(&table);

        // --- My computer
        let host = glib::host_name().to_string();
        let device_group = adw::PreferencesGroup::builder()
            .title("This computer")
            .description("Quit in the tray menu also pauses syncing; it stays paused until you click Resume sync.")
            .build();
        let device_row = adw::ActionRow::builder().title(glib::markup_escape_text(&host)).subtitle("The folders below are kept in sync with Proton Drive").build();
        device_row.add_prefix(&gtk::Image::builder().icon_name("computer-symbolic").pixel_size(24).build());
        device_group.add(&device_row);
        let add_button = gtk::Button::builder().label("Add folder…").valign(gtk::Align::Center).build();
        let pairs_group = adw::PreferencesGroup::builder()
            .title("Synced folders")
            .description(
                "New files are downloaded from Drive and local changes are uploaded. In a folder that syncs both ways, \
                 what is renamed or moved on one side is renamed or moved on the other, a file deleted on Drive \
                 is moved to the trash here if it did not change here, and a file deleted here is moved to Drive’s trash \
                 if Drive still has it as it was here. A file changed only on Drive is not pulled over an existing local copy.",
            )
            .header_suffix(&add_button)
            .build();
        let history_group = adw::PreferencesGroup::builder().title("Recent runs").build();
        let computer_page = adw::PreferencesPage::new();
        computer_page.add(&device_group);
        computer_page.add(&pairs_group);
        computer_page.add(&history_group);
        let computer = gtk::ScrolledWindow::builder().child(&computer_page).vexpand(true).build();

        // --- sidebar line
        let side_icon = gtk::Image::builder().pixel_size(16).build();
        let side_label = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let side_box = gtk::Box::builder().spacing(10).build();
        side_box.append(&side_icon);
        side_box.append(&side_label);
        let side = gtk::Button::builder().child(&side_box).tooltip_text("Activity").css_classes(["flat", "pd-side-status"]).build();

        let this = SyncPage(Rc::new(Inner {
            ctx: ctx.clone(),
            activity,
            status_title,
            status_detail,
            status_icon,
            progress,
            sync_now,
            pause,
            problems,
            problems_text,
            held_notice,
            gone_notice,
            dolphin_notice,
            no_plugin_notice,
            events_notice,
            files,
            files_stack,
            columns,
            shown_files: RefCell::new(Vec::new()),
            computer,
            pairs_group,
            history_group,
            rows: RefCell::new(Vec::new()),
            side,
            side_icon,
            side_label,
            shown: RefCell::new(None),
            tray: RefCell::new(None),
            verdict: RefCell::new(None),
            old_dolphins: Cell::new(0),
            plain_dolphins: Cell::new(0),
            checking: Cell::new(false),
            checked: Cell::new(None),
        }));

        {
            let page = this.clone();
            this.0.pause.connect_clicked(move |_| {
                let paused = page.0.shown.borrow().as_ref().is_some_and(|s| s.paused);
                let ctx = &page.0.ctx;
                if paused {
                    match actions::start_syncing(ctx) {
                        Ok(()) => ctx.toast("Syncing resumed"),
                        Err(e) => ctx.toast(&e),
                    }
                } else {
                    actions::stop_syncing(ctx, false);
                    ctx.toast(PAUSED_TEXT);
                }
                request_refresh();
            });
        }
        {
            let page = this.clone();
            this.0.sync_now.connect_clicked(move |_| {
                if let Err(e) = actions::sync_now() {
                    page.0.ctx.toast(&e);
                }
                request_refresh();
            });
        }
        {
            let page = this.clone();
            this.0.files.connect_row_activated(move |_, row| {
                if let Some(item) = page.0.shown_files.borrow().get(row.index() as usize) {
                    common::open_path(&item.path);
                }
            });
        }
        {
            let ctx = ctx.clone();
            add_button.connect_clicked(move |_| pair_dialog::show(&ctx, None));
        }
        {
            // the files are small and local, so this is cheap enough for the GUI thread
            let page = this.clone();
            let mut ticks = 0u32;
            glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
                ticks = ticks.wrapping_add(1);
                if REFRESH.with(|r| r.replace(false)) || ticks.is_multiple_of(8) {
                    // "2 minutes ago" moves on: the lists are redrawn every minute
                    page.refresh(ticks.is_multiple_of(240));
                }
                glib::ControlFlow::Continue
            });
        }
        this.refresh(false);
        this
    }

    pub fn activity_widget(&self) -> gtk::Box {
        self.0.activity.clone()
    }

    pub fn computer_widget(&self) -> gtk::ScrolledWindow {
        self.0.computer.clone()
    }

    /// The status line at the bottom of the sidebar.
    pub fn side_widget(&self) -> gtk::Button {
        self.0.side.clone()
    }

    /// Opens the list of the files that wait for a decision, if any do.
    pub fn show_held_list(&self) {
        let held = held::read(&pds_core::config::Config::load());
        // (one list for each kind of question: the first that has any)
        if let Some(kind) = held::Kind::ALL.into_iter().find(|kind| !kind.of(&held).is_empty()) {
            held::show_list(&self.0.ctx, &held, kind);
        }
    }

    pub fn attach_tray(&self, tray: Option<TrayHandle>) {
        *self.0.tray.borrow_mut() = tray;
        *self.0.shown.borrow_mut() = None;
        self.refresh(false);
    }

    pub fn set_tray_storage(&self, text: &str) {
        if let Some(tray) = self.0.tray.borrow().as_ref() {
            tray.set_storage(text);
        }
    }

    fn refresh(&self, redraw_times: bool) {
        actions::reap();
        let inner = &self.0;
        let mut snapshot = Snapshot::read(&inner.ctx);
        self.check_verdict(&snapshot);
        snapshot.verdict = inner.verdict.borrow().clone();
        snapshot.old_dolphins = inner.old_dolphins.get();
        snapshot.plain_dolphins = inner.plain_dolphins.get();
        if !redraw_times && inner.shown.borrow().as_ref() == Some(&snapshot) {
            return;
        }
        let (state, headline) = snapshot.overall();
        let detail = snapshot.detail();
        let icon = format!("emblem-protonsync-{state}");
        inner.status_icon.set_icon_name(Some(&icon));
        inner.status_title.set_label(&headline);
        inner.status_title.set_css_classes(&["pd-activity-state", &format!("pd-state-{state}")]);
        inner.status_detail.set_label(&detail);
        inner.status_detail.set_tooltip_text(Some(&detail));
        inner.side_icon.set_icon_name(Some(&icon));
        inner.side_label.set_label(&snapshot.side_text());
        let percent = snapshot.progress.as_ref().and_then(|p| p.percent);
        inner.progress.set_visible(snapshot.running && !snapshot.paused);
        match percent {
            Some(p) => inner.progress.set_fraction((p / 100.0).clamp(0.0, 1.0)),
            None => inner.progress.pulse(),
        }

        let (label, classes): (&str, &[&str]) = match (snapshot.paused, snapshot.running) {
            (true, true) => ("Pausing…", &["pd-pause"]),
            (true, false) => ("Resume sync", &["suggested-action"]),
            (false, _) => ("Pause sync", &["pd-pause"]),
        };
        inner.pause.set_label(label);
        inner.pause.set_css_classes(classes);
        inner.pause.set_sensitive(!(snapshot.paused && snapshot.running));
        inner.sync_now.set_visible(!snapshot.paused && !snapshot.running);
        if let Some(tray) = inner.tray.borrow().as_ref() {
            tray.update(state, &headline, &detail, snapshot.paused, snapshot.running, snapshot.events_signed_out);
        }
        let errors: Vec<&String> = match snapshot.history.first() {
            Some(last) if !last.ok && !snapshot.running => last.errors.iter().take(5).collect(),
            _ => Vec::new(),
        };
        inner.problems.set_visible(!errors.is_empty());
        inner.problems_text.set_label(&errors.iter().map(|e| e.lines().next().unwrap_or("")).collect::<Vec<_>>().join("\n"));
        inner.held_notice.show(&snapshot.held);
        inner.gone_notice.show(&snapshot.held);
        inner.dolphin_notice.set_visible(snapshot.old_dolphins > 0);
        inner.no_plugin_notice.set_visible(snapshot.plain_dolphins > 0);
        inner.events_notice.set_visible(snapshot.events_signed_out);

        let old = inner.shown.borrow().clone();
        if redraw_times || old.as_ref().is_none_or(|o| o.recent_changed != snapshot.recent_changed) {
            self.show_files();
        }
        let lists_changed = redraw_times
            || old.as_ref().is_none_or(|o| {
                o.pairs != snapshot.pairs || o.history != snapshot.history || o.running != snapshot.running || o.paused != snapshot.paused
            });
        if lists_changed {
            self.show_lists(&snapshot);
        }
        *inner.shown.borrow_mut() = Some(snapshot);
    }

    /// Works out the verdict again every few seconds, and at once when the
    /// runs' state changed (it walks the synced folders, so off the GUI thread).
    fn check_verdict(&self, snapshot: &Snapshot) {
        let inner = &self.0;
        if inner.checking.get() {
            return;
        }
        let changed = inner.shown.borrow().as_ref().is_none_or(|old| {
            old.running != snapshot.running || old.paused != snapshot.paused || old.pairs != snapshot.pairs
        });
        if !changed && inner.checked.get().is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(5)) {
            return;
        }
        inner.checking.set(true);
        let config = inner.ctx.config.borrow().clone();
        let page = self.clone();
        common::run_bg(
            move || {
                let state_dir = paths::state_dir();
                let verdict = pds_core::verdict::check(&config, &state_dir, util::now_secs());
                // The folders' entries in the file manager's Places follow the
                // same answer, so they change when the tray icon does. (Also
                // right after the start: an older version may have left
                // another state there, or the folder without its icon.)
                if IN_FILE_MANAGER.load(std::sync::atomic::Ordering::Relaxed) {
                    pds_core::shown::show_with(&config, &state_dir, engine::is_running(&state_dir), &verdict);
                }
                (verdict, pds_core::desktop::dolphins_with_old_plugin(), pds_core::desktop::dolphins_without_plugin())
            },
            move |(verdict, old_dolphins, plain_dolphins)| {
                let inner = &page.0;
                inner.checking.set(false);
                inner.checked.set(Some(std::time::Instant::now()));
                let new = Some(verdict);
                if *inner.verdict.borrow() != new || inner.old_dolphins.get() != old_dolphins || inner.plain_dolphins.get() != plain_dolphins {
                    *inner.verdict.borrow_mut() = new;
                    inner.old_dolphins.set(old_dolphins);
                    inner.plain_dolphins.set(plain_dolphins);
                    request_refresh();
                }
            },
        );
    }

    fn show_files(&self) {
        let inner = &self.0;
        let mut items = recent::load(&paths::state_dir());
        items.truncate(RECENT_SHOWN);
        inner.files.remove_all();
        for item in &items {
            inner.files.append(&file_row(item, &inner.columns));
        }
        inner.files_stack.set_visible_child_name(if items.is_empty() { "empty" } else { "list" });
        *inner.shown_files.borrow_mut() = items;
    }

    fn show_lists(&self, snapshot: &Snapshot) {
        let inner = &self.0;
        for (group, row) in inner.rows.borrow_mut().drain(..) {
            group.remove(&row);
        }
        let mut rows = Vec::new();
        for pair in &snapshot.pairs {
            let held = snapshot.held.iter().find(|view| view.pair == pair.id).map_or(0, held::HeldView::files);
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&paths::display_path(&pair.local)))
                .subtitle(glib::markup_escape_text(&pair_subtitle(pair, snapshot.running, snapshot.paused, snapshot.last_stopped(), held)))
                .build();
            let icon = match pair.status.as_deref() {
                _ if !pair.enabled => "media-playback-pause-symbolic".to_string(),
                _ if snapshot.paused && !snapshot.running => "emblem-protonsync-paused".to_string(),
                // (synced, but files wait for the person's decision)
                Some("synced") if held > 0 => "emblem-protonsync-paused".to_string(),
                Some("syncing") if !snapshot.running && !snapshot.last_stopped() => "emblem-protonsync-failed".to_string(),
                Some(status @ ("synced" | "syncing" | "failed" | "paused")) => format!("emblem-protonsync-{status}"),
                _ => "emblem-protonsync-syncing".to_string(),
            };
            row.add_prefix(&gtk::Image::builder().icon_name(icon).pixel_size(24).build());
            let open = common::icon_button("folder-open-symbolic", "Open the folder");
            let local = pair.local.clone();
            open.connect_clicked(move |_| common::open_path(&local));
            row.add_suffix(&open);
            let edit = common::icon_button("document-edit-symbolic", "Change or remove");
            let (ctx, id) = (inner.ctx.clone(), pair.id.clone());
            edit.connect_clicked(move |_| pair_dialog::show(&ctx, Some(&id)));
            row.add_suffix(&edit);
            inner.pairs_group.add(&row);
            rows.push((inner.pairs_group.clone(), row));
        }
        if snapshot.history.is_empty() {
            let row = adw::ActionRow::builder().title("No sync has finished yet").build();
            inner.history_group.add(&row);
            rows.push((inner.history_group.clone(), row));
        }
        for entry in &snapshot.history {
            let mut subtitle = entry.summary();
            for error in entry.errors.iter().skip(1).take(3) {
                subtitle.push('\n');
                subtitle.push_str(error.lines().next().unwrap_or(""));
            }
            let row = adw::ActionRow::builder()
                .title(format!("{} ({})", common::local_time(entry.finished), common::ago(entry.finished)))
                .subtitle(glib::markup_escape_text(&subtitle))
                .subtitle_lines(4)
                .build();
            let icon = if entry.ok {
                "emblem-protonsync-synced"
            } else if entry.stopped {
                "emblem-protonsync-paused"
            } else {
                "emblem-protonsync-failed"
            };
            row.add_prefix(&gtk::Image::builder().icon_name(icon).pixel_size(16).build());
            inner.history_group.add(&row);
            rows.push((inner.history_group.clone(), row));
        }
        *inner.rows.borrow_mut() = rows;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pds_core::status::Content;

    fn snapshot(statuses: &[Option<&str>], running: bool, paused: bool, content: Option<Content>) -> Snapshot {
        let headline = match content {
            Some(content) if content.only_held => pds_core::verdict::HELD_HEADLINE,
            Some(content) if content.synced => "Everything is synced",
            _ => "Not synced",
        };
        Snapshot {
            running,
            paused,
            pairs: statuses.iter().map(|status| PairView { enabled: true, status: status.map(str::to_string), ..PairView::default() }).collect(),
            verdict: content.map(|content| Verdict { synced: content.synced, held: u64::from(content.only_held), headline: headline.into(), ..Verdict::default() }),
            ..Snapshot::default()
        }
    }

    #[test]
    fn the_icons_follow_the_answer_and_not_only_the_run() {
        let synced = Some(Content { synced: true, only_held: false });
        let held = Some(Content { synced: false, only_held: true });
        let waiting = Some(Content::default());
        let shown = |statuses: &[Option<&str>], running, paused, content| snapshot(statuses, running, paused, content).overall().0;

        // a run that only asks Drive what is new leaves the green check
        assert_eq!(shown(&[Some("syncing")], true, false, synced), "synced");
        assert_eq!(shown(&[Some("syncing")], true, false, waiting), "syncing");
        assert_eq!(shown(&[Some("syncing")], true, false, None), "syncing");
        // idle
        assert_eq!(shown(&[Some("synced")], false, false, synced), "synced");
        assert_eq!(shown(&[Some("synced")], false, false, waiting), "syncing");
        assert_eq!(shown(&[Some("synced")], false, false, held), "paused");
        assert_eq!(shown(&[Some("failed")], false, false, waiting), "failed");
        assert_eq!(shown(&[None], false, false, waiting), "syncing");
        // paused, and still pausing
        assert_eq!(shown(&[Some("paused")], false, true, synced), "paused");
        assert_eq!(snapshot(&[Some("syncing")], true, true, synced).overall(), ("paused", "Pausing…".to_string()));
        // several folders: the one furthest from done speaks for all
        assert_eq!(shown(&[Some("synced"), Some("failed")], false, false, waiting), "failed");
        assert_eq!(shown(&[Some("synced"), Some("paused")], false, false, waiting), "syncing");
        assert_eq!(shown(&[Some("synced"), None], false, false, waiting), "syncing");
        assert_eq!(snapshot(&[Some("synced"), Some("synced")], false, false, None).overall(), ("synced", "Synced".to_string()));
        // a run that ended early: killed, or stopped on request
        let mut early = snapshot(&[Some("syncing")], false, false, waiting);
        assert_eq!(early.overall().0, "failed");
        early.history = vec![Entry { stopped: true, ..Entry::default() }];
        assert_eq!(early.overall().0, "syncing");
        assert_eq!(early.run_state().1, "Stopped; the next sync goes on from there");
        // no folder is synced
        let mut none = snapshot(&[Some("synced")], false, false, waiting);
        none.pairs[0].enabled = false;
        assert_eq!(none.overall().0, "paused");
        assert_eq!(none.run_state().1, "No folder is synced");

        // one folder: the icons show what the folder's entry in the file manager shows
        for status in [None, Some("synced"), Some("syncing"), Some("failed"), Some("paused")] {
            for (running, paused) in [(false, false), (true, false), (false, true), (true, true)] {
                for content in [synced, held, waiting] {
                    let snapshot = snapshot(&[status], running, paused, content);
                    let run = RunFacts { paused, running, status: status.and_then(State::parse), stopped: false };
                    let folder = status::whole_state(&run, content.as_ref());
                    assert_eq!(snapshot.overall().0, folder.as_str(), "{status:?}, running: {running}, paused: {paused}, {content:?}");
                }
            }
        }
    }
}
