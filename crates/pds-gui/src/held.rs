//! Files that wait for the person's decision: a notice on the Activity
//! page asks what to do with them, and a dialog lists them one by one.
//! There are two kinds (see [`Kind`]), each with a notice of its own:
//! files that are here and no longer on Proton Drive, and files that were
//! deleted here and are still on Proton Drive. Nothing is removed, fetched
//! or uploaded here: the answer is noted, and the next sync carries it out.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use pds_core::config::Config;
use pds_core::links::{self, Decision, HeldItem};
use pds_core::{engine, paths, util};

use crate::common::{self, Ctx};
use crate::{actions, sync_page};

/// Paths named in the notice itself; the dialog lists all of them.
const NAMED: usize = 3;

/// What is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Here, and no longer on Proton Drive: move it to the trash here, or
    /// keep it and upload it again?
    NotOnDrive,
    /// Deleted here, and still on Proton Drive (more at once than the limit
    /// in the settings): move it to Drive's trash, or get it back?
    GoneHere,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::NotOnDrive, Kind::GoneHere];

    fn has(self, item: &HeldItem) -> bool {
        item.gone_here == (self == Kind::GoneHere)
    }

    /// The part of `held` that is of this kind.
    pub fn of(self, held: &[HeldView]) -> Vec<HeldView> {
        held.iter()
            .map(|view| HeldView { pair: view.pair.clone(), local: view.local.clone(), items: view.items.iter().filter(|item| self.has(item)).cloned().collect() })
            .filter(|view| !view.items.is_empty())
            .collect()
    }

    /// The words on the button for each answer: (keep, remove).
    fn answers(self) -> (&'static str, &'static str) {
        match self {
            Kind::NotOnDrive => ("Keep and upload again", "Move to the trash"),
            Kind::GoneHere => ("Get back from Proton Drive", "Move to Proton Drive’s trash"),
        }
    }
}

/// What waits for a decision in one synced folder.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HeldView {
    pub pair: String,
    pub local: PathBuf,
    pub items: Vec<HeldItem>,
}

/// What waits for a decision, for each synced folder that has any.
pub fn read(config: &Config) -> Vec<HeldView> {
    config
        .enabled_pairs()
        .filter(|pair| config.follows_changes(pair))
        .map(|pair| HeldView { pair: pair.id.clone(), local: pair.local_path(), items: links::undecided(&pair.state_dir()) })
        .filter(|view| !view.items.is_empty())
        .collect()
}

impl HeldView {
    /// How many files wait (a folder counts with the files in it).
    pub fn files(&self) -> u64 {
        self.items.iter().map(|item| item.files.max(1)).sum()
    }
}

fn files(held: &[HeldView]) -> u64 {
    held.iter().map(HeldView::files).sum()
}

fn title(held: &[HeldView], kind: Kind) -> String {
    match (kind, files(held)) {
        (Kind::NotOnDrive, 1) => "1 file is no longer on Proton Drive".to_string(),
        (Kind::NotOnDrive, n) => format!("{n} files are no longer on Proton Drive"),
        (Kind::GoneHere, 1) => "1 file was deleted on this computer".to_string(),
        (Kind::GoneHere, n) => format!("{n} files were deleted on this computer"),
    }
}

fn explanation(held: &[HeldView], kind: Kind) -> String {
    let one = files(held) == 1;
    let mut text = match (kind, one) {
        (Kind::NotOnDrive, true) => "It is here, but not on Proton Drive any more: most likely it was deleted there, on the web or from another device. \
             Nothing happens to it until you choose: move it to the trash here as well, or keep it and upload it again."
            .to_string(),
        (Kind::NotOnDrive, false) => "They are here, but not on Proton Drive any more: most likely they were deleted there, on the web or from another device. \
             Nothing happens to them until you choose: move them to the trash here as well, or keep them and upload them again."
            .to_string(),
        (Kind::GoneHere, true) => "It is gone from this computer and still on Proton Drive, and it is asked about first \
             (see “Ask before moving more files than this to the trash” in the settings). \
             Nothing happens to it until you choose: move it to Proton Drive’s trash as well, from where you can put it back, or get it back from Proton Drive."
            .to_string(),
        (Kind::GoneHere, false) => "They are gone from this computer and still on Proton Drive, and so many at once are asked about first \
             (see “Ask before moving more files than this to the trash” in the settings). \
             Nothing happens to them until you choose: move them to Proton Drive’s trash as well, from where you can put them back, or get them back from Proton Drive."
            .to_string(),
    };
    let all: Vec<(&HeldView, &HeldItem)> = held.iter().flat_map(|view| view.items.iter().map(move |item| (view, item))).collect();
    for (view, item) in all.iter().take(NAMED) {
        text.push_str(&format!("\n• {}", paths::display_path(&view.local.join(&item.path))));
        if item.dir {
            text.push_str(&format!(" (folder, {} files)", item.files));
        }
    }
    if all.len() > NAMED {
        text.push_str(&format!("\n… and {} more", all.len() - NAMED));
    }
    text
}

