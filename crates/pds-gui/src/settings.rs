//! The Settings page.

use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;

use pds_core::cli::{self, CliError};
use pds_core::config::{TitleBar, INTERVAL_MINUTES_MAX, INTERVAL_MINUTES_MIN, REMOVAL_LIMIT_MAX};
use pds_core::{events, paths, systemd};

use crate::common::{self, run_bg, Auth, Ctx};
use crate::{actions, signin};

/// Rewrites the timer after a change, if the background sync is on.
fn apply_timer(ctx: &Ctx, enabled: bool) {
    let interval = ctx.config.borrow().interval_minutes;
    let result = if enabled { systemd::install_units(&actions::sync_program(), interval) } else { systemd::remove_units() };
    if let Err(e) = result {
        ctx.toast(&format!("systemd: {e}"));
    }
}

/// How changes on Proton Drive are found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveChanges {
    /// No events helper is installed.
    NoHelper,
    /// One is installed and not used.
    Off,
    /// It is used, and not signed in.
    SignedOut,
    /// It is used and Drive answers it.
    On,
    /// It is used, and could not ask Drive just now.
    Unreachable,
}

impl DriveChanges {
    /// Asks the helper; takes a second or so.
    fn read(events_path: &str) -> DriveChanges {
        match events::Helper::find(events_path) {
            None if events::default_path().is_file() => DriveChanges::Off,
            None => DriveChanges::NoHelper,
            Some(helper) => match helper.signed_in() {
                Ok(true) => DriveChanges::On,
                Ok(false) => DriveChanges::SignedOut,
                Err(_) => DriveChanges::Unreachable,
            },
        }
    }

    fn text(self) -> &'static str {
        match self {
            DriveChanges::NoHelper => "Found by the timed syncs. (The events helper is not installed.)",
            DriveChanges::Off => "Found by the timed syncs. The events helper can tell them at once.",
            DriveChanges::SignedOut => "The events helper is not signed in: found by the timed syncs until it is.",
            DriveChanges::On => "Told at once by the events helper.",
            DriveChanges::Unreachable => "The events helper could not ask Proton Drive just now.",
        }
    }

    /// What the button beside it does.
    fn button(self) -> Option<&'static str> {
        match self {
            DriveChanges::NoHelper => None,
            DriveChanges::Off => Some("Turn on"),
            DriveChanges::SignedOut => Some("Sign in"),
            DriveChanges::On => Some("Turn off"),
            DriveChanges::Unreachable => Some("Check again"),
        }
    }
}

