//! The Share dialog of an item of My files: who it is shared with (invite
//! people by email, take their access away), its public link (make, copy,
//! remove) and Stop sharing, through the CLI's `sharing` commands.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use pds_core::cli::{self, CliError, ShareInfo, ShareRole};
use pds_core::util;

use crate::common::{run_bg, Ctx};

const ROLES: [&str; 2] = ["Can view", "Can edit"];

fn role_of(index: u32) -> ShareRole {
    if index == 1 {
        ShareRole::Editor
    } else {
        ShareRole::Viewer
    }
}

/// How a role from Drive reads in the dialog.
fn role_words(role: &str) -> &'static str {
    match role {
        "editor" => "Can edit",
        "admin" => "Can edit and share",
        "viewer" => "Can view",
        _ => "Has access",
    }
}

struct Share {
    ctx: Rc<Ctx>,
    path: String,
    people: adw::PreferencesGroup,
    link: adw::PreferencesGroup,
    stop: gtk::Button,
    busy: Cell<bool>,
    /// Rows put in the groups by the last read, taken out by the next one.
    rows: std::cell::RefCell<Vec<(adw::PreferencesGroup, gtk::Widget)>>,
}

/// Opens the Share dialog of the item at `path` (a path in My files).
pub fn show(ctx: &Rc<Ctx>, path: &str, name: &str) {
    let invite_entry = adw::EntryRow::builder().title("Email addresses, separated by commas").build();
    let invite_role = gtk::DropDown::from_strings(&ROLES);
    invite_role.set_valign(gtk::Align::Center);
    let invite = gtk::Button::builder().label("Invite").valign(gtk::Align::Center).css_classes(["suggested-action"]).build();
    invite_entry.add_suffix(&invite_role);
    invite_entry.add_suffix(&invite);
    let invite_group = adw::PreferencesGroup::builder()
        .title("Invite people")
        .description("Proton sends them an email. People without a Proton account can make a free one to open it.")
        .build();
    invite_group.add(&invite_entry);

    let people = adw::PreferencesGroup::builder().title("Who has access").build();
    let link = adw::PreferencesGroup::builder()
        .title("Public link")
        .description("Anyone who has the link can open it, without a Proton account.")
        .build();
    let stop = gtk::Button::builder().label("Stop sharing").halign(gtk::Align::Center).css_classes(["destructive-action", "pill"]).visible(false).build();

    let page = adw::PreferencesPage::new();
    page.add(&invite_group);
    page.add(&people);
    page.add(&link);
    let stop_group = adw::PreferencesGroup::new();
    stop_group.add(&stop);
    page.add(&stop_group);

    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    let dialog = adw::Dialog::builder().title(format!("Share “{name}”")).content_width(560).content_height(620).child(&view).build();

    let share = Rc::new(Share { ctx: ctx.clone(), path: path.to_string(), people, link, stop: stop.clone(), busy: Cell::new(false), rows: Default::default() });

    {
        let (share, entry, role) = (share.clone(), invite_entry.clone(), invite_role.clone());
        let go = move || {
            let emails: Vec<String> = entry.text().split([',', ';', ' ', '\n']).map(str::trim).filter(|e| !e.is_empty()).map(str::to_string).collect();
            if emails.is_empty() {
                return;
            }
            if let Some(bad) = emails.iter().find(|e| !cli::is_email(e)) {
                share.ctx.toast(&format!("Not an email address: {bad}"));
                return;
            }
            let count = emails.len();
            let role = role_of(role.selected());
            let path = share.path.clone();
            let entry = entry.clone();
            share.run(if count == 1 { "Invitation sent" } else { "Invitations sent" }, move |cli| cli.sharing_invite(&path, &emails, role), move || entry.set_text(""));
        };
        let go = Rc::new(go);
        let g = go.clone();
        invite.connect_clicked(move |_| g());
        invite_entry.connect_entry_activated(move |_| go());
    }
    {
        let share2 = share.clone();
        let dialog2 = dialog.clone();
        stop.connect_clicked(move |_| {
            let alert = adw::AlertDialog::new(Some("Stop sharing?"), Some("Everyone loses access, and the public link stops working. The item stays in your Drive."));
            alert.add_response("cancel", "Cancel");
            alert.add_response("go", "Stop sharing");
            alert.set_response_appearance("go", adw::ResponseAppearance::Destructive);
            alert.set_default_response(Some("cancel"));
            alert.set_close_response("cancel");
            let share = share2.clone();
            alert.connect_response(Some("go"), move |_, _| {
                let path = share.path.clone();
                share.run("Stopped sharing", move |cli| cli.sharing_stop(&path), || {});
            });
            alert.present(Some(&dialog2));
        });
    }

    share.read();
    dialog.present(Some(&ctx.window));
}

