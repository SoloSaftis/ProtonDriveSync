//! The About and Help pages (as in Proton's Windows app).

use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};

use pds_core::cli::{self, CliError};
use pds_core::{history, paths, systemd};

use crate::common::{self, run_bg, Ctx};
use crate::icons;

/// Proton Drive's help center.
pub const HELP_URL: &str = "https://proton.me/support/drive";
/// Proton's support form (for the account and Drive itself).
pub const SUPPORT_URL: &str = "https://proton.me/support/contact";
/// Where problems with this app are reported (it is not made by Proton).
pub const ISSUES_URL: &str = "https://github.com/SoloSaftis/ProtonDriveSync/issues";

fn link_row(title: &str, subtitle: &str, uri: &'static str) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).subtitle(subtitle).activatable(true).build();
    row.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
    row.connect_activated(move |_| common::open_uri(uri));
    row
}

fn os_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "Linux".to_string())
}

/// What a problem report needs: versions, desktop and the last runs. No
/// account details or file names besides the synced folders' own.
fn diagnostics(cli_version: &str) -> String {
    let config = pds_core::config::Config::load();
    let mut text = format!(
        "{} {}\n{}\nOS: {}\nDesktop: {} ({})\nBackground sync: {}\nSyncing: {}\nSynced folders: {}\n",
        pds_core::APP_NAME,
        pds_core::VERSION,
        cli_version,
        os_name(),
        std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
        if systemd::timer_enabled() { format!("every {} minutes", config.interval_minutes) } else { "off".to_string() },
        if config.paused { "paused" } else { "on" },
        config.pairs.len(),
    );
    let mut runs = history::load(&paths::state_dir());
    runs.reverse();
    for entry in runs.iter().take(5) {
        text.push_str(&format!("\n{} {}: {}", common::local_time(entry.finished), if entry.ok {
            "ok"
        } else if entry.stopped {
            "stopped"
        } else {
            "FAILED"
        }, entry.summary()));
        for error in entry.errors.iter().take(5) {
            text.push_str(&format!("\n    {}", error.lines().next().unwrap_or("")));
        }
    }
    text.push('\n');
    text
}

/// The CLI's version line, read in the background.
fn read_cli_version(ctx: &Ctx, done: impl FnOnce(String) + 'static) {
    let found = ctx.cli();
    run_bg(
        move || {
            let cli = found?;
            Ok::<_, CliError>(cli.version_info())
        },
        move |result| {
            done(match result {
                Ok(Ok(info)) => format!("Proton Drive {}", info.summary()),
                Ok(Err(err)) | Err(err) => format!("Proton Drive CLI: {err}"),
            })
        },
    );
}

pub fn about_page(ctx: &Rc<Ctx>) -> gtk::ScrolledWindow {
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .margin_top(36)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .halign(gtk::Align::Center)
        .build();
    column.append(&gtk::Image::builder().icon_name(icons::APP_ICON).pixel_size(96).build());
    column.append(&gtk::Label::builder().label(pds_core::APP_NAME).css_classes(["title-1"]).build());
    column.append(&gtk::Label::builder().label(format!("Version {}", pds_core::VERSION)).css_classes(["dim-label"]).build());
    let cli_label = gtk::Label::builder().label("Reading the CLI's version…").css_classes(["dim-label"]).build();
    column.append(&cli_label);
    let get_cli = gtk::Button::builder().label("Get the latest CLI").halign(gtk::Align::Center).visible(false).css_classes(["pill"]).build();
    get_cli.connect_clicked(|_| common::open_uri(cli::CLI_DOWNLOAD_URL));
    column.append(&get_cli);
    column.append(
        &gtk::Label::builder()
            .label(
                "Keeps folders on this computer in sync with Proton Drive through Proton's official \
                 proton-drive CLI. An unofficial program for Linux, not made by or affiliated with \
                 Proton AG. Parts are based on proton-drive-desktop by VoxHash Technologies (MIT).",
            )
            .wrap(true)
            .justify(gtk::Justification::Center)
            .max_width_chars(60)
            .margin_top(10)
            .build(),
    );
    let group = adw::PreferencesGroup::builder().margin_top(16).build();
    let credits = adw::ActionRow::builder().title("Credits and license").activatable(true).build();
    credits.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    group.add(&credits);
    column.append(&group);
    {
        let ctx = ctx.clone();
        credits.connect_activated(move |_| {
            adw::AboutDialog::builder()
                .application_name(pds_core::APP_NAME)
                .application_icon(icons::APP_ICON)
                .version(pds_core::VERSION)
                .comments("An unofficial Proton Drive sync for Linux, using Proton's official proton-drive CLI.")
                .license_type(gtk::License::MitX11)
                .build()
                .present(Some(&ctx.window));
        });
    }
    {
        let found = ctx.cli();
        run_bg(
            move || found.map(|cli| cli.version_info()),
            move |result| match result {
                Ok(Ok(info)) => {
                    cli_label.set_label(&format!("Proton Drive {}", info.summary()));
                    get_cli.set_visible(info.update_available());
                }
                Ok(Err(err)) | Err(err) => {
                    cli_label.set_label(&format!("Proton Drive CLI: {err}"));
                    get_cli.set_visible(true);
                }
            },
        );
    }
    gtk::ScrolledWindow::builder().child(&adw::Clamp::builder().child(&column).maximum_size(640).build()).vexpand(true).build()
}

pub fn help_page(ctx: &Rc<Ctx>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    let learn = adw::PreferencesGroup::builder().title("Get help").build();
    learn.add(&link_row("Proton Drive help center", "Guides and answers from Proton", HELP_URL));
    learn.add(&link_row("Proton Drive CLI guide", "How the official CLI this app uses works", cli::CLI_HELP_URL));
    learn.add(&link_row("Open Proton Drive on the web", "drive.proton.me", cli::DRIVE_WEB_URL));
    page.add(&learn);

    let report = adw::PreferencesGroup::builder()
        .title("Report a problem")
        .description(
            "This app is not made by Proton. Contact Proton about your account or Drive itself; \
             report problems with syncing on this computer on GitHub. The log folder and the \
             diagnostic info below show what went wrong.",
        )
        .build();
    report.add(&link_row("Contact Proton support", "Account, storage and Drive problems", SUPPORT_URL));
    report.add(&link_row("Report a problem with this app", "On GitHub; attach the diagnostic info below", ISSUES_URL));
    let logs = adw::ActionRow::builder()
        .title("Open the log folder")
        .subtitle(glib::markup_escape_text(&paths::display_path(&paths::state_dir())))
        .activatable(true)
        .build();
    logs.add_suffix(&gtk::Image::from_icon_name("folder-open-symbolic"));
    logs.connect_activated(|_| {
        let dir = paths::state_dir();
        let _ = std::fs::create_dir_all(&dir);
        common::open_path(&dir);
    });
    report.add(&logs);
    let copy = adw::ActionRow::builder()
        .title("Copy diagnostic info")
        .subtitle("Versions, desktop and the last sync runs with their errors (no account details)")
        .activatable(true)
        .build();
    copy.add_suffix(&gtk::Image::from_icon_name("edit-copy-symbolic"));
    {
        let ctx = ctx.clone();
        copy.connect_activated(move |_| {
            let ctx2 = ctx.clone();
            read_cli_version(&ctx, move |cli_version| {
                let text = diagnostics(&cli_version);
                if let Some(display) = gdk::Display::default() {
                    display.clipboard().set_text(&text);
                    ctx2.toast("Diagnostic info copied");
                }
            });
        });
    }
    report.add(&copy);
    page.add(&report);
    page
}
