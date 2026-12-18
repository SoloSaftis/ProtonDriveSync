//! A simple browser for My files, Shared with me and Trash, through the
//! official CLI. Actions and wording follow VoxHash's proton-drive-desktop.
//!
//! A folder that is already known is shown at once, and Drive is asked
//! meanwhile; what differs is put right when the answer is there. Known are:
//! a folder that was shown before in this run, a folder of My files that a
//! folder pair syncs (`pds_core::known`: from the sync's own memory), and
//! the top of Shared with me as it was last time (`kept`). In My files a
//! folder is asked for by its id, which takes one request however deep it
//! lies; by its path, Proton's program asks once for every folder on the way.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use pds_core::cli::{self, Cancel, Cli, CliError};
use pds_core::config::{Config, REMOTE_ROOT};
use pds_core::file_status;
use pds_core::{known, paths, util};

use crate::common::{self, run_bg, Auth, Ctx};
use crate::kept;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Item {
    name: String,
    path: String,
    is_folder: bool,
    size: Option<u64>,
    /// Empty where it is not known (the sync's memory has no time that is
    /// Drive's).
    modified: String,
    /// The item's id on Drive, if known.
    #[serde(default)]
    uid: String,
}

impl Item {
    /// Size and time, as the row says them.
    fn details(&self) -> String {
        if self.is_folder {
            return "Folder".to_string();
        }
        [util::format_size(self.size), self.modified.clone()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
    }
}

pub const SHARED_ROOT: &str = "/shared-with-me";
/// A page that is turned to again asks Drive again if what it shows was
/// read this long ago (changes made elsewhere in the app show up then, as
/// what went to the trash does on the Trash page).
const AGAIN_SECS: i64 = 30;
/// The top of Shared with me as it was last read (see `kept`).
const SHARED_LIST: &str = "shared-with-me.json";

/// What a folder holds: its items and, at the top of Shared with me, the
/// pending invitations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Listing {
    items: Vec<Item>,
    #[serde(default)]
    invitations: Vec<Invitation>,
}

impl Listing {
    fn count(&self) -> String {
        match self.invitations.len() {
            0 if self.items.is_empty() => "0 items".to_string(),
            0 => format!("{} item(s)", self.items.len()),
            1 => format!("{} item(s) · 1 invitation", self.items.len()),
            n => format!("{} item(s) · {n} invitations", self.items.len()),
        }
    }

    /// The same rows in the same order: only what the rows say of an item
    /// (its size, its time) may differ.
    fn same_rows(&self, other: &Listing) -> bool {
        self.invitations == other.invitations
            && self.items.len() == other.items.len()
            && self.items.iter().zip(&other.items).all(|(a, b)| a.path == b.path && a.name == b.name && a.is_folder == b.is_folder)
    }
}

fn sort(items: &mut [Item]) {
    items.sort_by_key(|i| (!i.is_folder, i.name.to_lowercase()));
}

/// A folder of My files as the sync of a folder pair remembers it, and the
/// folder's id.
fn known_listing(config: &Config, path: &str) -> Option<(Listing, String)> {
    let folder = known::folder(config, path)?;
    let mut items: Vec<Item> = folder
        .items
        .into_iter()
        .map(|item| Item { path: cli::join_path(path, &item.name), name: item.name, is_folder: item.dir, size: item.size, modified: String::new(), uid: item.uid })
        .collect();
    sort(&mut items);
    Some((Listing { items, invitations: Vec::new() }, folder.uid))
}

/// A pending invitation to someone else's share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Invitation {
    uid: String,
    name: String,
    from: Option<String>,
}

fn invitations_from(values: &[Value]) -> Vec<Invitation> {
    values
        .iter()
        .filter_map(|v| {
            Some(Invitation { uid: cli::invitation_uid(v)?, name: cli::invitation_name(v), from: cli::invitation_sender(v) })
        })
        .collect()
}

