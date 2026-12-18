//! Proton Drive Sync: the desktop window and tray icon.
//!
//! The window shows and controls the background sync (which is the separate
//! `proton-drive-sync` program) and browses Drive through the official CLI.
//! Layout and wording borrow from VoxHash's proton-drive-desktop.

mod account;
mod actions;
mod browser;
mod common;
mod held;
mod help;
mod icons;
mod kept;
mod meter;
mod pair_dialog;
mod photos;
mod settings;
mod share;
mod signin;
mod sync_page;
mod tray;

use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use common::{Auth, Ctx};

const STYLE: &str = include_str!("../../../data/proton.css");

/// Id of the "syncing is paused" notification.
const STOPPED_NOTICE: &str = "sync-stopped";

/// Tells the person that syncing is paused (with Quit or Pause sync), with a
/// button that resumes it. Shown when the app opens paused.
fn notify_stopped(app: &adw::Application) {
    let notice = gio::Notification::new("Proton Drive sync is paused");
    notice.set_body(Some("Your files are not being synced. Click Resume sync to sync again."));
    notice.set_icon(&gio::ThemedIcon::new(icons::APP_ICON));
    notice.add_button("Resume sync", "app.start-sync");
    notice.set_default_action("app.show-window");
    app.send_notification(Some(STOPPED_NOTICE), &notice);
}

/// Command line options.
#[derive(Clone, Default)]
struct Options {
    /// Start hidden in the tray (used by autostart).
    background: bool,
    no_tray: bool,
    /// Development aid: render the window to this PNG file and exit.
    screenshot: Option<String>,
    /// Seconds before the screenshot (default 4).
    screenshot_delay: u32,
    /// Development aid: the window's height, to get a long page into one picture.
    height: Option<i32>,
    /// What to show first: one of `PAGES`' names
    /// (`photos:YYYY-MM-DD` opens the photos of that day, `sync:held` the
    /// list of the files that wait for a decision, `share:/my-files/ITEM`
    /// the Share window of that item).
    page: Option<String>,
}

/// Renders the window's contents to a PNG file, without needing a screenshot tool.
fn save_screenshot(window: &gtk::ApplicationWindow, file: &str) -> Result<(), String> {
    let (width, height) = (window.width() as f64, window.height() as f64);
    let snapshot = gtk::Snapshot::new();
    gtk::WidgetPaintable::new(Some(window)).snapshot(&snapshot, width, height);
    let node = snapshot.to_node().ok_or("nothing was drawn")?;
    let renderer = window.native().and_then(|n| n.renderer()).ok_or("the window has no renderer")?;
    renderer.render_texture(&node, None).save_to_png(file).map_err(|e| e.to_string())
}

/// The pages, in the sidebar's order (Proton's Windows app has Activity, My
/// computer, Photos, Shared with me, Settings, Account, About and Help; My
/// files and Trash are the Drive browser this app adds). Account and About
/// are opened from the account menu at the bottom of the sidebar instead
/// (`IN_MENU`), so they are not listed twice.
const PAGES: [(&str, &str, &str); 10] = [
    ("sync", "Activity", "user-home-symbolic"),
    ("computer", "My computer", "computer-symbolic"),
    ("files", "My files", "folder-symbolic"),
    ("photos", "Photos", "folder-pictures-symbolic"),
    ("shared", "Shared with me", "system-users-symbolic"),
    ("trash", "Trash", "user-trash-symbolic"),
    ("settings", "Settings", "emblem-system-symbolic"),
    ("account", "Account", "avatar-default-symbolic"),
    ("about", "About", "help-about-symbolic"),
    ("help", "Help", icons::HELP_ICON),
];

/// Pages reached through the account menu: their rows in the sidebar's list
/// are hidden, so when one is open no visible row is selected.
const IN_MENU: [&str; 2] = ["account", "about"];

