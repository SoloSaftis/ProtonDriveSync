//! A simple browser for My files, Shared with me and Trash, through the
//! official CLI. Actions and wording follow VoxHash's proton-drive-desktop.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::Value;

use pds_core::cli::{self, Cancel, Cli, CliError};
use pds_core::file_status;
use pds_core::{paths, util};

use crate::common::{self, run_bg, Auth, Ctx};

#[derive(Debug, Clone)]
struct Item {
    name: String,
    path: String,
    is_folder: bool,
    size: Option<u64>,
    modified: String,
}

pub const SHARED_ROOT: &str = "/shared-with-me";

/// A pending invitation to someone else's share.
#[derive(Debug, Clone)]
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
            }
        })
        .collect();
    items.sort_by_key(|i| (!i.is_folder, i.name.to_lowercase()));
    items
}

struct Inner {
    ctx: Rc<Ctx>,
    root: &'static str,
    path: RefCell<String>,
    loaded: Cell<bool>,
    widget: gtk::Box,
    stack: gtk::Stack,
    list: gtk::ListBox,
    back: gtk::Button,
    crumb: gtk::Label,
    footer: gtk::Label,
    error: adw::StatusPage,
    sign_in: gtk::Button,
    /// My files: each item's row, status icon and details, for its sync status.
    status_rows: RefCell<Vec<StatusRow>>,
    checking: Cell<bool>,
}

struct StatusRow {
    path: String,
    row: adw::ActionRow,
    icon: gtk::Image,
    details: String,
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
            ("Nothing shared with you", "Pending invitations from proton-drive invitation list appear here. Share your own files from My files.")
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
            widget,
            stack,
            list,
            back,
            crumb,
            footer,
            error,
            sign_in,
            status_rows: RefCell::new(Vec::new()),
            checking: Cell::new(false),
        }));
        if root == "/my-files" {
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
        refresh.connect_clicked(move |_| b.load());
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

    pub fn ensure_loaded(&self) {
        if !self.0.loaded.replace(true) {
            self.load();
        }
    }

    fn go(&self, path: String) {
        *self.0.path.borrow_mut() = path;
        self.load();
    }

    fn load(&self) {
        let inner = &self.0;
        let path = inner.path.borrow().clone();
        inner.back.set_sensitive(path != inner.root);
        inner.crumb.set_text(&path);
        inner.footer.set_text("");
        inner.stack.set_visible_child_name("loading");
        let cli = inner.ctx.cli();
        let this = self.clone();
        let listed = path.clone();
        run_bg(
            move || {
                let cli = cli?;
                let nodes = cli.list(&path)?;
                // pending invitations are listed above what is already shared
                let invitations = if path == SHARED_ROOT { cli.invitation_list()? } else { Vec::new() };
                Ok((nodes, invitations))
            },
            move |result: Result<(Vec<Value>, Vec<Value>), CliError>| {
                if *this.0.path.borrow() != listed {
                    return; // the user has moved on
                }
                match result {
                    Ok((nodes, invitations)) => this.show_items(items_from(&nodes, &listed), invitations_from(&invitations)),
                    Err(err) => this.show_error(&err),
                }
            },
        );
    }

    fn show_error(&self, err: &CliError) {
        let inner = &self.0;
        let signed_out = *err == CliError::NotLoggedIn;
        if signed_out {
            self.sign_in();
        }
        inner.error.set_title(if signed_out { "Sign in required" } else { "Could not read Proton Drive" });
        inner.error.set_description(Some(&glib::markup_escape_text(&if signed_out {
            "Sign in to see your files.".to_string()
        } else {
            util::truncate(&err.to_string(), 500)
        })));
        inner.sign_in.set_visible(signed_out);
        inner.stack.set_visible_child_name("error");
    }

    fn show_items(&self, items: Vec<Item>, invitations: Vec<Invitation>) {
        let inner = &self.0;
        inner.list.remove_all();
        if items.is_empty() && invitations.is_empty() {
            inner.footer.set_text("0 items");
            inner.stack.set_visible_child_name("empty");
            return;
        }
        for invite in &invitations {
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
        let with_status = inner.root == "/my-files";
        let mut status_rows = Vec::new();
        for item in &items {
            let subtitle = if item.is_folder {
                "Folder".to_string()
            } else {
                [util::format_size(item.size), item.modified.clone()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
            };
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&item.name))
                .subtitle(subtitle)
                .title_lines(1)
                .build();
            let icon = if item.is_folder { gtk::Image::from_icon_name("folder") } else { gtk::Image::from_gicon(&common::file_icon(&item.name)) };
            icon.set_pixel_size(24);
            row.add_prefix(&icon);
            if with_status {
                let status = gtk::Image::builder().pixel_size(16).valign(gtk::Align::Center).css_classes(["pd-file-status"]).build();
                row.add_suffix(&status);
                status_rows.push(StatusRow { path: item.path.clone(), row: row.clone(), icon: status, details: row.subtitle().map(|s| s.to_string()).unwrap_or_default() });
            }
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
        *inner.status_rows.borrow_mut() = status_rows;
        if with_status {
            self.check_status();
        }
        inner.footer.set_text(&match invitations.len() {
            0 => format!("{} item(s)", items.len()),
            1 => format!("{} item(s) · 1 invitation", items.len()),
            n => format!("{} item(s) · {n} invitations", items.len()),
        });
        inner.stack.set_visible_child_name("list");
    }

    /// Reads the sync status of the listed items in the background (folders
    /// are scanned below) and shows it on their rows.
    fn check_status(&self) {
        let inner = &self.0;
        if inner.checking.replace(true) {
            return;
        }
        let wanted: Vec<String> = inner.status_rows.borrow().iter().map(|r| r.path.clone()).collect();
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
                for row in this.0.status_rows.borrow().iter() {
                    let Some((_, status)) = found.iter().find(|(path, _)| *path == row.path) else { continue };
                    let (icon, words) = status.describe();
                    row.icon.set_icon_name(Some(icon));
                    row.icon.set_tooltip_text(Some(words));
                    let subtitle = if row.details.is_empty() { words.to_string() } else { format!("{words} · {}", row.details) };
                    row.row.set_subtitle(&glib::markup_escape_text(&subtitle));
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
                this.load();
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
                this.load();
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
