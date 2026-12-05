//! The storage meter at the bottom of the sidebar (as in Proton's Windows
//! and macOS apps): how much Drive space is used and how much is left.
//!
//! The used space is measured through the CLI in the background (see
//! `pds_core::storage`), when the app opens with an old measurement and every
//! 30 minutes after that. The plan's size is the person's choice in Account.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use pds_core::storage::{self, Usage};
use pds_core::{paths, util};

use crate::common::{run_bg, Auth, Ctx};

struct Inner {
    ctx: Rc<Ctx>,
    usage: RefCell<Option<Usage>>,
    /// Why the last measurement failed.
    error: RefCell<Option<String>>,
    measuring: Cell<bool>,
    /// After a failed measurement: when to try again on its own.
    retry_after: Cell<i64>,
    signed_in: Cell<bool>,
    listeners: RefCell<Vec<Rc<dyn Fn()>>>,
    widget: gtk::Button,
    bar: gtk::LevelBar,
    used: gtk::Label,
    left: gtk::Label,
}

#[derive(Clone)]
pub struct Meter(Rc<Inner>);

impl Meter {
    pub fn new(ctx: &Rc<Ctx>) -> Meter {
        let title = gtk::Box::builder().spacing(10).build();
        title.append(&gtk::Image::builder().icon_name("weather-overcast-symbolic").pixel_size(16).build());
        title.append(&gtk::Label::builder().label("Storage").xalign(0.0).css_classes(["pd-storage-title"]).build());
        let bar = gtk::LevelBar::builder().min_value(0.0).max_value(1.0).css_classes(["pd-storage-bar"]).build();
        // the bar's own colours change at these shares
        bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_LOW, 0.9);
        bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_HIGH, 0.99);
        bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_FULL, 1.0);
        let used = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["pd-storage-text"]).build();
        let left = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["pd-storage-left"]).build();
        let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(7).build();
        column.append(&title);
        column.append(&bar);
        column.append(&used);
        column.append(&left);
        let widget = gtk::Button::builder()
            .child(&column)
            .tooltip_text("Storage: open Account")
            .action_name("app.account")
            .css_classes(["flat", "pd-storage"])
            .build();
        let meter = Meter(Rc::new(Inner {
            ctx: ctx.clone(),
            usage: RefCell::new(storage::load(&paths::state_dir())),
            error: RefCell::new(None),
            measuring: Cell::new(false),
            retry_after: Cell::new(0),
            signed_in: Cell::new(false),
            listeners: RefCell::new(Vec::new()),
            widget,
            bar,
            used,
            left,
        }));
        meter.show();
        {
            let meter = meter.clone();
            ctx.on_auth(move |auth| {
                meter.0.signed_in.set(matches!(auth, Auth::SignedIn(_)));
                if meter.0.signed_in.get() {
                    meter.measure(false);
                }
            });
        }
        {
            let meter = meter.clone();
            glib::timeout_add_seconds_local(60, move || {
                if meter.0.signed_in.get() {
                    meter.measure(false);
                }
                glib::ControlFlow::Continue
            });
        }
        meter
    }

    pub fn widget(&self) -> gtk::Button {
        self.0.widget.clone()
    }

    /// Calls `listener` whenever the numbers change.
    pub fn on_change(&self, listener: impl Fn() + 'static) {
        self.0.listeners.borrow_mut().push(Rc::new(listener));
    }

    pub fn usage(&self) -> Option<Usage> {
        self.0.usage.borrow().clone()
    }

    pub fn error(&self) -> Option<String> {
        self.0.error.borrow().clone()
    }

    pub fn is_measuring(&self) -> bool {
        self.0.measuring.get()
    }

    /// The meter's text, e.g. `2.5 GB of 3 TB used · 2.9 TB left`.
    pub fn summary(&self) -> String {
        match self.usage() {
            Some(usage) => {
                let (used, left, _) = storage::describe(usage.used(), self.0.ctx.config.borrow().storage_plan_gb);
                match left {
                    Some(left) => format!("{used} · {left}"),
                    None => used,
                }
            }
            None => String::new(),
        }
    }

    /// Measures again in the background, if the last measurement is old
    /// (or always, with `force`).
    pub fn measure(&self, force: bool) {
        let inner = &self.0;
        let now = util::now_secs();
        let stale = inner.usage.borrow().as_ref().is_none_or(|u| u.is_stale(now));
        if inner.measuring.get() || !(force || (stale && now >= inner.retry_after.get())) {
            return;
        }
        let Ok(cli) = inner.ctx.cli() else { return };
        inner.measuring.set(true);
        self.changed();
        let previous = inner.usage.borrow().clone();
        let meter = self.clone();
        run_bg(
            move || storage::measure(&cli, previous.as_ref(), util::now_secs()),
            move |result| {
                let inner = &meter.0;
                inner.measuring.set(false);
                match result {
                    Ok(usage) => {
                        storage::save(&paths::state_dir(), &usage);
                        *inner.usage.borrow_mut() = Some(usage);
                        *inner.error.borrow_mut() = None;
                    }
                    Err(err) => {
                        // the last numbers stay; tried again in 5 minutes
                        inner.retry_after.set(util::now_secs() + 5 * 60);
                        *inner.error.borrow_mut() = Some(err.to_string());
                    }
                }
                meter.changed();
            },
        );
    }

    /// Shows the numbers again (also after the plan size changed).
    pub fn changed(&self) {
        self.show();
        let listeners: Vec<_> = self.0.listeners.borrow().clone();
        for listener in listeners {
            listener();
        }
    }

    fn show(&self) {
        let inner = &self.0;
        let plan = inner.ctx.config.borrow().storage_plan_gb;
        let Some(usage) = inner.usage.borrow().clone() else {
            inner.bar.set_value(0.0);
            inner.bar.set_visible(true);
            inner.used.set_label(if inner.measuring.get() { "Measuring…" } else { "Not measured yet" });
            inner.left.set_visible(false);
            let why = inner.error.borrow().clone().map(|e| format!("The last measurement failed: {e}"));
            inner.widget.set_tooltip_text(Some(why.as_deref().unwrap_or("Storage: open Account")));
            return;
        };
        let (used, left, share) = storage::describe(usage.used(), plan);
        inner.used.set_label(&used);
        inner.bar.set_value(share.unwrap_or(0.0));
        inner.bar.set_visible(share.is_some());
        inner.left.set_visible(true);
        let over = share.is_some_and(|s| s >= 1.0) && left.as_deref().is_some_and(|l| l.contains("over"));
        inner.left.set_css_classes(if over { &["pd-storage-left", "pd-storage-over"] } else { &["pd-storage-left"] });
        inner.left.set_label(&left.unwrap_or_else(|| "Enter your plan's storage in Account to see what's left".to_string()));
        let mut tooltip = format!(
            "My files {} · Photos {}\nMeasured {}",
            storage::short_size(usage.my_files),
            usage.photos.map(storage::short_size).unwrap_or_else(|| "none".to_string()),
            crate::common::ago(usage.measured)
        );
        if let Some(err) = inner.error.borrow().as_ref() {
            tooltip.push_str(&format!("\nThe last measurement failed: {err}"));
        }
        inner.widget.set_tooltip_text(Some(&tooltip));
    }
}