fn build_window(app: &adw::Application, options: &Options) {
    // The title bar: the desktop's (KDE Plasma draws it, with its own
    // buttons, the app's icon and name) or the window's own. A plain GTK
    // window without a title bar of its own is given the desktop's; a
    // libadwaita window never is. (The pictures for the README are the same
    // on every desktop: there, only an explicit choice counts.)
    let title_bar = pds_core::config::Config::load().title_bar;
    let desktop = if options.screenshot.is_some() { String::new() } else { std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default() };
    let system_title_bar = title_bar.by_system(&desktop);
    let toasts = adw::ToastOverlay::new();
    let window: gtk::ApplicationWindow = if system_title_bar {
        let window = gtk::ApplicationWindow::builder().application(app).title(pds_core::APP_NAME).default_width(1080).default_height(options.height.unwrap_or(760)).build();
        window.set_child(Some(&toasts));
        window
    } else {
        let window = adw::ApplicationWindow::builder().application(app).title(pds_core::APP_NAME).default_width(1080).default_height(options.height.unwrap_or(760)).build();
        window.set_content(Some(&toasts));
        window.upcast()
    };
    let ctx = Rc::new(Ctx::new(window.clone(), system_title_bar, toasts.clone()));

    // --- pages
    let stack = gtk::Stack::builder().hexpand(true).build();
    let sync = sync_page::SyncPage::new(&ctx);
    stack.add_named(&sync.activity_widget(), Some("sync"));
    stack.add_named(&sync.computer_widget(), Some("computer"));
    let files = browser::Browser::new(&ctx, "/my-files");
    stack.add_named(&files.widget(), Some("files"));
    let photos = photos::Photos::new(&ctx);
    stack.add_named(&photos.widget(), Some("photos"));
    let shared = browser::Browser::new(&ctx, browser::SHARED_ROOT);
    stack.add_named(&shared.widget(), Some("shared"));
    let trash = browser::Browser::new(&ctx, "/trash");
    stack.add_named(&trash.widget(), Some("trash"));
    stack.add_named(&gtk::ScrolledWindow::builder().child(&settings::page(&ctx)).build(), Some("settings"));
    let meter = meter::Meter::new(&ctx);
    stack.add_named(&gtk::ScrolledWindow::builder().child(&account::page(&ctx, &meter)).build(), Some("account"));
    stack.add_named(&help::about_page(&ctx), Some("about"));
    stack.add_named(&gtk::ScrolledWindow::builder().child(&help::help_page(&ctx)).build(), Some("help"));

    let page_title = gtk::Label::builder().css_classes(["pd-page-title"]).margin_start(14).build();
    let header = adw::HeaderBar::builder()
        .show_title(false)
        .show_start_title_buttons(!system_title_bar)
        .show_end_title_buttons(!system_title_bar)
        .build();
    header.pack_start(&page_title);
    let content = adw::ToolbarView::new();
    content.add_top_bar(&header);
    content.set_content(Some(&stack));

    // --- sidebar
    let brand = gtk::Box::builder().spacing(10).css_classes(["pd-brand"]).build();
    brand.append(&gtk::Image::builder().icon_name(icons::APP_ICON).pixel_size(28).build());
    brand.append(
        &gtk::Label::builder()
            .use_markup(true)
            .label("Proton <span foreground=\"#9a84ff\">Drive</span>")
            .css_classes(["pd-brand-name"])
            .build(),
    );
    let nav = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Browse).css_classes(["pd-nav"]).build();
    for (name, title, icon) in PAGES {
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        line.append(&gtk::Image::from_icon_name(icon));
        line.append(&gtk::Label::new(Some(title)));
        let row = gtk::ListBoxRow::builder().child(&line).visible(!IN_MENU.contains(&name)).build();
        nav.append(&row);
    }
    {
        // Drive is only read when its page is first shown
        let (stack, page_title, files, photos, shared, trash, header) =
            (stack.clone(), page_title.clone(), files.clone(), photos.clone(), shared.clone(), trash.clone(), header.clone());
        nav.connect_row_selected(move |_, row| {
            let Some((name, title, _)) = row.and_then(|r| PAGES.get(r.index() as usize).copied()) else { return };
            stack.set_visible_child_name(name);
            // Activity has its own large title, as in Proton's app
            page_title.set_label(if name == "sync" { "" } else { title });
            // (without buttons in it, the row above Activity would be empty)
            header.set_visible(!(system_title_bar && name == "sync"));
            match name {
                "files" => files.ensure_loaded(),
                "photos" => photos.ensure_loaded(),
                "shared" => shared.ensure_loaded(),
                "trash" => trash.ensure_loaded(),
                _ => {}
            }
        });
    }
    let show_page = {
        let nav = nav.clone();
        move |name: &str| {
            let index = PAGES.iter().position(|(n, _, _)| *n == name).unwrap_or(0);
            nav.select_row(nav.row_at_index(index as i32).as_ref());
        }
    };

    let account_mail = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::Middle).css_classes(["pd-account-mail"]).build();
    let avatar = adw::Avatar::builder().size(30).show_initials(true).build();
    let account_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    account_box.append(&avatar);
    account_box.append(&account_mail);
    let menu = gio::Menu::new();
    menu.append(Some("Account and storage"), Some("app.account"));
    menu.append(Some("Open Drive in the browser"), Some("app.open-web"));
    menu.append(Some("Sign out"), Some("app.sign-out"));
    let app_section = gio::Menu::new();
    app_section.append(Some("About"), Some("app.about"));
    app_section.append(Some("Quit"), Some("app.quit"));
    menu.append_section(None, &app_section);
    let account = gtk::MenuButton::builder()
        .child(&account_box)
        .menu_model(&menu)
        .direction(gtk::ArrowType::Up)
        .tooltip_text("Account")
        .css_classes(["flat", "pd-account"])
        .build();

    // below the pages: the sync state, then (at the bottom) the storage meter
    let side_status = sync.side_widget();
    {
        let show_page = show_page.clone();
        side_status.connect_clicked(move |_| show_page("sync"));
    }
    let side_column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
    // a fixed width whatever the texts are; scrolls when the window is low
    let sidebar = gtk::ScrolledWindow::builder()
        .child(&side_column)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .width_request(284)
        .css_classes(["pd-sidebar"])
        .build();
    let sidebar_box = &side_column;
    if system_title_bar {
        // the app's icon and name are in the title bar
        nav.set_margin_top(10);
    } else {
        sidebar_box.append(&gtk::WindowHandle::builder().child(&brand).build());
    }
    sidebar_box.append(&nav);
    sidebar_box.append(&gtk::Separator::builder().css_classes(["pd-sidebar-sep"]).build());
    sidebar_box.append(&side_status);
    sidebar_box.append(&gtk::WindowHandle::builder().vexpand(true).child(&gtk::Box::new(gtk::Orientation::Vertical, 0)).build());
    sidebar_box.append(&meter.widget());
    sidebar_box.append(&gtk::Separator::builder().css_classes(["pd-sidebar-sep"]).build());
    sidebar_box.append(&account);

    let main_view = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    main_view.append(&sidebar);
    main_view.append(&content);

    // --- signed in: the main view; signed out: the sign-in screen
    let root = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
    root.add_named(&main_view, Some("main"));
    root.add_named(&signin::build(&ctx), Some("signin"));
    toasts.set_child(Some(&root));
    {
        let (root, files, photos, shared, trash, stack) =
            (root.clone(), files.clone(), photos.clone(), shared.clone(), trash.clone(), stack.clone());
        ctx.on_auth(move |auth| {
            let (mail, name) = match auth {
                Auth::SignedIn(Some(email)) => (email.clone(), email.clone()),
                Auth::SignedIn(None) => ("Signed in".to_string(), String::new()),
                Auth::Checking => ("…".to_string(), String::new()),
                Auth::SignedOut => ("Not signed in".to_string(), String::new()),
                Auth::Unknown(_) => ("Proton Drive".to_string(), String::new()),
            };
            account_mail.set_label(&mail);
            avatar.set_text(Some(&name));
            root.set_visible_child_name(if *auth == Auth::SignedOut { "signin" } else { "main" });
            if *auth == Auth::SignedOut {
                // the next account must not be shown what this one had
                kept::forget_all();
                for browser in [&files, &shared, &trash] {
                    browser.forget();
                }
                photos.forget();
            }
            if matches!(auth, Auth::SignedIn(_)) {
                // a page that showed "sign in required" reads Drive again
                match stack.visible_child_name().as_deref() {
                    Some("files") => files.ensure_loaded(),
                    Some("photos") => photos.ensure_loaded(),
                    Some("shared") => shared.ensure_loaded(),
                    Some("trash") => trash.ensure_loaded(),
                    _ => {}
                }
            }
        });
    }
    ctx.check_auth();

    let add_action = |name: &str, run: Box<dyn Fn()>| {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| run());
        app.add_action(&action);
    };
    {
        let show_page = show_page.clone();
        add_action("settings", Box::new(move || show_page("settings")));
    }
    {
        let show_page = show_page.clone();
        add_action("account", Box::new(move || show_page("account")));
    }
    add_action("open-web", Box::new(|| common::open_uri(pds_core::cli::DRIVE_WEB_URL)));
    {
        let ctx = ctx.clone();
        add_action("sign-out", Box::new(move || signin::sign_out(&ctx)));
    }
    {
        let show_page = show_page.clone();
        add_action("about", Box::new(move || show_page("about")));
    }
    {
        // quitting pauses syncing too, until Resume sync
        let (app, ctx) = (app.clone(), ctx.clone());
        add_action("quit", Box::new(move || actions::quit(&ctx, &app)));
    }
    {
        // downloads for photo previews end with the app
        let photos = photos.clone();
        app.connect_shutdown(move |_| photos.stop());
    }
    {
        let (app, ctx, show_page, window) = (app.clone(), ctx.clone(), show_page.clone(), window.clone());
        add_action(
            "start-sync",
            Box::new(move || {
                app.withdraw_notification(STOPPED_NOTICE);
                match actions::start_syncing(&ctx) {
                    Ok(()) => ctx.toast("Syncing resumed"),
                    Err(e) => {
                        ctx.toast(&e);
                        show_page("sync");
                        window.present();
                    }
                }
                sync_page::request_refresh();
            }),
        );
    }
    {
        let (show_page, window) = (show_page.clone(), window.clone());
        add_action(
            "show-window",
            Box::new(move || {
                show_page("sync");
                window.present();
            }),
        );
    }
    app.set_accels_for_action("app.quit", &["<primary>q"]);
    app.set_accels_for_action("app.settings", &["<primary>comma"]);

    // With a tray icon, closing the window only hides it; Quit is in the menus.
    let tray = if options.no_tray || options.screenshot.is_some() { None } else { tray::start(&ctx, &window, app) };
    let has_tray = tray.is_some();
    sync.attach_tray(tray);
    {
        // the tray's tooltip tells the storage too
        let (sync, meter2) = (sync.clone(), meter.clone());
        sync.set_tray_storage(&meter.summary());
        meter.on_change(move || sync.set_tray_storage(&meter2.summary()));
    }
    let hold = has_tray.then(|| app.hold());
    {
        let ctx = ctx.clone();
        let screenshot = options.screenshot.is_some();
        window.connect_close_request(move |window| {
            let _keep_running = &hold;
            if has_tray {
                window.set_visible(false);
                glib::Propagation::Stop
            } else {
                // without a tray, closing the window quits the app, and quitting stops syncing
                if !screenshot && !pds_core::config::Config::load().paused {
                    actions::stop_syncing(&ctx, true);
                }
                glib::Propagation::Proceed
            }
        });
    }

    let page = options.page.as_deref().unwrap_or("sync");
    match page.split_once(':') {
        Some(("photos", day)) => {
            show_page("photos");
            photos.open_day(day);
        }
        Some(("files", folder)) => {
            show_page("files");
            files.open(folder);
        }
        Some(("sync", _)) => show_page("sync"),
        Some(("share", _)) => {}
        _ => show_page(page),
    }
    if !(options.background && has_tray) {
        window.present();
    }
    if let Some(item) = page.strip_prefix("share:") {
        // the Share window of an item of My files, over that page
        show_page("files");
        let (ctx, path) = (ctx.clone(), item.to_string());
        let name = path.rsplit('/').next().unwrap_or_default().to_string();
        glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || share::show(&ctx, &path, &name));
    }
    if page == "sync:held" {
        // (a dialog needs the window to be there)
        let sync = sync.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || sync.show_held_list());
    }
    // opened while syncing is paused: nothing starts until Resume sync
    if options.screenshot.is_none() && pds_core::config::Config::load().paused {
        notify_stopped(app);
    }
    if let Some(file) = options.screenshot.clone() {
        let (window, app) = (window.clone(), app.clone());
        glib::timeout_add_seconds_local_once(options.screenshot_delay.max(1), move || {
            // (GTK marks a window whose title bar it draws itself)
            let drawn_by = if window.has_css_class("csd") || window.has_css_class("solid-csd") { "the window" } else { "the desktop" };
            println!("title bar drawn by {drawn_by}");
            match save_screenshot(&window, &file) {
                Ok(()) => println!("saved {file}"),
                Err(e) => eprintln!("screenshot failed: {e}"),
            }
            app.quit();
        });
    }
}