fn items_from(nodes: &[Value], parent: &str) -> Vec<Item> {
    let mut items: Vec<Item> = nodes
        .iter()
        .map(|node| {
            let uid = node.get("uid").and_then(Value::as_str).unwrap_or("");
            let name = cli::node_name(node);
            // The CLI addresses the top of Shared with me by node id
            // (`/shared-with-me/NODE-UID/file.txt`); elsewhere by name, and by
            // id when the name cannot be decrypted.
            let segment = if parent == SHARED_ROOT && !uid.is_empty() { uid } else { name.as_deref().unwrap_or(uid) };
            Item {
                path: cli::join_path(parent, segment),
                name: name.unwrap_or_else(|| "(name cannot be read)".to_string()),
                is_folder: cli::node_type(node) == "folder",
                size: cli::node_size(node),
                modified: node
                    .get("modificationTime")
                    .and_then(Value::as_str)
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default(),
                uid: uid.to_string(),
            }
        })
        .collect();
    sort(&mut items);
    items
}

struct Inner {
    ctx: Rc<Ctx>,
    root: &'static str,
    path: RefCell<String>,
    loaded: Cell<bool>,
    /// Bumped whenever another folder is shown or this one is read again, so
    /// late answers are dropped.
    generation: Cell<u64>,
    /// The folders shown in this run, as Drive last told them.
    seen: RefCell<HashMap<String, Listing>>,
    /// My files: the ids of folders, by their paths.
    uids: RefCell<HashMap<String, String>>,
    /// What the rows show now.
    shown: RefCell<Listing>,
    /// When Drive last told what the page shows (Unix seconds).
    read_at: Cell<i64>,
    widget: gtk::Box,
    stack: gtk::Stack,
    scrolled: gtk::ScrolledWindow,
    list: gtk::ListBox,
    back: gtk::Button,
    crumb: gtk::Label,
    footer: gtk::Label,
    error: adw::StatusPage,
    sign_in: gtk::Button,
    /// Each item's row, with its details and, in My files, its sync status.
    rows: RefCell<Vec<Row>>,
    checking: Cell<bool>,
}

struct Row {
    path: String,
    row: adw::ActionRow,
    /// My files: the icon of the sync status.
    status: Option<gtk::Image>,
    /// My files: the status in words, once it was read.
    words: String,
    details: String,
}

impl Row {
    fn say(&self) {
        let subtitle = match (self.words.is_empty(), self.details.is_empty()) {
            (true, _) => self.details.clone(),
            (false, true) => self.words.clone(),
            (false, false) => format!("{} · {}", self.words, self.details),
        };
        self.row.set_subtitle(&glib::markup_escape_text(&subtitle));
    }
}

#[derive(Clone)]
pub struct Browser(Rc<Inner>);

impl Browser {
    pub fn new(ctx: &Rc<Ctx>, root: &'static str) -> Browser {
        let in_trash = root == "/trash";
        let in_shared = root == SHARED_ROOT;
        let back = common::icon_button("go-previous-symbolic", "Back");
        let crumb = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::Start).build();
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

        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let clamp = adw::Clamp::builder().maximum_size(900).valign(gtk::Align::Start).child(&list).margin_top(6).margin_bottom(18).margin_start(12).margin_end(12).build();
        let scrolled = gtk::ScrolledWindow::builder().child(&clamp).vexpand(true).build();

        let (empty_title, empty_text) = if in_trash {
            ("Trash is empty", "Files you move to the trash appear here.")
        } else if in_shared {
            ("Nothing shared with you", "Files and folders others share with you, and invitations to them, appear here. To share your own, open an item's menu in My files and choose Share…")
        } else {
            ("This folder is empty", "Upload files, or put them in a synced folder.")
        };
        let empty = adw::StatusPage::builder().icon_name("folder-symbolic").title(empty_title).description(empty_text).build();
        let sign_in = gtk::Button::builder().label("Sign in with Proton").halign(gtk::Align::Center).css_classes(["suggested-action", "pill"]).build();
        let error = adw::StatusPage::builder().icon_name("dialog-error-symbolic").child(&sign_in).build();
        let loading = adw::StatusPage::builder().title("Reading Proton Drive…").child(&adw::Spinner::new()).build();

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

