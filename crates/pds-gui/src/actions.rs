//! Starting and stopping a sync run from the window or the tray.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use pds_core::{engine, paths};

use adw::prelude::*;

use crate::common::Ctx;

/// A run started from here (rather than by the systemd timer).
static CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// The `proton-drive-sync` program installed next to this one.
pub fn sync_program() -> PathBuf {
    let sibling = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("proton-drive-sync")));
    match sibling {
        Some(path) if path.is_file() => path,
        _ => PathBuf::from("proton-drive-sync"),
    }
}

/// Collects a finished child, so it does not linger as a zombie.
pub fn reap() {
    let mut child = CHILD.lock().unwrap();
    if child.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
        *child = None;
    }
}

/// Starts a run now, even when automatic runs are paused. Its output goes to
/// `manual-run.log` in the state directory.
pub fn sync_now() -> Result<(), String> {
    reap();
    let state_dir = paths::state_dir();
    std::fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
    let log = std::fs::File::create(state_dir.join("manual-run.log")).map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let mut command = Command::new(sync_program());
    command.args(["sync", "--force"]).stdin(Stdio::null()).stdout(log).stderr(log_err);
    // SAFETY: nice is async-signal-safe; the run should not slow the desktop down.
    unsafe {
        command.pre_exec(|| {
            libc::nice(10);
            Ok(())
        });
    }
    let child = command.spawn().map_err(|e| format!("Could not start {}: {e}", sync_program().display()))?;
    *CHILD.lock().unwrap() = Some(child);
    Ok(())
}

/// Stops syncing (Stop, and Quit): automatic runs are skipped from now on,
/// the run in progress ends, whoever started it, and the file manager shows
/// the folders as stopped. The waiting is done by `proton-drive-sync stop` in
/// its own session, so it finishes even when the window quits right away.
/// `in_place`: if that program cannot be started, do it here and wait.
pub fn stop_syncing(ctx: &Ctx, in_place: bool) {
    ctx.update_config(|c| c.paused = true);
    let mut command = Command::new(sync_program());
    command.arg("stop").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; the helper must outlive the window.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match command.spawn() {
        // reaped by a thread, so it never lingers as a zombie while the window runs
        Ok(mut helper) => drop(std::thread::spawn(move || helper.wait())),
        Err(_) => {
            let stop = || {
                let config = pds_core::config::Config::load();
                engine::stop_runs(&config, &paths::state_dir(), true, Duration::from_secs(30), true);
            };
            if in_place {
                stop();
            } else {
                drop(std::thread::spawn(stop));
            }
        }
    }
}

/// Starts syncing again (Start): automatic runs are back on and a run starts now.
pub fn start_syncing(ctx: &Ctx) -> Result<(), String> {
    ctx.update_config(|c| c.paused = false);
    sync_now()
}

/// Quit from the tray or the menu: syncing stops with the app, and stays
/// stopped until Start, also after the app is opened again.
pub fn quit(ctx: &Ctx, app: &adw::Application) {
    if !pds_core::config::Config::load().paused {
        stop_syncing(ctx, true);
    }
    app.quit();
}

/// Starts the app again, on its Settings page, without stopping syncing: for
/// a setting that the window only reads when it is built. A small shell
/// waits until this process is gone (a second one would only wake it).
pub fn restart(app: &adw::Application) {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut command = Command::new("sh");
    command
        .args(["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec \"$2\" --page settings", "sh"])
        .arg(std::process::id().to_string())
        .arg(exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; the shell must outlive the window.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    if command.spawn().is_ok() {
        app.quit();
    }
}