/// The Settings page.
pub fn page(ctx: &Rc<Ctx>) -> adw::PreferencesPage {
    let config = ctx.config.borrow().clone();
    let page = adw::PreferencesPage::new();

    // --- background sync
    let background = adw::PreferencesGroup::builder().title("Background sync").build();
    let have_systemd = systemd::available();
    let timer_row = adw::SwitchRow::builder()
        .title("Sync in the background")
        .subtitle(if have_systemd {
            "A systemd user timer runs the sync, also when this window is closed."
        } else {
            "Not available: no systemd user session was found."
        })
        .active(systemd::timer_enabled())
        .sensitive(have_systemd)
        .build();
    let interval_row = adw::SpinRow::with_range(INTERVAL_MINUTES_MIN as f64, INTERVAL_MINUTES_MAX as f64, 5.0);
    interval_row.set_title("Minutes between runs");
    interval_row.set_value(config.interval_minutes as f64);
    let notify_row = adw::SwitchRow::builder().title("Notify me when a sync fails").active(config.notifications).build();
    let autostart_row = adw::SwitchRow::builder()
        .title("Show the tray icon when I log in")
        .active(systemd::autostart_file().exists())
        .build();
    for row in [timer_row.upcast_ref::<gtk::Widget>(), interval_row.upcast_ref(), notify_row.upcast_ref(), autostart_row.upcast_ref()] {
        background.add(row);
    }
    {
        let ctx = ctx.clone();
        timer_row.connect_active_notify(move |row| {
            if row.is_active() != systemd::timer_enabled() {
                apply_timer(&ctx, row.is_active());
                if row.is_active() != systemd::timer_enabled() {
                    row.set_active(!row.is_active()); // it did not work; show the truth
                }
            }
        });
    }
    {
        let (ctx, timer_row) = (ctx.clone(), timer_row.clone());
        interval_row.connect_value_notify(move |row| {
            let minutes = row.value() as u32;
            if ctx.config.borrow().interval_minutes != minutes {
                ctx.update_config(|c| c.interval_minutes = minutes);
                if timer_row.is_active() {
                    apply_timer(&ctx, true);
                }
            }
        });
    }
    {
        let ctx = ctx.clone();
        notify_row.connect_active_notify(move |row| {
            let on = row.is_active();
            ctx.update_config(|c| c.notifications = on);
        });
    }
    {
        let ctx = ctx.clone();
        autostart_row.connect_active_notify(move |row| {
            let exe = std::env::current_exe().unwrap_or_else(|_| "proton-drive-sync-gui".into());
            if let Err(e) = systemd::set_autostart(&exe, row.is_active()) {
                ctx.toast(&format!("Could not change autostart: {e}"));
            }
        });
    }
    page.add(&background);

    // --- changes at once
    let at_once = adw::PreferencesGroup::builder()
        .title("Changes at once")
        .description(
            "With the events helper, Proton Drive tells this computer which items changed, and they are synced within about a minute. The helper only reads. It is a third-party program, not officially supported by Proton, and has a sign-in of its own.",
        )
        .build();
    let watch_row = adw::SwitchRow::builder()
        .title("Sync at once when something changes")
        .subtitle("A change in a synced folder here starts a sync within seconds. Off: only the timer starts syncs.")
        .active(config.watch)
        .build();
    let drive_row = adw::ActionRow::builder().title("Changes on Proton Drive").subtitle("Asking the events helper…").build();
    let drive_button = gtk::Button::builder().valign(gtk::Align::Center).visible(false).build();
    drive_row.add_suffix(&drive_button);
    at_once.add(&watch_row);
    at_once.add(&drive_row);
    page.add(&at_once);
    {
        let ctx = ctx.clone();
        watch_row.connect_active_notify(move |row| {
            let on = row.is_active();
            if ctx.config.borrow().watch != on {
                ctx.update_config(|c| c.watch = on);
            }
        });
    }
    let drive_state = Rc::new(std::cell::Cell::new(DriveChanges::NoHelper));
    let read_drive = {
        let (ctx, drive_row, drive_button, drive_state) = (ctx.clone(), drive_row.clone(), drive_button.clone(), drive_state.clone());
        Rc::new(move || {
            let events_path = ctx.config.borrow().events_path.clone();
            let (drive_row, drive_button, drive_state) = (drive_row.clone(), drive_button.clone(), drive_state.clone());
            run_bg(
                move || DriveChanges::read(&events_path),
                move |state| {
                    drive_state.set(state);
                    drive_row.set_subtitle(state.text());
                    drive_button.set_label(state.button().unwrap_or_default());
                    drive_button.set_visible(state.button().is_some());
                    drive_button.set_sensitive(true);
                },
            );
        })
    };
    read_drive();
    {
        let (ctx, drive_row, read_drive) = (ctx.clone(), drive_row.clone(), read_drive.clone());
        drive_button.connect_clicked(move |button| match drive_state.get() {
            DriveChanges::NoHelper => {}
            DriveChanges::Off => {
                ctx.update_config(|c| c.events_path = events::default_path().display().to_string());
                button.set_sensitive(false);
                read_drive();
            }
            DriveChanges::On => {
                ctx.update_config(|c| c.events_path.clear());
                button.set_sensitive(false);
                read_drive();
            }
            DriveChanges::Unreachable => {
                button.set_sensitive(false);
                read_drive();
            }
            DriveChanges::SignedOut => {
                let Some(helper) = events::Helper::find(&ctx.config.borrow().events_path) else { return };
                button.set_sensitive(false);
                drive_row.set_subtitle("Sign in in your browser. The events helper is a third-party program, not officially supported by Proton.");
                let (ctx, read_drive) = (ctx.clone(), read_drive.clone());
                run_bg(
                    move || {
                        // (the helper opens the browser itself and waits, up to ten minutes)
                        std::process::Command::new(helper.program())
                            .args(["auth", "login"])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .is_ok_and(|status| status.success())
                    },
                    move |signed_in| {
                        read_drive();
                        if !signed_in {
                            ctx.toast("The events helper was not signed in.");
                        } else if !ctx.config.borrow().paused {
                            // the next sync notes where Drive's change stream is
                            if let Err(e) = actions::sync_now() {
                                ctx.toast(&e);
                            }
                        }
                    },
                );
            }
        });
    }

    // --- renames, moves and deletions
    let changes = adw::PreferencesGroup::builder()
        .title("Renames, moves and deletions")
        .description(
            "For folders that sync both ways. A file deleted on Proton Drive goes to the trash of this computer, \
             from where you can put it back, and only if it did not change here. A file deleted here goes to Proton Drive’s trash, \
             from where you can put it back too, and only if Proton Drive still has it as it was here. Nothing is ever deleted for good.",
        )
        .build();
    let moves_row = adw::SwitchRow::builder()
        .title("Sync renames, moves and deletions")
        .subtitle("Off: nothing is ever renamed, moved or removed, and a file that is on one side only is copied to the other.")
        .active(config.sync_moves_and_deletions)
        .build();
    let trash_row = adw::SwitchRow::builder()
        .title("Deleting here moves it to Proton Drive’s trash")
        .subtitle("Off: what is deleted on this computer and still on Proton Drive is downloaded again.")
        .active(config.trash_on_drive)
        .sensitive(config.sync_moves_and_deletions)
        .build();
    let limit_row = adw::SpinRow::with_range(0.0, REMOVAL_LIMIT_MAX as f64, 10.0);
    limit_row.set_title("Ask before moving more files than this to the trash");
    limit_row.set_subtitle("When more were deleted since the last sync, on Proton Drive or here, none is moved to the other side’s trash until you say so. 0: always ask.");
    limit_row.set_value(config.removal_limit.min(REMOVAL_LIMIT_MAX) as f64);
    limit_row.set_sensitive(config.sync_moves_and_deletions);
    changes.add(&moves_row);
    changes.add(&trash_row);
    changes.add(&limit_row);
    {
        let (ctx, limit_row, trash_row) = (ctx.clone(), limit_row.clone(), trash_row.clone());
        moves_row.connect_active_notify(move |row| {
            let on = row.is_active();
            limit_row.set_sensitive(on);
            trash_row.set_sensitive(on);
            if ctx.config.borrow().sync_moves_and_deletions != on {
                ctx.update_config(|c| c.sync_moves_and_deletions = on);
            }
        });
    }
    {
        let ctx = ctx.clone();
        trash_row.connect_active_notify(move |row| {
            let on = row.is_active();
            if ctx.config.borrow().trash_on_drive != on {
                ctx.update_config(|c| c.trash_on_drive = on);
            }
        });
    }
    {
        let ctx = ctx.clone();
        limit_row.connect_value_notify(move |row| {
            let limit = row.value() as u32;
            if ctx.config.borrow().removal_limit != limit {
                ctx.update_config(|c| c.removal_limit = limit);
            }
        });
    }
    page.add(&changes);

    // --- the window
    let look = adw::PreferencesGroup::builder()
        .title("Window")
        .description(
            "The desktop's title bar has its own buttons, where you have them, with the app's icon and name, like other windows on KDE Plasma. \
             The window's own is as GNOME apps have it. Automatic: the desktop's on KDE Plasma, the window's own elsewhere.",
        )
        .build();
    let choices = [TitleBar::Auto, TitleBar::System, TitleBar::BuiltIn];
    let bar_row = adw::ComboRow::builder()
        .title("Title bar")
        .model(&gtk::StringList::new(&["Automatic", "The desktop's", "The window's own"]))
        .selected(choices.iter().position(|choice| *choice == config.title_bar).unwrap_or(0) as u32)
        .build();
    let restart_row = adw::ActionRow::builder()
        .title("Open the window again to see the change")
        .subtitle("Syncing goes on meanwhile.")
        .visible(false)
        .build();
    let restart = gtk::Button::builder().label("Open again now").valign(gtk::Align::Center).css_classes(["suggested-action"]).build();
    restart_row.add_suffix(&restart);
    look.add(&bar_row);
    look.add(&restart_row);
    {
        let (ctx, restart_row) = (ctx.clone(), restart_row.clone());
        bar_row.connect_selected_notify(move |row| {
            let choice = choices.get(row.selected() as usize).copied().unwrap_or_default();
            if ctx.config.borrow().title_bar != choice {
                ctx.update_config(|c| c.title_bar = choice);
            }
            // (only when the window would look different)
            let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
            restart_row.set_visible(choice.by_system(&desktop) != ctx.system_title_bar);
        });
    }
    {
        let ctx = ctx.clone();
        restart.connect_clicked(move |_| {
            if let Some(app) = ctx.window.application().and_downcast::<adw::Application>() {
                actions::restart(&app);
            }
        });
    }
    page.add(&look);

    // --- account and CLI
    let account = adw::PreferencesGroup::builder()
        .title("Proton Drive")
        .description("Everything goes through Proton's official proton-drive program, which also keeps your login in the system keyring.")
        .build();
    let account_row = adw::ActionRow::builder().title("Account").subtitle("Reading the session…").build();
    let sign_out = gtk::Button::builder().label("Sign out").valign(gtk::Align::Center).visible(false).build();
    account_row.add_suffix(&sign_out);
    let version_row = adw::ActionRow::builder().title("Official CLI").subtitle("Reading the version…").build();
    let get_cli = gtk::Button::builder().label("Download page").valign(gtk::Align::Center).visible(false).build();
    get_cli.connect_clicked(|_| common::open_uri(cli::CLI_DOWNLOAD_URL));
    version_row.add_suffix(&get_cli);
    let path_row = adw::EntryRow::builder()
        .title("Path of proton-drive (empty: find it automatically)")
        .text(config.cli_path.as_str())
        .show_apply_button(true)
        .build();
    let downloads_row = adw::ActionRow::builder()
        .title("Download folder")
        .subtitle(paths::display_path(&paths::expand_tilde(&config.download_folder)))
        .build();
    let choose = gtk::Button::builder().label("Choose…").valign(gtk::Align::Center).build();
    downloads_row.add_suffix(&choose);
    for row in [account_row.upcast_ref::<gtk::Widget>(), version_row.upcast_ref(), path_row.upcast_ref(), downloads_row.upcast_ref()] {
        account.add(row);
    }
    page.add(&account);

    {
        let (account_row, sign_out) = (account_row.clone(), sign_out.clone());
        ctx.on_auth(move |auth| {
            let (text, signed_in) = match auth {
                Auth::Checking => ("Reading the session…".to_string(), false),
                Auth::SignedOut => ("Not signed in".to_string(), false),
                Auth::SignedIn(Some(email)) => (email.clone(), true),
                Auth::SignedIn(None) => ("Signed in".to_string(), true),
                Auth::Unknown(why) => (why.clone(), false),
            };
            account_row.set_subtitle(&gtk::glib::markup_escape_text(&text));
            sign_out.set_visible(signed_in);
        });
    }
    let load_account = {
        let (ctx, version_row, get_cli) = (ctx.clone(), version_row.clone(), get_cli.clone());
        Rc::new(move || {
            let found = ctx.cli();
            let (version_row, get_cli) = (version_row.clone(), get_cli.clone());
            run_bg(
                move || {
                    let cli = found?;
                    Ok::<_, CliError>((cli.binary.clone(), cli.version_info()))
                },
                move |result| match result {
                    Err(err) => {
                        version_row.set_subtitle(&err.to_string());
                        get_cli.set_visible(true);
                    }
                    Ok((binary, version)) => {
                        let version_text = match &version {
                            Ok(info) => format!("{} · {}", info.summary(), paths::display_path(&binary)),
                            Err(err) => err.to_string(),
                        };
                        version_row.set_subtitle(&gtk::glib::markup_escape_text(&version_text));
                        get_cli.set_visible(version.is_ok_and(|v| v.update_available()));
                    }
                },
            );
        })
    };
    load_account();
    {
        let ctx = ctx.clone();
        sign_out.connect_clicked(move |_| signin::sign_out(&ctx));
    }
    {
        let (ctx, load_account) = (ctx.clone(), load_account.clone());
        path_row.connect_apply(move |row| {
            let text = row.text().trim().to_string();
            if !text.is_empty() && !paths::expand_tilde(&text).is_file() {
                ctx.toast("There is no file at that path. Nothing was changed.");
                return;
            }
            ctx.update_config(|c| c.cli_path = text);
            load_account();
            ctx.check_auth();
        });
    }
    {
        let (ctx, downloads_row) = (ctx.clone(), downloads_row.clone());
        choose.connect_clicked(move |_| {
            let (ctx2, downloads_row) = (ctx.clone(), downloads_row.clone());
            gtk::FileDialog::builder().title("Download folder").build().select_folder(
                Some(&ctx.window),
                gio::Cancellable::NONE,
                move |result| {
                    if let Some(path) = result.ok().and_then(|file| file.path()) {
                        downloads_row.set_subtitle(&paths::display_path(&path));
                        ctx2.update_config(|c| c.download_folder = path.display().to_string());
                    }
                },
            );
        });
    }

    page
}