fn main() -> glib::ExitCode {
    let mut options = Options { screenshot_delay: 4, ..Options::default() };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--background" => options.background = true,
            "--no-tray" => options.no_tray = true,
            "--screenshot" => options.screenshot = args.next(),
            "--screenshot-delay" => options.screenshot_delay = args.next().and_then(|s| s.parse().ok()).unwrap_or(4),
            "--height" => options.height = args.next().and_then(|s| s.parse().ok()),
            "--page" => options.page = args.next(),
            "--version" => {
                println!("proton-drive-sync-gui {}", pds_core::VERSION);
                return glib::ExitCode::SUCCESS;
            }
            other => {
                eprintln!("proton-drive-sync-gui: unknown option {other}");
                eprintln!("Options: --background  --no-tray  --page sync[:held]|computer|files[:/my-files/FOLDER]|photos[:YYYY-MM-DD]|share:/my-files/ITEM|shared|trash|settings|account|about|help  --screenshot FILE.png  --height PIXELS");
                return glib::ExitCode::from(2);
            }
        }
    }
    let mut flags = gio::ApplicationFlags::empty();
    if options.screenshot.is_some() {
        flags |= gio::ApplicationFlags::NON_UNIQUE; // do not disturb a running instance
        sync_page::show_in_file_manager(false); // ... nor the file manager's icons
    }
    let app = adw::Application::builder().application_id(pds_core::APP_ID).flags(flags).build();
    app.connect_startup(|_| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        let provider = gtk::CssProvider::new();
        provider.load_from_string(STYLE);
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
            // the app's own icon for the window, the taskbar (X11) and the sidebar
            if let Some(dir) = icons::theme_dir() {
                gtk::IconTheme::for_display(&display).add_search_path(dir);
            }
        }
        gtk::Window::set_default_icon_name(icons::APP_ICON);
    });
    app.connect_activate(move |app| match app.active_window().or_else(|| app.windows().into_iter().next()) {
        // started again while running: show the existing window
        Some(window) => window.present(),
        None => build_window(app, &options),
    });
    // the options above are ours, not GTK's
    app.run_with_args::<&str>(&[])
}
