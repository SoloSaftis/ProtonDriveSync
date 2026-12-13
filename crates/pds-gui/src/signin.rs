//! The sign-in screen, shown instead of the main view while Proton's CLI has
//! no login session.
//!
//! Proton's CLI only signs in through Proton's own web page: it prints the
//! page's address and waits. This screen starts that, shows the address, and
//! returns to the main view when the CLI reports that it is done. The
//! password is typed on Proton's page and never passes through this program.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use pds_core::cli::{Cancel, CliError};

use crate::common::{self, run_bg, Auth, Ctx};

/// Signs out and shows the sign-in screen.
pub fn sign_out(ctx: &Rc<Ctx>) {
    let found = ctx.cli();
    let ctx = ctx.clone();
    run_bg(
        move || found.and_then(|cli| cli.logout()),
        move |result| match result {
            Ok(()) => {
                ctx.toast("Signed out. Syncing stops until you sign in again.");
                ctx.set_auth(Auth::SignedOut);
            }
            Err(err) => ctx.toast(&err.to_string()),
        },
    );
}

pub fn build(ctx: &Rc<Ctx>) -> gtk::Widget {
    let logo = gtk::Image::builder().icon_name("emblem-protonsync-synced").pixel_size(56).halign(gtk::Align::Center).build();
    let title = gtk::Label::builder().label("Sign in").css_classes(["pd-signin-title"]).build();
    let subtitle = gtk::Label::builder().label("to continue to Proton Drive").css_classes(["pd-signin-sub"]).build();

    // --- before starting
    let start_button = gtk::Button::builder().label("Sign in").css_classes(["suggested-action", "pill"]).build();
    let problem = gtk::Label::builder().wrap(true).justify(gtk::Justification::Center).css_classes(["error"]).visible(false).build();
    let note = gtk::Label::builder()
        .label("Proton's sign-in page opens in your browser. Your password goes only to Proton; this app never sees it.")
        .wrap(true)
        .justify(gtk::Justification::Center)
        .max_width_chars(40)
        .css_classes(["pd-signin-note"])
        .build();
    let start = gtk::Box::new(gtk::Orientation::Vertical, 14);
    start.append(&problem);
    start.append(&start_button);
    start.append(&note);

    // --- while Proton's page is open
    let waiting_label = gtk::Label::builder()
        .label("Finish signing in on Proton's page.\nThis window continues by itself.")
        .justify(gtk::Justification::Center)
        .build();
    let open_again = gtk::Button::builder().label("Open the sign-in page again").sensitive(false).build();
    let copy = gtk::Button::builder().label("Copy the link (to sign in on another device)").sensitive(false).build();
    let cancel_button = gtk::Button::builder().label("Cancel").css_classes(["flat"]).build();
    let waiting = gtk::Box::new(gtk::Orientation::Vertical, 12);
    waiting.append(&adw::Spinner::builder().width_request(32).height_request(32).halign(gtk::Align::Center).build());
    waiting.append(&waiting_label);
    waiting.append(&open_again);
    waiting.append(&copy);
    waiting.append(&cancel_button);

    let steps = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).vhomogeneous(false).build();
    steps.add_named(&start, Some("start"));
    steps.add_named(&waiting, Some("waiting"));

    let card = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(10).width_request(400).css_classes(["pd-signin-card"]).build();
    card.append(&logo);
    card.append(&title);
    card.append(&subtitle);
    card.append(&gtk::Box::builder().height_request(12).build());
    card.append(&steps);
    let centered = gtk::Box::builder().halign(gtk::Align::Center).valign(gtk::Align::Center).vexpand(true).build();
    centered.append(&card);

    // (with the desktop's title bar above the window, its buttons are there)
    let own_buttons = !ctx.system_title_bar;
    let header = adw::HeaderBar::builder()
        .show_title(false)
        .show_start_title_buttons(own_buttons)
        .show_end_title_buttons(own_buttons)
        .visible(own_buttons)
        .css_classes(["flat"])
        .build();
    let view = adw::ToolbarView::builder().css_classes(["pd-signin"]).build();
    view.add_top_bar(&header);
    view.set_content(Some(&centered));

    let url: Rc<RefCell<Option<String>>> = Rc::default();
    let cancel: Rc<RefCell<Option<Cancel>>> = Rc::default();

    {
        let (ctx, steps, url, cancel, problem) = (ctx.clone(), steps.clone(), url.clone(), cancel.clone(), problem.clone());
        let (open_again, copy) = (open_again.clone(), copy.clone());
        start_button.connect_clicked(move |_| {
            let cli = match ctx.cli() {
                Ok(cli) => cli,
                Err(err) => {
                    problem.set_label(&err.to_string());
                    problem.set_visible(true);
                    return;
                }
            };
            problem.set_visible(false);
            *url.borrow_mut() = None;
            open_again.set_sensitive(false);
            copy.set_sensitive(false);
            steps.set_visible_child_name("waiting");
            let stop = Cancel::new();
            *cancel.borrow_mut() = Some(stop.clone());

            // the address arrives from the worker thread
            let (tx, rx) = async_channel::unbounded::<String>();
            {
                let (url, open_again, copy) = (url.clone(), open_again.clone(), copy.clone());
                glib::spawn_future_local(async move {
                    while let Ok(address) = rx.recv().await {
                        *url.borrow_mut() = Some(address);
                        open_again.set_sensitive(true);
                        copy.set_sensitive(true);
                    }
                });
            }
            let (ctx, steps, problem, cancel) = (ctx.clone(), steps.clone(), problem.clone(), cancel.clone());
            run_bg(
                move || {
                    cli.login(&stop, &mut |address| {
                        let _ = tx.send_blocking(address.to_string());
                    })
                },
                move |result| {
                    *cancel.borrow_mut() = None;
                    steps.set_visible_child_name("start");
                    match result {
                        Ok(true) => {
                            ctx.toast("Signed in");
                            ctx.set_auth(Auth::Checking);
                            ctx.check_auth();
                        }
                        Err(CliError::Cancelled) => {}
                        Ok(false) => {
                            problem.set_label("Signing in did not complete. Try again.");
                            problem.set_visible(true);
                        }
                        Err(err) => {
                            problem.set_label(&err.to_string());
                            problem.set_visible(true);
                        }
                    }
                },
            );
        });
    }
    {
        let url = url.clone();
        open_again.connect_clicked(move |_| {
            if let Some(address) = url.borrow().as_deref() {
                common::open_uri(address);
            }
        });
    }
    {
        let (url, ctx) = (url.clone(), ctx.clone());
        copy.connect_clicked(move |button| {
            if let Some(address) = url.borrow().as_deref() {
                button.clipboard().set_text(address);
                ctx.toast("Link copied");
            }
        });
    }
    cancel_button.connect_clicked(move |_| {
        if let Some(stop) = cancel.borrow().as_ref() {
            stop.cancel();
        }
    });
    view.upcast()
}