        let this = Browser(Rc::new(Inner {
            ctx: ctx.clone(),
            root,
            path: RefCell::new(root.to_string()),
            loaded: Cell::new(false),
            generation: Cell::new(0),
            seen: RefCell::new(HashMap::new()),
            uids: RefCell::new(HashMap::new()),
            shown: RefCell::new(Listing::default()),
            read_at: Cell::new(0),
            widget,
            stack,
            scrolled,
            list,
            back,
            crumb,
            footer,
            error,
            sign_in,
            rows: RefCell::new(Vec::new()),
            checking: Cell::new(false),
        }));
        if root == REMOTE_ROOT {
            // the files change while syncing: their status is read again now and then
            let b = this.clone();
            glib::timeout_add_seconds_local(20, move || {
                if b.0.widget.is_mapped() && b.0.stack.visible_child_name().as_deref() == Some("list") {
                    b.check_status();
                }
                glib::ControlFlow::Continue
            });
        }

        if in_trash {
            let empty_trash = gtk::Button::builder().label("Empty trash").css_classes(["destructive-action"]).build();
            bar.append(&empty_trash);
            let b = this.clone();
            empty_trash.connect_clicked(move |_| {
                let b2 = b.clone();
                b.confirm(
                    "Empty trash?",
                    "Permanently deletes every item in the trash. This cannot be undone.",
                    "Empty trash",
                    move || b2.run_op("Trash emptied", |cli| cli.empty_trash()),
                );
            });
        } else if !in_shared {
            let new_folder = common::icon_button("folder-new-symbolic", "New folder");
            let upload = common::icon_button("document-send-symbolic", "Upload files here");
            bar.append(&new_folder);
            bar.append(&upload);
            let b = this.clone();
            new_folder.connect_clicked(move |_| {
                let b2 = b.clone();
                b.ask_name("New folder", "Folder name", "", "Create", move |name| {
                    let parent = b2.0.path.borrow().clone();
                    b2.run_op("Folder created", move |cli| cli.mkdir(&parent, &name));
                });
            });
            let b = this.clone();
            upload.connect_clicked(move |_| b.upload());
        }
        bar.append(&refresh);