impl Share {
    /// Asks Drive who has access, and shows it.
    fn read(self: &Rc<Self>) {
        let cli = self.ctx.cli();
        let path = self.path.clone();
        let this = self.clone();
        this.show_rows(None, Some("Reading…"));
        run_bg(
            move || cli.and_then(|cli| cli.sharing_status(&path)),
            move |result: Result<ShareInfo, CliError>| match result {
                Ok(info) => this.show_rows(Some(&info), None),
                Err(err) => this.show_rows(None, Some(&util::truncate(&err.to_string(), 300))),
            },
        );
    }

    /// Runs one sharing command, then says `done` and reads again.
    fn run(self: &Rc<Self>, done: &'static str, op: impl FnOnce(&cli::Cli) -> Result<(), CliError> + Send + 'static, after: impl FnOnce() + 'static) {
        if self.busy.replace(true) {
            return;
        }
        let cli = self.ctx.cli();
        let this = self.clone();
        run_bg(
            move || cli.and_then(|cli| op(&cli)),
            move |result| {
                this.busy.set(false);
                match result {
                    Ok(()) => {
                        this.ctx.toast(done);
                        after();
                    }
                    Err(err) => this.ctx.toast(&util::truncate(&err.to_string(), 200)),
                }
                this.read();
            },
        );
    }

    fn add_row(&self, group: &adw::PreferencesGroup, row: &impl IsA<gtk::Widget>) {
        group.add(row);
        self.rows.borrow_mut().push((group.clone(), row.clone().upcast()));
    }

    fn show_rows(self: &Rc<Self>, info: Option<&ShareInfo>, note: Option<&str>) {
        for (group, row) in self.rows.borrow_mut().drain(..) {
            group.remove(&row);
        }
        self.stop.set_visible(info.is_some_and(ShareInfo::is_shared));
        let Some(info) = info else {
            let row = adw::ActionRow::builder().title(note.unwrap_or("")).build();
            self.add_row(&self.people, &row);
            return;
        };

        if info.people.is_empty() {
            self.add_row(&self.people, &adw::ActionRow::builder().title("Only you").build());
        }
        for person in &info.people {
            let subtitle = if person.pending { format!("{} · invited, not accepted yet", role_words(&person.role)) } else { role_words(&person.role).to_string() };
            let row = adw::ActionRow::builder().title(gtk::glib::markup_escape_text(&person.email)).subtitle(subtitle).build();
            let remove = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text(if person.pending { "Withdraw the invitation" } else { "Take away access" })
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let (this, email) = (self.clone(), person.email.clone());
            remove.connect_clicked(move |_| {
                let (path, email) = (this.path.clone(), email.clone());
                this.run("Access removed", move |cli| cli.sharing_remove(&path, &email), || {});
            });
            row.add_suffix(&remove);
            self.add_row(&self.people, &row);
        }

        match &info.link {
            Some(link) => {
                let mut subtitle = vec![role_words(&link.role).to_string()];
                if link.has_password {
                    subtitle.push("with a password".to_string());
                }
                if !link.expires.is_empty() {
                    subtitle.push(format!("until {}", link.expires.split('T').next().unwrap_or(&link.expires)));
                }
                let row = adw::ActionRow::builder()
                    .title(gtk::glib::markup_escape_text(&link.url))
                    .title_lines(1)
                    .subtitle(subtitle.join(" · "))
                    .build();
                let copy = gtk::Button::builder().icon_name("edit-copy-symbolic").tooltip_text("Copy the link").valign(gtk::Align::Center).css_classes(["flat"]).build();
                let (url, ctx) = (link.url.clone(), self.ctx.clone());
                copy.connect_clicked(move |button| {
                    button.clipboard().set_text(&url);
                    ctx.toast("Link copied");
                });
                let remove = gtk::Button::builder().icon_name("user-trash-symbolic").tooltip_text("Remove the link").valign(gtk::Align::Center).css_classes(["flat"]).build();
                let this = self.clone();
                remove.connect_clicked(move |_| {
                    let path = this.path.clone();
                    this.run("Public link removed", move |cli| cli.sharing_remove_url(&path), || {});
                });
                row.add_suffix(&copy);
                row.add_suffix(&remove);
                self.add_row(&self.link, &row);
            }
            None => {
                let row = adw::ActionRow::builder().title("No public link").build();
                let role = gtk::DropDown::from_strings(&ROLES);
                role.set_valign(gtk::Align::Center);
                let make = gtk::Button::builder().label("Create link").valign(gtk::Align::Center).build();
                let (this, chosen) = (self.clone(), role.clone());
                make.connect_clicked(move |_| {
                    let (path, role) = (this.path.clone(), role_of(chosen.selected()));
                    this.run("Public link created", move |cli| cli.sharing_set_url(&path, role), || {});
                });
                row.add_suffix(&role);
                row.add_suffix(&make);
                self.add_row(&self.link, &row);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_read_as_words() {
        assert_eq!(role_of(0), ShareRole::Viewer);
        assert_eq!(role_of(1), ShareRole::Editor);
        assert_eq!(role_words("editor"), "Can edit");
        assert_eq!(role_words("viewer"), "Can view");
        assert_eq!(role_words("something"), "Has access");
    }
}