/// Notes the decision for the items given (as they were shown) and returns
/// for how many it was noted.
fn decide(ctx: &Ctx, held: &[HeldView], decision: Decision) -> usize {
    let mut count = 0;
    for view in held {
        let only: Vec<String> = view.items.iter().map(|item| item.path.clone()).collect();
        match links::decide(&paths::pair_state_dir(&view.pair), decision, &only) {
            Ok(noted) => count += noted,
            Err(err) => ctx.toast(&format!("Could not note your decision: {err}")),
        }
    }
    count
}

/// After a decision was noted: says what happens, and starts the sync that
/// carries it out (unless one is running, or syncing is paused).
fn carry_out(ctx: &Ctx, kind: Kind, decision: Option<Decision>) {
    let what = match (kind, decision) {
        (Kind::NotOnDrive, Some(Decision::Remove)) => "Moved to the trash",
        (Kind::NotOnDrive, Some(Decision::Keep)) => "Kept, and uploaded again",
        (Kind::GoneHere, Some(Decision::Remove)) => "Moved to Proton Drive’s trash",
        (Kind::GoneHere, Some(Decision::Keep)) => "Fetched from Proton Drive again",
        (_, None) => "Carried out",
    };
    let paused = Config::load().paused;
    let when = if paused {
        "when syncing is resumed"
    } else if engine::is_running(&paths::state_dir()) {
        "by the next sync"
    } else {
        match actions::sync_now() {
            Ok(()) => "by the sync that starts now",
            Err(_) => "by the next sync",
        }
    };
    ctx.toast(&format!("{what} {when}."));
    sync_page::request_refresh();
}

/// A notice on the Activity page, about what waits of one kind.
pub struct Notice {
    pub widget: gtk::Box,
    kind: Kind,
    title: gtk::Label,
    text: gtk::Label,
    shown: RefCell<Vec<HeldView>>,
}

impl Notice {
    pub fn new(ctx: &Rc<Ctx>, kind: Kind) -> Rc<Notice> {
        let widget = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).visible(false).css_classes(["pd-notice"]).build();
        let title = gtk::Label::builder().xalign(0.0).css_classes(["heading"]).build();
        let text = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build();
        let list = gtk::Button::builder().label("Show the list…").css_classes(["flat"]).build();
        let keep = gtk::Button::builder().label(kind.answers().0).build();
        let remove = gtk::Button::builder().label(kind.answers().1).build();
        let buttons = gtk::Box::builder().spacing(8).halign(gtk::Align::End).build();
        buttons.append(&list);
        buttons.append(&keep);
        buttons.append(&remove);
        widget.append(&title);
        widget.append(&text);
        widget.append(&buttons);
        let notice = Rc::new(Notice { widget, kind, title, text, shown: RefCell::new(Vec::new()) });
        for (button, decision) in [(&keep, Decision::Keep), (&remove, Decision::Remove)] {
            let (ctx, notice) = (ctx.clone(), notice.clone());
            button.connect_clicked(move |_| {
                let held = notice.shown.borrow().clone();
                let go = {
                    let (ctx, held) = (ctx.clone(), held.clone());
                    move || {
                        if decide(&ctx, &held, decision) > 0 {
                            carry_out(&ctx, kind, Some(decision));
                        }
                        sync_page::request_refresh();
                    }
                };
                // several at once go to the trash only after a second look
                if decision == Decision::Remove && files(&held) > 1 {
                    confirm_removal(&ctx, &held, kind, go);
                } else {
                    go();
                }
            });
        }
        {
            let (ctx, notice) = (ctx.clone(), notice.clone());
            list.connect_clicked(move |_| show_list(&ctx, &notice.shown.borrow(), kind));
        }
        notice
    }

    /// Shows what waits now of the notice's kind (`held`: everything that
    /// waits); hidden when nothing does.
    pub fn show(&self, held: &[HeldView]) {
        let held = self.kind.of(held);
        if *self.shown.borrow() != held {
            if !held.is_empty() {
                self.title.set_label(&title(&held, self.kind));
                self.text.set_label(&explanation(&held, self.kind));
            }
            self.widget.set_visible(!held.is_empty());
            *self.shown.borrow_mut() = held;
            return;
        }
        self.widget.set_visible(!held.is_empty());
    }
}

