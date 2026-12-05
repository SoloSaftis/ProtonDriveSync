//! The Account page (as in Proton's Windows app): who is signed in, the
//! storage used, the plan's size, links to the Proton account and Sign out.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use pds_core::storage::{self, GB, PLAN_SIZES_GB};

use crate::common::{self, Auth, Ctx};
use crate::meter::Meter;
use crate::signin;

/// Proton's account settings.
pub const ACCOUNT_URL: &str = "https://account.proton.me";
/// Proton Drive's plans.
pub const UPGRADE_URL: &str = "https://proton.me/drive/pricing";

fn plan_label(gb: u64) -> String {
    match gb {
        0 => "Not set".to_string(),
        5 => "5 GB (Proton Free)".to_string(),
        _ => storage::short_size(gb.saturating_mul(GB)),
    }
}

pub fn page(ctx: &Rc<Ctx>, meter: &Meter) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();

    // --- who
    let who = adw::PreferencesGroup::builder().title("Proton account").build();
    let mail_row = adw::ActionRow::builder().title("Signed in as").subtitle("Reading the session…").build();
    let avatar = adw::Avatar::builder().size(36).show_initials(true).build();
    mail_row.add_prefix(&avatar);
    let sign_out = gtk::Button::builder().label("Sign out").valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
    mail_row.add_suffix(&sign_out);
    let manage = adw::ActionRow::builder()
        .title("Manage account")
        .subtitle("Password, recovery, plan and billing, on account.proton.me")
        .activatable(true)
        .build();
    manage.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
    who.add(&mail_row);
    who.add(&manage);
    page.add(&who);
    {
        let mail_row = mail_row.clone();
        ctx.on_auth(move |auth| {
            let text = match auth {
                Auth::Checking => "Reading the session…".to_string(),
                Auth::SignedOut => "Not signed in".to_string(),
                Auth::SignedIn(Some(email)) => email.clone(),
                Auth::SignedIn(None) => "Signed in".to_string(),
                Auth::Unknown(why) => why.clone(),
            };
            avatar.set_text(Some(if matches!(auth, Auth::SignedIn(Some(_))) { &text } else { "" }));
            mail_row.set_subtitle(&glib::markup_escape_text(&text));
        });
    }
    {
        let ctx = ctx.clone();
        sign_out.connect_clicked(move |_| signin::sign_out(&ctx));
    }
    manage.connect_activated(|_| common::open_uri(ACCOUNT_URL));

    // --- storage
    let refresh = common::icon_button("view-refresh-symbolic", "Measure again");
    let space = adw::PreferencesGroup::builder()
        .title("Storage")
        .description(
            "Measured through Proton's CLI, items in the trash included. Proton's CLI cannot tell \
             your plan's size, so choose it below to see how much space is left.",
        )
        .header_suffix(&refresh)
        .build();
    let total_row = adw::ActionRow::builder().title("Used").build();
    let bar = gtk::LevelBar::builder().min_value(0.0).max_value(1.0).width_request(160).valign(gtk::Align::Center).css_classes(["pd-storage-bar"]).build();
    bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_LOW, 0.9);
    bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_HIGH, 0.99);
    bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_FULL, 1.0);
    total_row.add_suffix(&bar);
    let files_row = adw::ActionRow::builder().title("My files").build();
    let photos_row = adw::ActionRow::builder().title("Photos").build();
    let mut plans: Vec<u64> = PLAN_SIZES_GB.to_vec();
    let current = ctx.config.borrow().storage_plan_gb;
    if !plans.contains(&current) {
        plans.push(current);
        plans.sort_unstable();
    }
    let labels: Vec<String> = plans.iter().map(|gb| plan_label(*gb)).collect();
    let plan_row = adw::ComboRow::builder()
        .title("Your plan's storage")
        .subtitle("As shown on account.proton.me")
        .model(&gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>()))
        .selected(plans.iter().position(|gb| *gb == current).unwrap_or(0) as u32)
        .build();
    let upgrade = adw::ActionRow::builder().title("Get more storage").subtitle("Proton Drive's plans").activatable(true).build();
    upgrade.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
    upgrade.connect_activated(|_| common::open_uri(UPGRADE_URL));
    for row in [total_row.upcast_ref::<gtk::Widget>(), files_row.upcast_ref(), photos_row.upcast_ref(), plan_row.upcast_ref(), upgrade.upcast_ref()] {
        space.add(row);
    }
    page.add(&space);

    let show = {
        let meter = meter.clone();
        let ctx = ctx.clone();
        move || {
            let plan = ctx.config.borrow().storage_plan_gb;
            match meter.usage() {
                Some(usage) => {
                    let (used, left, share) = storage::describe(usage.used(), plan);
                    total_row.set_subtitle(&match left {
                        Some(left) => format!("{used} · {left}"),
                        None => used,
                    });
                    bar.set_visible(share.is_some());
                    bar.set_value(share.unwrap_or(0.0));
                    files_row.set_subtitle(&format!("{} · measured {}", storage::short_size(usage.my_files), common::ago(usage.measured)));
                    photos_row.set_subtitle(&usage.photos.map(storage::short_size).unwrap_or_else(|| "No photos".to_string()));
                }
                None => {
                    total_row.set_subtitle("Not measured yet");
                    bar.set_visible(false);
                    files_row.set_subtitle("");
                    photos_row.set_subtitle("");
                }
            }
            if meter.is_measuring() {
                total_row.set_subtitle(&format!("{} (measuring…)", total_row.subtitle().unwrap_or_default()));
            } else if let Some(err) = meter.error() {
                total_row.set_subtitle(&glib::markup_escape_text(&format!("{} (the last measurement failed: {err})", total_row.subtitle().unwrap_or_default())));
            }
        }
    };
    show();
    meter.on_change(show);
    {
        let meter = meter.clone();
        refresh.connect_clicked(move |_| meter.measure(true));
    }
    {
        let (ctx, meter) = (ctx.clone(), meter.clone());
        plan_row.connect_selected_notify(move |row| {
            let gb = plans.get(row.selected() as usize).copied().unwrap_or(0);
            if ctx.config.borrow().storage_plan_gb != gb {
                ctx.update_config(|c| c.storage_plan_gb = gb);
                meter.changed();
            }
        });
    }
    page
}
