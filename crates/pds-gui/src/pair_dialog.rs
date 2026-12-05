//! Dialog to add, change or remove a synced folder pair.

use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;

use pds_core::config::{Direction, Pair, REMOTE_ROOT};
use pds_core::{engine, paths};

use crate::common::Ctx;
use crate::sync_page;

const DIRECTIONS: [(Direction, &str); 3] = [
    (Direction::Both, "Both ways"),
    (Direction::UploadOnly, "Upload only (local → Drive)"),
    (Direction::DownloadOnly, "Download only (Drive → local)"),
];

/// `pair_id`: the pair to change, or `None` to add one.
pub fn show(ctx: &Rc<Ctx>, pair_id: Option<&str>) {
    if engine::is_running(&paths::state_dir()) {
        ctx.toast("A sync is running. Stop it, or wait until it is done, before changing folders.");
        return;
    }
    let existing: Option<Pair> = pair_id.and_then(|id| ctx.config.borrow().pairs.iter().find(|p| p.id == id).cloned());
    let pair = existing.clone().unwrap_or_default();

    let local_row = adw::EntryRow::builder().title("Local folder").text(pair.local.as_str()).build();
    let choose = gtk::Button::builder().label("Choose…").valign(gtk::Align::Center).build();
    local_row.add_suffix(&choose);
    let remote_row = adw::EntryRow::builder().title("Drive folder (/my-files or a folder in it)").text(pair.remote.as_str()).build();
    let direction_row = adw::ComboRow::builder()
        .title("Direction")
        .model(&gtk::StringList::new(&DIRECTIONS.map(|(_, label)| label)))
        .selected(DIRECTIONS.iter().position(|(d, _)| *d == pair.direction).unwrap_or(0) as u32)
        .build();
    let exclude_row = adw::EntryRow::builder()
        .title("Names to skip, separated by commas (e.g. node_modules, *.iso)")
        .text(pair.exclude.join(", "))
        .build();
    let enabled_row = adw::SwitchRow::builder().title("Sync this folder").active(pair.enabled).build();
    let group = adw::PreferencesGroup::new();
    for row in [local_row.upcast_ref::<gtk::Widget>(), remote_row.upcast_ref(), direction_row.upcast_ref(), exclude_row.upcast_ref(), enabled_row.upcast_ref()] {
        group.add(row);
    }

    {
        let (ctx, local_row) = (ctx.clone(), local_row.clone());
        choose.connect_clicked(move |_| {
            let local_row = local_row.clone();
            gtk::FileDialog::builder().title("Folder to sync").build().select_folder(
                Some(&ctx.window),
                gio::Cancellable::NONE,
                move |result| {
                    if let Some(path) = result.ok().and_then(|file| file.path()) {
                        local_row.set_text(&path.display().to_string());
                    }
                },
            );
        });
    }

    let body = if existing.is_some() {
        "Removing a folder from this list only stops syncing it. No files are deleted, here or on Drive."
    } else {
        "Files already in the local folder are uploaded to the Drive folder, and files in the \
         Drive folder are downloaded. A Drive folder that does not exist yet is created."
    };
    let heading = if existing.is_some() { "Synced folder" } else { "Add a folder to sync" };
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.set_extra_child(Some(&group));
    dialog.set_content_width(560);
    dialog.add_response("cancel", "Cancel");
    if existing.is_some() {
        dialog.add_response("remove", "Stop syncing this folder");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    }
    dialog.add_response("save", "Save");
    dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("save"));
    dialog.set_close_response("cancel");

    let ctx2 = ctx.clone();
    dialog.connect_response(None, move |_, response| {
        let ctx = &ctx2;
        let old_id = existing.as_ref().map(|p| p.id.clone());
        match response {
            "remove" => {
                if let Some(id) = &old_id {
                    ctx.update_config(|c| c.pairs.retain(|p| &p.id != id));
                    // `normalize` puts the original pair back when none is left;
                    // only forget the state if the pair is really gone
                    if !ctx.config.borrow().pairs.iter().any(|p| &p.id == id) {
                        engine::forget_pair_state(&paths::state_dir(), id);
                        if let Some(old) = &existing {
                            pds_core::recent::forget_below(&paths::state_dir(), &old.local_path());
                        }
                        ctx.toast("The folder is no longer synced. Its files were left as they are.");
                    } else {
                        ctx.toast("The last folder cannot be removed. Turn off “Sync this folder” instead.");
                    }
                }
            }
            "save" => {
                let local = local_row.text().trim().to_string();
                if local.is_empty() {
                    ctx.toast("Choose a local folder.");
                    return;
                }
                let typed_remote = remote_row.text().trim().to_string();
                let remote = pds_core::config::normalize_remote(&typed_remote);
                if !typed_remote.is_empty() && remote == REMOTE_ROOT && typed_remote.trim_matches('/') != "my-files" {
                    ctx.toast("The Drive folder must be /my-files or a folder inside it. Nothing was changed.");
                    return;
                }
                let new_pair = Pair {
                    id: old_id.clone().unwrap_or_default(),
                    enabled: enabled_row.is_active(),
                    local,
                    remote,
                    direction: DIRECTIONS[(direction_row.selected() as usize).min(2)].0,
                    exclude: exclude_row.text().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
                };
                // try the change on a copy first
                let mut trial = pds_core::config::Config::load();
                match &old_id {
                    Some(id) => {
                        if let Some(slot) = trial.pairs.iter_mut().find(|p| &p.id == id) {
                            *slot = new_pair.clone();
                        }
                    }
                    None => trial.pairs.push(new_pair.clone()),
                }
                trial.normalize();
                if let Err(problem) = trial.check_pairs() {
                    ctx.toast(&format!("{problem} Nothing was changed."));
                    return;
                }
                ctx.update_config(|c| *c = trial);
                ctx.toast("Saved. The change applies from the next sync.");
            }
            _ => {}
        }
        sync_page::request_refresh();
    });
    dialog.present(Some(&ctx.window));
}
