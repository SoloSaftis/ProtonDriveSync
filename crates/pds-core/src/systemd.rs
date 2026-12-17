//! The systemd user units that run the sync in the background, and the
//! autostart entry for the tray icon.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::paths;

pub const SERVICE: &str = "proton-drive-sync.service";
pub const TIMER: &str = "proton-drive-sync.timer";
/// Starts a sync when something changes (see [`crate::watch`]).
pub const WATCH_SERVICE: &str = "proton-drive-sync-watch.service";
/// The tray program of the original setup; replaced by the GUI's own tray icon.
pub const LEGACY_TRAY_SERVICE: &str = "proton-drive-tray.service";

/// Quotes a path for an `Exec…=` line if it needs it. `%` is doubled because
/// systemd expands specifiers in unit files.
fn quote(path: &Path) -> String {
    let text = path.display().to_string().replace('%', "%%");
    if text.is_empty() || text.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        text
    }
}

pub fn service_unit(exe: &Path) -> String {
    let exe = quote(exe);
    // a run that was asked to stop is not a failed service
    let stopped = crate::engine::STOPPED_EXIT;
    format!(
        "[Unit]\n\
         Description=Sync local folders with Proton Drive\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={exe} sync\n\
         ExecStopPost={exe} mark-result\n\
         SuccessExitStatus={stopped}\n\
         KillMode=mixed\n\
         Nice=10\n\
         IOSchedulingClass=idle\n"
    )
}

pub fn watch_unit(exe: &Path) -> String {
    let exe = quote(exe);
    format!(
        "[Unit]\n\
         Description=Start a Proton Drive sync when something changes\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={exe} watch\n\
         Restart=on-failure\n\
         RestartSec=30\n\
         Nice=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

pub fn timer_unit(interval_minutes: u32) -> String {
    format!(
        "[Unit]\n\
         Description=Run Proton Drive sync every {interval_minutes} minutes\n\
         \n\
         [Timer]\n\
         OnStartupSec=30s\n\
         OnUnitInactiveSec={interval_minutes}min\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

pub fn autostart_entry(gui_exe: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={}\n\
         Exec={} --background\n\
         Icon={}\n\
         X-GNOME-Autostart-enabled=true\n\
         StartupNotify=false\n",
        crate::APP_NAME,
        quote(gui_exe),
        crate::APP_ID
    )
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run systemctl: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

/// A systemd user session is running.
pub fn available() -> bool {
    systemctl(&["show-environment"]).is_ok()
}

pub fn timer_enabled() -> bool {
    matches!(systemctl(&["is-enabled", TIMER]).as_deref(), Ok("enabled") | Ok("enabled-runtime"))
}

/// A run started by systemd is in progress.
pub fn service_running() -> bool {
    // `is-active` exits non-zero for "activating", which is the state of a
    // oneshot service while it runs
    let state = match systemctl(&["is-active", SERVICE]) {
        Ok(state) | Err(state) => state,
    };
    state == "active" || state == "activating"
}

/// The watcher is running.
pub fn watch_running() -> bool {
    matches!(systemctl(&["is-active", WATCH_SERVICE]).as_deref(), Ok("active"))
}

fn unit_path(name: &str) -> PathBuf {
    paths::systemd_user_dir().join(name)
}

pub fn units_installed() -> bool {
    unit_path(SERVICE).exists() && unit_path(TIMER).exists()
}

fn write_if_changed(path: &Path, text: &str) -> io::Result<()> {
    if fs::read_to_string(path).is_ok_and(|current| current == text) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    crate::util::write_atomic(path, text.as_bytes())
}

/// Writes the service and timer units for `exe` and turns the timer on.
pub fn install_units(exe: &Path, interval_minutes: u32) -> Result<(), String> {
    write_if_changed(&unit_path(SERVICE), &service_unit(exe)).map_err(|e| e.to_string())?;
    write_if_changed(&unit_path(TIMER), &timer_unit(interval_minutes)).map_err(|e| e.to_string())?;
    write_if_changed(&unit_path(WATCH_SERVICE), &watch_unit(exe)).map_err(|e| e.to_string())?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", TIMER])?;
    // a changed interval only takes effect when the timer is restarted
    systemctl(&["restart", TIMER])?;
    // (restarted, so that a new version of the program takes over)
    systemctl(&["enable", WATCH_SERVICE])?;
    systemctl(&["restart", WATCH_SERVICE]).map(drop)
}

/// Turns the timer and the watcher off and removes the units. A run in
/// progress is not stopped.
pub fn remove_units() -> Result<(), String> {
    let _ = systemctl(&["disable", "--now", TIMER]);
    let _ = systemctl(&["disable", "--now", WATCH_SERVICE]);
    for name in [TIMER, WATCH_SERVICE, SERVICE] {
        match fs::remove_file(unit_path(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    systemctl(&["daemon-reload"]).map(drop)
}

/// Starts a run now, without waiting for it.
pub fn start_service() -> Result<(), String> {
    systemctl(&["start", "--no-block", SERVICE]).map(drop)
}

/// Stops the run in progress.
pub fn stop_service() -> Result<(), String> {
    systemctl(&["stop", "--no-block", SERVICE]).map(drop)
}

pub fn autostart_file() -> PathBuf {
    paths::autostart_dir().join(format!("{}.desktop", crate::APP_ID))
}

pub fn set_autostart(gui_exe: &Path, enabled: bool) -> io::Result<()> {
    let file = autostart_file();
    if enabled {
        write_if_changed(&file, &autostart_entry(gui_exe))
    } else {
        match fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote(Path::new("/usr/bin/pds")), "/usr/bin/pds");
        assert_eq!(quote(Path::new("/home/a b/pds")), "\"/home/a b/pds\"");
        assert_eq!(quote(Path::new("/x/100%/p\"q")), "\"/x/100%%/p\\\"q\"");
    }

    #[test]
    fn units() {
        let service = service_unit(Path::new("/home/me/.local/bin/proton-drive-sync"));
        assert!(service.contains("\nExecStart=/home/me/.local/bin/proton-drive-sync sync\n"));
        assert!(service.contains("\nExecStopPost=/home/me/.local/bin/proton-drive-sync mark-result\n"));
        assert!(service.contains("\nSuccessExitStatus=3\n"));
        // stopping signals the sync alone, which stops the Proton CLI it started itself
        assert!(service.contains("\nKillMode=mixed\n"));
        assert!(service.contains("Type=oneshot") && service.ends_with("IOSchedulingClass=idle\n"));
        assert!(!service.contains("[Install]"), "the service is started by the timer only");
        let timer = timer_unit(45);
        assert!(timer.contains("\nOnUnitInactiveSec=45min\n") && timer.contains("WantedBy=timers.target"));
        let watch = watch_unit(Path::new("/home/me/.local/bin/proton-drive-sync"));
        assert!(watch.contains("\nExecStart=/home/me/.local/bin/proton-drive-sync watch\n") && watch.contains("Restart=on-failure"));
        assert!(watch.contains("WantedBy=default.target"), "the watcher starts at login");
        let entry = autostart_entry(Path::new("/opt/pds gui"));
        assert!(entry.contains("\nExec=\"/opt/pds gui\" --background\n"));
    }
}