        let b = this.clone();
        refresh.connect_clicked(move |_| b.reload());
        let b = this.clone();
        this.0.back.connect_clicked(move |_| {
            let parent = cli::split_remote(&b.0.path.borrow()).map(|(parent, _)| parent);
            if let Some(parent) = parent {
                b.go(parent);
            }
        });
        let b = this.clone();
        this.0.sign_in.connect_clicked(move |_| b.sign_in());
        this
    }

    pub fn widget(&self) -> gtk::Box {
        self.0.widget.clone()
    }

    /// The page is turned to: it reads its folder, or, if it shows one that
    /// was read a while ago, asks Drive again behind it.
    pub fn ensure_loaded(&self) {
        let inner = &self.0;
        if !inner.loaded.replace(true) {
            return self.load();
        }
        let listed = matches!(inner.stack.visible_child_name().as_deref(), Some("list" | "empty"));
        if listed && util::now_secs() - inner.read_at.get() >= AGAIN_SECS {
            // (also keeps a second turn to the page from asking once more)
            inner.read_at.set(util::now_secs());
            let (path, generation) = self.begin();
            self.read(path, generation, true);
        }
    }

    /// Shows a folder below the top one (`--page files:/my-files/Docs`).
    pub fn open(&self, path: &str) {
        let path = path.trim_end_matches('/');
        if path.strip_prefix(self.0.root).is_some_and(|rest| rest.starts_with('/')) {
            self.0.loaded.set(true);
            self.go(path.to_string());
        }
    }

    /// Forgets what this run knows of Drive (the account signed out).
    pub fn forget(&self) {
        let inner = &self.0;
        inner.generation.set(inner.generation.get() + 1);
        inner.seen.borrow_mut().clear();
        inner.uids.borrow_mut().clear();
        *inner.path.borrow_mut() = inner.root.to_string();
        inner.loaded.set(false);
    }

    fn go(&self, path: String) {
        *self.0.path.borrow_mut() = path;
        self.load();
    }

    /// Turns to the folder in `path`; what was asked before is dropped.
    fn begin(&self) -> (String, u64) {
        let inner = &self.0;
        let path = inner.path.borrow().clone();
        inner.back.set_sensitive(path != inner.root);
        inner.crumb.set_text(&path);
        let generation = inner.generation.get() + 1;
        inner.generation.set(generation);
        (path, generation)
    }

    /// Shows the folder: at once if it is known, and as Drive has it now.
    fn load(&self) {
        let inner = &self.0;
        let (path, generation) = self.begin();
        let seen = inner.seen.borrow().get(&path).cloned();
        if let Some(listing) = seen {
            self.show_listing(&listing);
            return self.read(path, generation, true);
        }
        let from_sync = inner.root == REMOTE_ROOT;
        if !from_sync && path != SHARED_ROOT {
            return self.read(path, generation, false);
        }
        // (what is shown stays for the moment it takes to read what is known)
        let config = inner.ctx.config.borrow().clone();
        let (this, asked) = (self.clone(), path.clone());
        run_bg(
            move || match from_sync {
                true => known_listing(&config, &asked),
                false => kept::load::<Listing>(SHARED_LIST).map(|listing| (listing, String::new())),
            },
            move |known| {
                if this.0.generation.get() != generation {
                    return; // the user has moved on
                }
                let Some((listing, uid)) = known else { return this.read(path, generation, false) };
                if !uid.is_empty() {
                    this.0.uids.borrow_mut().insert(path.clone(), uid);
                }
                this.show_listing(&listing);
                this.read(path, generation, true);
            },
        );
    }

    /// Reads the folder from Drive again and shows nothing until it is
    /// there: asked for, or after a change made here.
    fn reload(&self) {
        let (path, generation) = self.begin();
        self.read(path, generation, false);
    }

    /// Reads the folder from Drive. `shown`: its rows are on the page already,
    /// as they were known, and stay there meanwhile.
    fn read(&self, path: String, generation: u64, shown: bool) {
        let inner = &self.0;
        if shown {
            inner.footer.set_text(&format!("{} · checking Proton Drive…", inner.shown.borrow().count()));
        } else {
            inner.footer.set_text("");
            inner.stack.set_visible_child_name("loading");
        }
        let cli = inner.ctx.cli();
        let uid = inner.uids.borrow().get(&path).cloned();
        let this = self.clone();
        let listed = path.clone();
        run_bg(
            move || {
                let cli = cli?;
                let by_id = match uid {
                    Some(uid) => match cli.list(&cli::uid_path(&uid)) {
                        Ok(nodes) => Some(nodes),
                        Err(err @ (CliError::NotLoggedIn | CliError::Cancelled | CliError::Io(_))) => return Err(err),
                        // not reachable by its id: the path says for sure
                        Err(_) => None,
                    },
                    None => None,
                };
                let nodes = match by_id {
                    Some(nodes) => nodes,
                    None => cli.list(&path)?,
                };
                // pending invitations are listed above what is already shared
                let invitations = if path == SHARED_ROOT { cli.invitation_list()? } else { Vec::new() };
                Ok((nodes, invitations))
            },
            move |result: Result<(Vec<Value>, Vec<Value>), CliError>| {
                if this.0.generation.get() != generation {
                    return; // the user has moved on
                }
                match result {
                    Ok((nodes, invitations)) => {
                        this.0.read_at.set(util::now_secs());
                        let listing = Listing { items: items_from(&nodes, &listed), invitations: invitations_from(&invitations) };
                        this.0.seen.borrow_mut().insert(listed.clone(), listing.clone());
                        if listed == SHARED_ROOT {
                            kept::save(SHARED_LIST, &listing);
                        }
                        match shown {
                            true => this.put_right(&listing),
                            false => this.show_listing(&listing),
                        }
                    }
                    // the rows stay: they are what was last known
                    Err(err) if shown && err != CliError::NotLoggedIn => {
                        this.0.footer.set_text(&format!("{} · as last known: Proton Drive could not be read", this.0.shown.borrow().count()));
                        this.0.ctx.toast(&util::truncate(&err.to_string(), 200));
                    }
                    Err(err) => this.show_error(&err),
                }
            },
        );
    }

    /// The rows show the folder as it was known; `listing` is what Drive has.
    fn put_right(&self, listing: &Listing) {
        let inner = &self.0;
        if !inner.shown.borrow().same_rows(listing) {
            // other rows: built anew, at the place the list was scrolled to
            let adjustment = inner.scrolled.vadjustment();
            let at = adjustment.value();
            self.show_listing(listing);
            glib::idle_add_local_once(move || adjustment.set_value(at));
            return;
        }
        for (row, item) in inner.rows.borrow_mut().iter_mut().zip(&listing.items) {
            let details = item.details();
            if row.details != details {
                row.details = details;
                row.say();
            }
        }
        self.note_ids(listing);
        *inner.shown.borrow_mut() = listing.clone();
        inner.footer.set_text(&listing.count());
    }

    /// My files: remembers the ids of the folders in a listing, by which
    /// they are asked for.
    fn note_ids(&self, listing: &Listing) {
        if self.0.root != REMOTE_ROOT {
            return;
        }
        let mut uids = self.0.uids.borrow_mut();
        for item in listing.items.iter().filter(|item| item.is_folder && !item.uid.is_empty()) {
            uids.insert(item.path.clone(), item.uid.clone());
        }
    }

    fn show_error(&self, err: &CliError) {
        let inner = &self.0;
        let signed_out = *err == CliError::NotLoggedIn;
        if signed_out {
            self.sign_in();
        }
        inner.list.remove_all();
        inner.rows.borrow_mut().clear();
        *inner.shown.borrow_mut() = Listing::default();
        inner.error.set_title(if signed_out { "Sign in required" } else { "Could not read Proton Drive" });
        inner.error.set_description(Some(&glib::markup_escape_text(&if signed_out {
            "Sign in to see your files.".to_string()
        } else {
            util::truncate(&err.to_string(), 500)
        })));
        inner.sign_in.set_visible(signed_out);
        inner.stack.set_visible_child_name("error");
    }

    fn show_listing(&self, listing: &Listing) {
        let inner = &self.0;
        let (items, invitations) = (&listing.items, &listing.invitations);
        inner.list.remove_all();
        inner.rows.borrow_mut().clear();
        *inner.shown.borrow_mut() = listing.clone();
        self.note_ids(listing);
        if items.is_empty() && invitations.is_empty() {
            inner.footer.set_text(&listing.count());
            inner.stack.set_visible_child_name("empty");
            return;
        }
        for invite in invitations {
            let subtitle = match &invite.from {
                Some(from) => format!("Invitation from {from}"),
                None => "Invitation".to_string(),
            };
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&invite.name))
                .subtitle(glib::markup_escape_text(&subtitle))
                .title_lines(1)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("mail-unread-symbolic"));
            let decline = gtk::Button::builder().label("Decline").valign(gtk::Align::Center).css_classes(["flat"]).build();
            let accept = gtk::Button::builder().label("Accept").valign(gtk::Align::Center).css_classes(["suggested-action"]).build();
            let (this, uid) = (self.clone(), invite.uid.clone());
            accept.connect_clicked(move |_| {
                let uid = uid.clone();
                this.run_op("Invitation accepted", move |cli| cli.invitation_accept(&uid));
            });
            let (this, uid, name) = (self.clone(), invite.uid.clone(), invite.name.clone());
            decline.connect_clicked(move |_| {
                let (b2, uid) = (this.clone(), uid.clone());
                this.confirm(
                    "Decline invitation?",
                    &format!("“{name}” will not be shared with you."),
                    "Decline",
                    move || {
                        let uid = uid.clone();
                        b2.run_op("Invitation declined", move |cli| cli.invitation_reject(&uid));
                    },
                );
            });
            row.add_suffix(&decline);
            row.add_suffix(&accept);
            inner.list.append(&row);
        }
        let in_trash = inner.root == "/trash";
        let with_status = inner.root == REMOTE_ROOT;
        let mut rows = Vec::new();
        for item in items {
            let details = item.details();
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&item.name))
                .subtitle(glib::markup_escape_text(&details))
                .title_lines(1)
                .build();
            let icon = if item.is_folder { gtk::Image::from_icon_name(crate::icons::FOLDER_ICON) } else { gtk::Image::from_gicon(&common::file_icon(&item.name)) };
            icon.set_pixel_size(24);
            row.add_prefix(&icon);
            let status = with_status.then(|| {
                let status = gtk::Image::builder().pixel_size(16).valign(gtk::Align::Center).css_classes(["pd-file-status"]).build();
                row.add_suffix(&status);
                status
            });
            rows.push(Row { path: item.path.clone(), row: row.clone(), status, words: String::new(), details });
            if item.is_folder && !in_trash {
                row.set_activatable(true);
                row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                let (this, path) = (self.clone(), item.path.clone());
                row.connect_activated(move |_| this.go(path.clone()));
            }
            let menu = gtk::MenuButton::builder().icon_name("view-more-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Actions").build();
            let (this, item) = (self.clone(), item.clone());
            // the popover is built when the menu is first opened
            menu.set_create_popup_func(move |button| button.set_popover(Some(&this.item_menu(&item))));
            row.add_suffix(&menu);
            inner.list.append(&row);
        }
        *inner.rows.borrow_mut() = rows;
        if with_status {
            self.check_status();
        }
        inner.footer.set_text(&listing.count());
        inner.stack.set_visible_child_name("list");
    }

    /// Reads the sync status of the listed items in the background (folders
    /// are scanned below) and shows it on their rows.
    fn check_status(&self) {
        let inner = &self.0;
        if inner.checking.replace(true) {
            return;
        }
        let wanted: Vec<String> = inner.rows.borrow().iter().map(|r| r.path.clone()).collect();
        let config = pds_core::config::Config::load();
        let this = self.clone();
        run_bg(
            move || {
                let roots = pds_core::status::read_roots(&paths::state_dir());
                let now = util::now_secs();
                wanted.into_iter().map(|path| {
                    let status = file_status::status(&config, &roots, &path, now);
                    (path, status)
                }).collect::<Vec<_>>()
            },
            move |found| {
                this.0.checking.set(false);
                let found: HashMap<String, _> = found.into_iter().collect();
                for row in this.0.rows.borrow_mut().iter_mut() {
                    let (Some(status), Some(icon)) = (found.get(&row.path), &row.status) else { continue };
                    let (name, words) = status.describe();
                    icon.set_icon_name(Some(name));
                    icon.set_tooltip_text(Some(words));
                    row.words = words.to_string();
                    row.say();
                }
                // rows that came while this was read are read now
                let more = this.0.rows.borrow().iter().any(|row| row.status.is_some() && !found.contains_key(&row.path));
                if more {
                    this.check_status();
                }
            },
        );
    }

    fn item_menu(&self, item: &Item) -> gtk::Popover {
        let popover = gtk::Popover::new();
        let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let add = |label: &str, icon: &str, run: Box<dyn Fn()>| {
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            content.append(&gtk::Image::from_icon_name(icon));
            content.append(&gtk::Label::new(Some(label)));
            let button = gtk::Button::builder().child(&content).css_classes(["flat", "context-action"]).build();
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                run();
            });
            column.append(&button);
        };
        let (b, it) = (self.clone(), item.clone());
        if self.0.root == "/trash" {
            add("Restore", "edit-undo-symbolic", {
                let (b, it) = (b.clone(), it.clone());
                Box::new(move || {
                    let path = it.path.clone();
                    b.run_op("Restored", move |cli| cli.restore(&path));
                })
            });
            add("Delete permanently", "edit-delete-symbolic", {
                Box::new(move || {
                    let (b2, path) = (b.clone(), it.path.clone());
                    b.confirm(
                        "Delete permanently?",
                        &format!("Permanently deletes “{}”. This cannot be undone.", it.name),
                        "Delete",
                        move || {
                            let path = path.clone();
                            b2.run_op("Permanently deleted", move |cli| cli.delete(&path));
                        },
                    );
                })
            });
        } else if self.0.root == SHARED_ROOT {
            add("Download", "folder-download-symbolic", {
                let (b, it) = (b.clone(), it.clone());
                Box::new(move || b.download(&it))
            });
            // only the share itself can be left, not something inside it
            if *self.0.path.borrow() == SHARED_ROOT {
                add("Leave share", "system-log-out-symbolic", {
                    Box::new(move || {
                        let (b2, path) = (b.clone(), it.path.clone());
                        b.confirm(
                            "Leave this share?",
                            &format!("You will lose access to “{}” unless it is shared with you again.", it.name),
                            "Leave",
                            move || {
                                let path = path.clone();
                                b2.run_op("Left the share", move |cli| cli.sharing_leave(&path));
                            },
                        );
                    })
                });
            }
        } else {
            add("Download", "folder-download-symbolic", {
                let (b, it) = (b.clone(), it.clone());
                Box::new(move || b.download(&it))
            });
            add("Share…", "emblem-shared-symbolic", {
                let (b, it) = (b.clone(), it.clone());
                Box::new(move || crate::share::show(&b.0.ctx, &it.path, &it.name))
            });
            add("Rename", "document-edit-symbolic", {
                let (b, it) = (b.clone(), it.clone());
                Box::new(move || {
                    let (b2, path) = (b.clone(), it.path.clone());
                    b.ask_name("Rename", "New name", &it.name, "Rename", move |name| {
                        let path = path.clone();
                        b2.run_op("Renamed", move |cli| cli.rename(&path, &name));
                    });
                })
            });
            add("Move to trash", "user-trash-symbolic", {
                Box::new(move || {
                    let path = it.path.clone();
                    b.run_op("Moved to trash", move |cli| cli.trash(&path));
                })
            });
        }
        popover.set_child(Some(&column));
        popover
    }

    /// Runs a quick Drive command, then says `done` and reloads the list.
    fn run_op(&self, done: &'static str, op: impl FnOnce(&Cli) -> Result<(), CliError> + Send + 'static) {
        let cli = self.0.ctx.cli();
        let this = self.clone();
        self.0.footer.set_text("Working…");
        run_bg(
            move || cli.and_then(|cli| op(&cli)),
            move |result| {
                match result {
                    Ok(()) => this.0.ctx.toast(done),
                    Err(err) => this.0.ctx.toast(&util::truncate(&err.to_string(), 200)),
                }
                this.reload();
            },
        );
    }

    /// Runs an upload or download and reports how it went.
    fn run_transfer(&self, args: Vec<std::ffi::OsString>, started: &str, done: String) {
        let cli = self.0.ctx.cli();
        let this = self.clone();
        self.0.ctx.toast(started);
        run_bg(
            move || {
                let report = cli?.transfer(&args, &Cancel::new(), None, &mut |_| {})?;
                report.error().map_or(Ok(()), Err)
            },
            move |result: Result<(), CliError>| {
                match result {
                    Ok(()) => this.0.ctx.toast(&done),
                    Err(err) => this.0.ctx.toast(&util::truncate(&err.to_string(), 200)),
                }
                // (it may have taken long: the rows stay while Drive is asked)
                match this.0.stack.visible_child_name().as_deref() {
                    Some("list") => {
                        let (path, generation) = this.begin();
                        this.read(path, generation, true);
                    }
                    _ => this.reload(),
                }
            },
        );
    }

    fn download(&self, item: &Item) {
        let folder = paths::expand_tilde(&self.0.ctx.config.borrow().download_folder);
        if let Err(e) = std::fs::create_dir_all(&folder) {
            self.0.ctx.toast(&format!("Cannot use {}: {e}", folder.display()));
            return;
        }
        let args = vec!["filesystem".into(), "download".into(), "-f".into(), "rename".into(), "-d".into(), "merge".into(), item.path.clone().into(), folder.clone().into_os_string()];
        self.run_transfer(args, &format!("Downloading {}…", item.name), format!("Saved to {}", paths::display_path(&folder)));
    }

    fn upload(&self) {
        let this = self.clone();
        gtk::FileDialog::builder().title("Upload to Proton Drive").build().open_multiple(
            Some(&self.0.ctx.window),
            gio::Cancellable::NONE,
            move |result| {
                let Ok(files) = result else { return };
                let local: Vec<std::ffi::OsString> = (0..files.n_items())
                    .filter_map(|i| files.item(i).and_downcast::<gio::File>()?.path())
                    .map(|p| p.into_os_string())
                    .collect();
                if local.is_empty() {
                    return;
                }
                let count = local.len();
                let mut args: Vec<std::ffi::OsString> = vec!["filesystem".into(), "upload".into(), "-f".into(), "skip".into(), "-d".into(), "merge".into()];
                args.extend(local);
                args.push(this.0.path.borrow().clone().into());
                this.run_transfer(args, &format!("Uploading {count} file(s)…"), "Upload finished".to_string());
            },
        );
    }

    /// Shows the sign-in screen.
    fn sign_in(&self) {
        self.0.loaded.set(false);
        self.0.ctx.set_auth(Auth::SignedOut);
    }

    fn confirm(&self, heading: &str, body: &str, action: &str, run: impl Fn() + 'static) {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("go", action);
        dialog.set_response_appearance("go", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.connect_response(Some("go"), move |_, _| run());
        dialog.present(Some(&self.0.ctx.window));
    }

    fn ask_name(&self, heading: &str, placeholder: &str, initial: &str, action: &str, run: impl Fn(String) + 'static) {
        let entry = gtk::Entry::builder().placeholder_text(placeholder).text(initial).activates_default(true).build();
        let dialog = adw::AlertDialog::new(Some(heading), None);
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("go", action);
        dialog.set_response_appearance("go", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("go"));
        dialog.set_close_response("cancel");
        dialog.connect_response(Some("go"), move |_, _| {
            let name = entry.text().trim().to_string();
            if !name.is_empty() {
                run(name);
            }
        });
        dialog.present(Some(&self.0.ctx.window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, folder: bool, size: Option<u64>, modified: &str) -> Item {
        Item { name: name.into(), path: cli::join_path("/my-files", name), is_folder: folder, size, modified: modified.into(), uid: String::new() }
    }

    #[test]
    fn rows_are_built_anew_only_when_other_items_are_there() {
        // as the sync remembers a folder: no times, and no size for a file that waits
        let known = Listing { items: vec![item("Docs", true, None, ""), item("a.txt", false, Some(5), ""), item("b.txt", false, None, "")], invitations: Vec::new() };
        let mut drive = known.clone();
        drive.items[1].modified = "2026-12-01 10:00".into();
        drive.items[2].size = Some(9);
        drive.items[0].uid = "d1".into();
        assert!(known.same_rows(&drive) && known != drive);
        assert_eq!(drive.items[1].details(), "5 B · 2026-12-01 10:00");
        assert_eq!((known.items[0].details(), known.items[2].details()), ("Folder".to_string(), "—".to_string()));

        let mut renamed = drive.clone();
        renamed.items[1] = item("c.txt", false, Some(5), "");
        let mut fewer = drive.clone();
        fewer.items.pop();
        let mut became_folder = drive.clone();
        became_folder.items[1].is_folder = true;
        let mut invited = drive.clone();
        invited.invitations.push(Invitation { uid: "i".into(), name: "Shared".into(), from: None });
        for other in [&renamed, &fewer, &became_folder, &invited] {
            assert!(!known.same_rows(other));
        }
        assert_eq!((known.count(), invited.count()), ("3 item(s)".to_string(), "3 item(s) · 1 invitation".to_string()));
        assert_eq!(Listing::default().count(), "0 items");
    }

    #[test]
    fn a_kept_listing_is_read_back() {
        let listing = Listing { items: vec![item("a.txt", false, Some(5), "2026-12-01 10:00")], invitations: vec![Invitation { uid: "i".into(), name: "Shared".into(), from: Some("someone@example.com".into()) }] };
        let text = serde_json::to_string(&listing).unwrap();
        assert_eq!(serde_json::from_str::<Listing>(&text).unwrap(), listing);
    }

    #[test]
    fn items_keep_their_ids_and_sort_folders_first() {
        let nodes = serde_json::json!([
            {"uid": "f1", "type": "file", "name": {"ok": true, "value": "b.txt"}},
            {"uid": "d1", "type": "folder", "name": {"ok": true, "value": "Zeta"}},
            {"uid": "f2", "type": "file", "name": {"ok": true, "value": "A.txt"}}
        ]);
        let items = items_from(nodes.as_array().unwrap(), "/my-files/Top");
        let got: Vec<(&str, &str, &str)> = items.iter().map(|i| (i.name.as_str(), i.uid.as_str(), i.path.as_str())).collect();
        assert_eq!(got, [("Zeta", "d1", "/my-files/Top/Zeta"), ("A.txt", "f2", "/my-files/Top/A.txt"), ("b.txt", "f1", "/my-files/Top/b.txt")]);
    }
}
