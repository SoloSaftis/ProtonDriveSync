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

/// The plan's storage typed as a number and a unit: (number, in TB).
fn plan_amount(gb: u64) -> (f64, bool) {
    // TB when it reads exactly with two decimals (1.5 TB), GB otherwise
    if gb >= 1024 && (gb * 100).is_multiple_of(1024) {
        (gb as f64 / 1024.0, true)
    } else {
        (gb as f64, false)
    }
}

/// GB from a typed number and unit (TB may have decimals: 1.5 TB is 1536 GB).
fn plan_gb(number: f64, tb: bool) -> u64 {
    let gb = if tb { number * 1024.0 } else { number };
    gb.max(0.0).round() as u64
}

/// The largest plan size that can be typed: 1024 TB.
const PLAN_MAX_GB: f64 = 1024.0 * 1024.0;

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
             your plan's size, so type it below (or pick a plan) to see how much space is left.",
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
    // the plan's storage: typed, in GB or TB, or picked from Proton's plans
    let current = ctx.config.borrow().storage_plan_gb;
    let (number, tb) = plan_amount(current);
    let amount_row = adw::SpinRow::builder()
        .title("Your plan's storage")
        .subtitle("Type the amount shown on account.proton.me (0 = not set)")
        .adjustment(&gtk::Adjustment::new(number, 0.0, PLAN_MAX_GB, 1.0, 10.0, 0.0))
        .digits(if tb { 2 } else { 0 })
        .numeric(true)
        .update_policy(gtk::SpinButtonUpdatePolicy::IfValid)
        .build();
    let unit = gtk::DropDown::from_strings(&["GB", "TB"]);
    unit.set_selected(tb as u32);
    unit.set_valign(gtk::Align::Center);
    unit.set_tooltip_text(Some("Unit"));
    amount_row.add_suffix(&unit);
    let presets: Vec<u64> = PLAN_SIZES_GB.iter().copied().filter(|gb| *gb > 0).collect();
    let mut labels = vec!["Another amount (typed above)".to_string()];
    labels.extend(presets.iter().map(|gb| plan_label(*gb)));
    let plan_row = adw::ComboRow::builder()
        .title("Pick a Proton plan")
        .subtitle("Or choose one of Proton's plan sizes")
        .model(&gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>()))
        .selected(presets.iter().position(|gb| *gb == current).map_or(0, |i| i + 1) as u32)
        .build();
    let upgrade = adw::ActionRow::builder().title("Get more storage").subtitle("Proton Drive's plans").activatable(true).build();
    upgrade.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
    upgrade.connect_activated(|_| common::open_uri(UPGRADE_URL));
    for row in [
        total_row.upcast_ref::<gtk::Widget>(),
        files_row.upcast_ref(),
        photos_row.upcast_ref(),
        amount_row.upcast_ref(),
        plan_row.upcast_ref(),
        upgrade.upcast_ref(),
    ] {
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
    // typed amount, unit and plan list follow each other; `busy` stops the echo
    let busy = Rc::new(std::cell::Cell::new(false));
    let save = {
        let (ctx, meter, amount_row, unit, plan_row, busy) =
            (ctx.clone(), meter.clone(), amount_row.clone(), unit.clone(), plan_row.clone(), busy.clone());
        let presets = presets.clone();
        move || {
            if busy.get() {
                return;
            }
            let tb = unit.selected() == 1;
            amount_row.set_digits(if tb { 2 } else { 0 });
            let gb = plan_gb(amount_row.value(), tb);
            busy.set(true);
            plan_row.set_selected(presets.iter().position(|p| *p == gb).map_or(0, |i| i + 1) as u32);
            busy.set(false);
            if ctx.config.borrow().storage_plan_gb != gb {
                ctx.update_config(|c| c.storage_plan_gb = gb);
                meter.changed();
            }
        }
    };
    {
        let save = save.clone();
        amount_row.connect_value_notify(move |_| save());
    }
    {
        let save = save.clone();
        unit.connect_selected_notify(move |_| save());
    }
    {
        let (amount_row, unit, busy) = (amount_row.clone(), unit.clone(), busy.clone());
        plan_row.connect_selected_notify(move |row| {
            if busy.get() || row.selected() == 0 {
                return; // "another amount": the typed one stays
            }
            let Some(gb) = presets.get(row.selected() as usize - 1).copied() else { return };
            let (number, tb) = plan_amount(gb);
            busy.set(true);
            unit.set_selected(tb as u32);
            amount_row.set_digits(if tb { 2 } else { 0 });
            amount_row.set_value(number);
            busy.set(false);
            save();
        });
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_plan_sizes() {
        assert_eq!(plan_amount(0), (0.0, false));
        assert_eq!(plan_amount(200), (200.0, false));
        assert_eq!(plan_amount(1024), (1.0, true));
        assert_eq!(plan_amount(1536), (1.5, true));
        assert_eq!(plan_amount(1500), (1500.0, false), "not exact in TB");
        assert_eq!(plan_gb(1.5, true), 1536);
        assert_eq!(plan_gb(3.0, true), 3072);
        assert_eq!(plan_gb(750.0, false), 750);
        assert_eq!(plan_gb(-3.0, false), 0);
        for gb in [0, 5, 20, 200, 500, 1024, 1500, 1536, 2048, 10240, 123_456] {
            let (number, tb) = plan_amount(gb);
            assert_eq!(plan_gb(number, tb), gb, "{gb} GB survives being shown and read back");
        }
    }
}
