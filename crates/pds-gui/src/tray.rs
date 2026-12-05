//! Tray icon (StatusNotifierItem), replacing the Qt tray program of the
//! original setup.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use ksni::blocking::TrayMethods;

use crate::common::{self, Ctx};
use crate::{actions, icons, sync_page};

enum Msg {
    Show,
    OpenFolder,
    SyncNow,
    Stop,
    Start,
    Quit,
}

struct PdsTray {
    /// `synced` | `syncing` | `failed` | `paused` (syncing stopped)
    state: String,
    headline: String,
    detail: String,
    /// `2.5 GB of 3 TB used`, when measured.
    storage: String,
    paused: bool,
    running: bool,
    /// The pictures of each state (see icons::tray_pixmaps).
    pixmaps: Vec<(&'static str, Vec<ksni::Icon>)>,
    tx: async_channel::Sender<Msg>,
}

impl PdsTray {
    fn send(&self, msg: Msg) {
        let _ = self.tx.send_blocking(msg);
    }
}

impl ksni::Tray for PdsTray {
    fn id(&self) -> String {
        "proton-drive-sync".into()
    }

    fn title(&self) -> String {
        pds_core::APP_NAME.into()
    }

    /// The app icon, with a badge while syncing, after a failure or
    /// while syncing is stopped.
    /// Sent as pictures rather than an icon name, so the panel cannot pick
    /// another icon or fail to find this one; the name is only a fallback.
    fn icon_name(&self) -> String {
        if self.pixmaps.iter().any(|(_, icons)| !icons.is_empty()) { String::new() } else { icons::APP_ICON.into() }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let state = self.state.as_str();
        self.pixmaps.iter().find(|(s, _)| *s == state).or(self.pixmaps.first()).map(|(_, icons)| icons.clone()).unwrap_or_default()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: format!("Proton Drive: {}", self.headline),
            description: [self.detail.as_str(), self.storage.as_str()].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join("\n"),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Msg::Show);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let item = |label: &str, icon: &str, msg: fn() -> Msg| -> ksni::MenuItem<Self> {
            StandardItem {
                label: label.into(),
                icon_name: icon.into(),
                activate: Box::new(move |tray: &mut Self| tray.send(msg())),
                ..Default::default()
            }
            .into()
        };
        let info = |label: &str| -> ksni::MenuItem<Self> {
            StandardItem { label: label.into(), enabled: false, ..Default::default() }.into()
        };
        let mut menu = vec![info(&self.headline)];
        if !self.detail.is_empty() {
            menu.push(info(&self.detail));
        }
        menu.push(ksni::MenuItem::Separator);
        menu.push(item("Open Proton Drive Sync", "window-new", || Msg::Show));
        menu.push(item("Open the synced folder", "folder-open", || Msg::OpenFolder));
        if self.paused {
            menu.push(item("Resume syncing", "media-playback-start", || Msg::Start));
        } else {
            if !self.running {
                menu.push(item("Sync now", "view-refresh", || Msg::SyncNow));
            }
            menu.push(item("Pause syncing", "media-playback-pause", || Msg::Stop));
        }
        menu.push(ksni::MenuItem::Separator);
        // quitting pauses syncing too; it stays paused until Resume
        menu.push(item("Quit", "application-exit", || Msg::Quit));
        menu
    }
}

pub struct TrayHandle {
    handle: ksni::blocking::Handle<PdsTray>,
}

impl TrayHandle {
    pub fn set_storage(&self, text: &str) {
        let text = text.to_string();
        self.handle.update(move |tray| tray.storage = text);
    }

    pub fn update(&self, state: &str, headline: &str, detail: &str, paused: bool, running: bool) {
        self.handle.update(|tray| {
            tray.state = state.to_string();
            tray.headline = headline.to_string();
            tray.detail = detail.to_string();
            tray.paused = paused;
            tray.running = running;
        });
    }
}

/// Shows the tray icon. `None` if the desktop has no tray.
pub fn start(ctx: &Rc<Ctx>, window: &adw::ApplicationWindow, app: &adw::Application) -> Option<TrayHandle> {
    let (tx, rx) = async_channel::unbounded();
    let tray = PdsTray {
        state: "syncing".into(),
        headline: "Starting…".into(),
        detail: String::new(),
        storage: String::new(),
        paused: false,
        running: false,
        pixmaps: icons::tray_pixmaps(),
        tx,
    };
    let handle = tray.spawn().ok()?;
    let (ctx, window, app) = (ctx.clone(), window.clone(), app.clone());
    glib::spawn_future_local(async move {
        while let Ok(msg) = rx.recv().await {
            match msg {
                Msg::Show => window.present(),
                Msg::OpenFolder => {
                    if let Some(pair) = ctx.config.borrow().pairs.first() {
                        common::open_path(&pair.local_path());
                    }
                }
                Msg::SyncNow => {
                    if let Err(e) = actions::sync_now() {
                        ctx.toast(&e);
                    }
                }
                Msg::Stop => {
                    actions::stop_syncing(&ctx, false);
                    ctx.toast(sync_page::PAUSED_TEXT);
                }
                Msg::Start => {
                    match actions::start_syncing(&ctx) {
                        Ok(()) => ctx.toast("Syncing resumed"),
                        Err(e) => ctx.toast(&e),
                    }
                }
                Msg::Quit => actions::quit(&ctx, &app),
            }
            sync_page::request_refresh();
        }
    });
    Some(TrayHandle { handle })
}