/// Asks once more before everything that waits goes to the trash.
fn confirm_removal(ctx: &Rc<Ctx>, held: &[HeldView], kind: Kind, go: impl Fn() + 'static) {
    let count = match files(held) {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
    };
    let body = match kind {
        Kind::NotOnDrive => format!(
            "{count} that are here and no longer on Proton Drive are moved to the trash of this computer, each only if it did not change \
             since. You can put them back from the trash. “Show the list…” lets you decide about each one instead."
        ),
        Kind::GoneHere => format!(
            "{count} that were deleted on this computer are moved to Proton Drive’s trash, each only if Proton Drive still has it as it was here. \
             Nothing is deleted for good: you can put them back from the Trash page. “Show the list…” lets you decide about each one instead."
        ),
    };
    let heading = match kind {
        Kind::NotOnDrive => "Move all of them to the trash?",
        Kind::GoneHere => "Move all of them to Proton Drive’s trash?",
    };
    let dialog = adw::AlertDialog::new(Some(heading), Some(&body));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", kind.answers().1);
    dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "remove" {
            go();
        }
    });
    dialog.present(Some(&ctx.window));
}

/// One line about a held item, below its name.
fn about(item: &HeldItem) -> String {
    let folder = match links::parent_of(&item.path) {
        "" => "in the synced folder itself".to_string(),
        folder => format!("in {folder}"),
    };
    if item.gone_here {
        match item.dir {
            true => format!("Folder with {} files, {folder} · deleted here, still on Proton Drive", item.files),
            false => format!("{folder} · deleted here, still on Proton Drive"),
        }
    } else if item.dir {
        format!("Folder with {} files, {folder} · deleted on Proton Drive", item.files)
    } else if item.proven {
        format!("{folder} · deleted on Proton Drive")
    } else {
        format!("{folder} · {} · last changed {}", util::format_size(Some(item.size)), common::local_time(item.mtime / 1_000_000_000))
    }
}

