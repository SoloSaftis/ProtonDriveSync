//! What every part of the window shares.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::process::{Command, Stdio};

use gtk::{gio, glib};

use pds_core::cli::{Cli, CliError};
use pds_core::config::Config;

/// Whether Proton's CLI has a login session.
#[derive(Debug, Clone, PartialEq)]
pub enum Auth {
    Checking,
    SignedOut,
    /// With the account's e-mail address, when Drive tells it.
    SignedIn(Option<String>),
    /// Could not find out (no CLI, no network); the text says why.
    Unknown(String),
}

pub struct Ctx {
    pub window: gtk::ApplicationWindow,
    /// The desktop draws this window's title bar (see `Config::title_bar`).
    pub system_title_bar: bool,
    toasts: adw::ToastOverlay,
    pub config: RefCell<Config>,
    auth: RefCell<Auth>,
    auth_listeners: RefCell<Vec<AuthListener>>,
}

/// Called when the sign-in state changes.
type AuthListener = Rc<dyn Fn(&Auth)>;

impl Ctx {
    pub fn new(window: gtk::ApplicationWindow, system_title_bar: bool, toasts: adw::ToastOverlay) -> Ctx {
        Ctx {
            window,
            system_title_bar,
            toasts,
            config: RefCell::new(Config::load()),
            auth: RefCell::new(Auth::Checking),
            auth_listeners: RefCell::new(Vec::new()),
        }
    }

    /// Calls `listener` now and whenever the login state changes.
    pub fn on_auth(&self, listener: impl Fn(&Auth) + 'static) {
        listener(&self.auth.borrow().clone());
        self.auth_listeners.borrow_mut().push(Rc::new(listener));
    }

    pub fn set_auth(&self, auth: Auth) {
        if *self.auth.borrow() == auth {
            return;
        }
        *self.auth.borrow_mut() = auth.clone();
        let listeners: Vec<_> = self.auth_listeners.borrow().clone();
        for listener in listeners {
            listener(&auth);
        }
    }

    /// Asks Drive (in the background) whether there is a login session.
    pub fn check_auth(self: &Rc<Self>) {
        let cli = self.cli();
        let ctx = self.clone();
        run_bg(
            move || cli.and_then(|cli| cli.list("/my-files")),
            move |result| {
                ctx.set_auth(match result {
                    Ok(nodes) => Auth::SignedIn(pds_core::cli::account_email(&nodes)),
                    Err(CliError::NotLoggedIn) => Auth::SignedOut,
                    Err(err) => Auth::Unknown(err.to_string()),
                })
            },
        );
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).timeout(4).build());
    }

    /// The official CLI, as configured.
    pub fn cli(&self) -> Result<Cli, CliError> {
        Cli::find(&self.config.borrow().cli_path)
    }

    /// Changes the settings and saves them. The file is read again first, so
    /// a change made meanwhile from the terminal is not lost.
    pub fn update_config(&self, change: impl FnOnce(&mut Config)) {
        let mut config = Config::load();
        change(&mut config);
        config.normalize();
        if let Err(e) = config.save() {
            self.toast(&format!("Could not save the settings: {e}"));
        }
        *self.config.borrow_mut() = config;
    }
}

/// Runs `work` on a worker thread and `done` with its result on the GUI thread.
pub fn run_bg<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    glib::spawn_future_local(async move {
        if let Ok(value) = gio::spawn_blocking(work).await {
            done(value);
        }
    });
}

fn xdg_open(target: &std::ffi::OsStr) {
    let _ = Command::new("xdg-open").arg(target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

pub fn open_uri(uri: &str) {
    xdg_open(uri.as_ref());
}

pub fn open_path(path: &Path) {
    xdg_open(path.as_os_str());
}

/// `2026-12-05 14:03` in local time.
pub fn local_time(secs: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(secs, 0).single() {
        Some(time) => time.format("%Y-%m-%d %H:%M").to_string(),
        None => String::new(),
    }
}

/// `just now`, `2 minutes ago`, `3 hours ago`, `yesterday`, `4 days ago`,
/// then the date.
pub fn ago(secs: i64) -> String {
    ago_at(secs, pds_core::util::now_secs())
}

fn ago_at(secs: i64, now: i64) -> String {
    let plural = |n: i64, unit: &str| if n == 1 { format!("1 {unit} ago") } else { format!("{n} {unit}s ago") };
    let age = now - secs;
    match age {
        i64::MIN..=59 => "just now".to_string(),
        60..=3599 => plural(age / 60, "minute"),
        3600..=86_399 => plural(age / 3600, "hour"),
        86_400..=172_799 => "yesterday".to_string(),
        172_800..=604_799 => plural(age / 86_400, "day"),
        _ => local_time(secs).split(' ').next().unwrap_or_default().to_string(),
    }
}

/// An icon for a file, from its name.
pub fn file_icon(name: &str) -> gio::Icon {
    let (content_type, _) = gio::content_type_guess(Some(name), None::<&[u8]>);
    gio::content_type_get_icon(&content_type)
}

/// A flat icon button with a tooltip.
pub fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).valign(gtk::Align::Center).css_classes(["flat"]).build()
}

#[cfg(test)]
mod tests {
    #[test]
    fn relative_times() {
        let now = 1_800_000_000;
        assert_eq!(super::ago_at(now - 5, now), "just now");
        assert_eq!(super::ago_at(now + 30, now), "just now");
        assert_eq!(super::ago_at(now - 60, now), "1 minute ago");
        assert_eq!(super::ago_at(now - 150, now), "2 minutes ago");
        assert_eq!(super::ago_at(now - 7200, now), "2 hours ago");
        assert_eq!(super::ago_at(now - 90_000, now), "yesterday");
        assert_eq!(super::ago_at(now - 3 * 86_400, now), "3 days ago");
        assert_eq!(super::ago_at(now - 30 * 86_400, now).len(), 10);
    }
}