/// The dialog that lists everything that waits of one kind, to decide
/// about each.
pub fn show_list(ctx: &Rc<Ctx>, held: &[HeldView], kind: Kind) {
    let held = &kind.of(held);
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let decided = Rc::new(Cell::new(false));
    for view in held {
        for item in &view.items {
            let full = view.local.join(&item.path);
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(links::name_of(&item.path)))
                .subtitle(glib::markup_escape_text(&about(item)))
                .title_lines(2)
                .subtitle_lines(2)
                .tooltip_text(paths::display_path(&full))
                .build();
            let open = common::icon_button("folder-open-symbolic", "Open the folder it is in");
            let parent = full.parent().map(PathBuf::from).unwrap_or_default();
            open.connect_clicked(move |_| common::open_path(&parent));
            let (keep_label, keep_tip, remove_tip) = match kind {
                Kind::NotOnDrive => ("Keep", "Keep it here and upload it again", "Move it to the trash here"),
                Kind::GoneHere => ("Get back", "Fetch it from Proton Drive again", "Move it to Proton Drive’s trash"),
            };
            let keep = gtk::Button::builder().label(keep_label).valign(gtk::Align::Center).tooltip_text(keep_tip).build();
            let remove = gtk::Button::builder().label("Trash").valign(gtk::Align::Center).tooltip_text(remove_tip).build();
            row.add_suffix(&open);
            row.add_suffix(&keep);
            row.add_suffix(&remove);
            for (button, decision) in [(&keep, Decision::Keep), (&remove, Decision::Remove)] {
                let one = vec![HeldView { pair: view.pair.clone(), local: view.local.clone(), items: vec![item.clone()] }];
                let (ctx, row, keep, remove, decided) = (ctx.clone(), row.clone(), keep.clone(), remove.clone(), decided.clone());
                button.connect_clicked(move |_| {
                    if decide(&ctx, &one, decision) == 0 {
                        return;
                    }
                    decided.set(true);
                    keep.set_sensitive(false);
                    remove.set_sensitive(false);
                    row.set_subtitle(match (kind, decision) {
                        (Kind::NotOnDrive, Decision::Remove) => "Is moved to the trash by the next sync",
                        (Kind::NotOnDrive, Decision::Keep) => "Stays here, and is uploaded again by the next sync",
                        (Kind::GoneHere, Decision::Remove) => "Is moved to Proton Drive’s trash by the next sync",
                        (Kind::GoneHere, Decision::Keep) => "Is fetched from Proton Drive again by the next sync",
                    });
                });
            }
            list.append(&row);
        }
    }
    let scroll = gtk::ScrolledWindow::builder().child(&list).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).build();
    let body = gtk::Label::builder()
        .label(match kind {
            Kind::NotOnDrive => {
                "These are here, but not on Proton Drive any more. “Trash” moves one to the trash of this computer, from where \
                 you can put it back; “Keep” leaves it here and uploads it to Proton Drive again. What you do not decide about \
                 stays as it is."
            }
            Kind::GoneHere => {
                "These were deleted on this computer, and are still on Proton Drive. “Trash” moves one to Proton Drive’s trash, from where \
                 you can put it back; “Get back” fetches it from Proton Drive again. What you do not decide about \
                 stays as it is."
            }
        })
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(14).margin_top(6).margin_bottom(18).margin_start(18).margin_end(18).build();
    content.append(&body);
    content.append(&scroll);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&content));
    let dialog = adw::Dialog::builder().title(title(held, kind)).content_width(720).content_height(520).child(&view).build();
    let ctx2 = ctx.clone();
    dialog.connect_closed(move |_| {
        if decided.get() {
            carry_out(&ctx2, kind, None);
        }
        sync_page::request_refresh();
    });
    dialog.present(Some(&ctx.window));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_notice_says() {
        let file = |path: &str| HeldItem { path: path.into(), files: 1, size: 2048, mtime: 1_800_000_000_000_000_000, ..HeldItem::default() };
        let one = vec![HeldView { pair: "default".into(), local: PathBuf::from("/data/Drive"), items: vec![file("Docs/gone.txt")] }];
        assert_eq!(title(&one, Kind::NotOnDrive), "1 file is no longer on Proton Drive");
        let text = explanation(&one, Kind::NotOnDrive);
        assert!(text.starts_with("It is here, but not on Proton Drive any more") && text.ends_with("\n• /data/Drive/Docs/gone.txt"), "{text}");
        assert!(about(&one[0].items[0]).starts_with("in Docs · 2.0 KB · last changed 20"), "{}", about(&one[0].items[0]));
        assert!(about(&file("top.txt")).starts_with("in the synced folder itself · "));

        let folder = HeldItem { path: "Old".into(), dir: true, files: 40, proven: true, ..HeldItem::default() };
        let many = vec![
            HeldView { pair: "default".into(), local: PathBuf::from("/data/Drive"), items: vec![file("a"), folder.clone(), file("b")] },
            HeldView { pair: "second".into(), local: PathBuf::from("/data/Second"), items: vec![file("c")] },
        ];
        assert_eq!(title(&many, Kind::NotOnDrive), "43 files are no longer on Proton Drive");
        let text = explanation(&many, Kind::NotOnDrive);
        assert!(text.contains("\n• /data/Drive/Old (folder, 40 files)") && text.ends_with("\n… and 1 more"), "{text}");
        assert_eq!(about(&folder), "Folder with 40 files, in the synced folder itself · deleted on Proton Drive");
        assert_eq!(about(&HeldItem { path: "x/y.txt".into(), proven: true, files: 1, ..HeldItem::default() }), "in x · deleted on Proton Drive");
    }

    #[test]
    fn what_was_deleted_here_is_asked_about_apart() {
        let file = |path: &str| HeldItem { path: path.into(), files: 1, size: 2048, mtime: 1_800_000_000_000_000_000, ..HeldItem::default() };
        let gone = |path: &str| HeldItem { path: path.into(), files: 1, gone_here: true, ..HeldItem::default() };
        let album = HeldItem { path: "Album".into(), dir: true, files: 120, gone_here: true, ..HeldItem::default() };
        let all = vec![
            HeldView { pair: "default".into(), local: PathBuf::from("/data/Drive"), items: vec![file("a"), gone("Docs/b.txt"), album.clone()] },
            HeldView { pair: "second".into(), local: PathBuf::from("/data/Second"), items: vec![file("c")] },
        ];
        let (there, here) = (Kind::NotOnDrive.of(&all), Kind::GoneHere.of(&all));
        assert_eq!((there.len(), files(&there)), (2, 2));
        assert_eq!((here.len(), files(&here)), (1, 121));
        assert_eq!(title(&here, Kind::GoneHere), "121 files were deleted on this computer");
        let text = explanation(&here, Kind::GoneHere);
        assert!(text.starts_with("They are gone from this computer and still on Proton Drive") && text.ends_with("\n• /data/Drive/Album (folder, 120 files)"), "{text}");
        assert_eq!(title(&Kind::GoneHere.of(&all[..1])[..], Kind::GoneHere), "121 files were deleted on this computer");
        assert_eq!(about(&gone("Docs/b.txt")), "in Docs · deleted here, still on Proton Drive");
        assert_eq!(about(&album), "Folder with 120 files, in the synced folder itself · deleted here, still on Proton Drive");
        assert!(Kind::GoneHere.of(&there).is_empty() && Kind::NotOnDrive.of(&here).is_empty());
    }
}
