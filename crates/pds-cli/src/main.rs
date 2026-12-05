//! `proton-drive-sync`: runs the sync (this is what the systemd timer starts)
//! and a few commands to look at and control it from a terminal.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pds_core::cli::Cancel;
use pds_core::config::Config;
use pds_core::engine;
use pds_core::{history, paths, systemd, util};

const USAGE: &str = "\
Usage: proton-drive-sync [COMMAND]

Commands:
  sync [--pair ID] [--force] [--full]
                               Sync every enabled folder now (the default command).
                               --pair syncs one folder; --force runs even when paused;
                               --full looks through every Drive folder, also those
                               that seem to hold nothing new.
  status [--json]              Show the state of each synced folder.
  pause                        Pause syncing: end the run in progress, skip automatic
                               runs and show the folders as paused (what Pause sync
                               and Quit in the tray do). Also: stop.
  resume                       Sync again: automatic runs are back on and a run starts
                               now. Also: start.
  timer on | off | status      Install and enable, or remove, the systemd user timer
                               that runs the sync in the background.
  autostart on | off | status  Show the tray icon (the window, hidden) at login.
  handover                     Used by the setup after an update: a sync still running
                               the older version is stopped and this one carries on.
  mark-result                  Used by the systemd service after a run has stopped.
  help | version
";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// SIGTERM and SIGINT stop the transfer in progress; the engine then leaves
/// the folder marked for verification, exactly as after a crash.
fn stop_on_signals(cancel: &Cancel) {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    let cancel = cancel.clone();
    std::thread::spawn(move || loop {
        if STOP.load(Ordering::SeqCst) {
            cancel.cancel();
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    });
}

fn log(msg: &str) {
    println!("{msg}");
}

fn cmd_sync(args: &[String]) -> Result<ExitCode, String> {
    let mut only: Option<String> = None;
    let mut force = false;
    let mut full = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--force" => force = true,
            "--full" => full = true,
            "--pair" => only = Some(iter.next().ok_or("--pair needs the id of a synced folder")?.clone()),
            other => return Err(format!("unknown option for sync: {other}")),
        }
    }
    let config = Config::try_load()?;
    if let Some(id) = &only {
        if !config.pairs.iter().any(|p| &p.id == id) {
            let known: Vec<&str> = config.pairs.iter().map(|p| p.id.as_str()).collect();
            return Err(format!("no synced folder with id “{id}” (known: {})", known.join(", ")));
        }
    }
    // (not under a run in progress: it is using what it knows, and this one will not run)
    if full && !engine::is_running(&paths::state_dir()) {
        for pair in config.enabled_pairs().filter(|pair| only.as_ref().is_none_or(|id| &pair.id == id)) {
            engine::forget_seen(&paths::state_dir(), &pair.id);
        }
    }
    let cancel = Cancel::new();
    stop_on_signals(&cancel);
    let result = engine::run(&config, &paths::state_dir(), only.as_deref(), force, true, &cancel, &log);
    Ok(if result.stopped() {
        ExitCode::from(engine::STOPPED_EXIT)
    } else if result.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_mark_result() -> ExitCode {
    // systemd sets these for ExecStopPost; a run that was asked to stop has
    // already left its folders as they should be
    if std::env::var("EXIT_STATUS").as_deref() == Ok(&engine::STOPPED_EXIT.to_string()) {
        return ExitCode::SUCCESS;
    }
    let good = std::env::var("SERVICE_RESULT").as_deref() == Ok("success")
        && matches!(std::env::var("EXIT_STATUS").as_deref(), Ok("0") | Err(_));
    engine::mark_result(&Config::load(), &paths::state_dir(), good, true);
    ExitCode::SUCCESS
}

fn local_time(secs: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(secs, 0).single() {
        Some(time) => time.format("%Y-%m-%d %H:%M").to_string(),
        None => secs.to_string(),
    }
}

fn cmd_status(args: &[String]) -> Result<ExitCode, String> {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err("status takes only --json".into()),
    };
    let config = Config::load();
    let state_dir = paths::state_dir();
    let running = engine::is_running(&state_dir);
    let pairs: Vec<serde_json::Value> = config
        .pairs
        .iter()
        .map(|pair| {
            let dir = pair.state_dir();
            serde_json::json!({
                "id": pair.id,
                "enabled": pair.enabled,
                "local": pair.local_path(),
                "remote": pair.remote,
                "status": util::read_trimmed(&dir.join("status")),
                "last_success": util::mtime_secs(&dir.join("last-success")),
                "verification_pending": dir.join("download-in-progress").exists(),
            })
        })
        .collect();
    let verdict = pds_core::verdict::check(&config, &state_dir, util::now_secs());
    if json {
        let doc = serde_json::json!({
            "synced": verdict.synced,
            "verdict": verdict.headline,
            "verdict_detail": verdict.detail,
            "waiting": verdict.waiting,
            "last_complete_sync": verdict.last_complete,
            "running": running,
            "paused": config.paused,
            "timer_enabled": systemd::timer_enabled(),
            "interval_minutes": config.interval_minutes,
            "progress": engine::Progress::load(&state_dir),
            "pairs": pairs,
            "last_run": history::load(&state_dir).last(),
        });
        println!("{}", serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?);
        return Ok(ExitCode::SUCCESS);
    }
    // the answer first: are we all synced?
    println!("{} {}", if verdict.synced { "✔" } else { "✘" }, verdict.headline);
    println!("  {}", verdict.detail);
    if let Some(secs) = verdict.last_complete {
        println!("  Last complete sync: {}", local_time(secs));
    }
    println!();
    println!(
        "{}{}",
        if running { "A sync is running." } else { "No sync is running." },
        if config.paused { " Syncing is paused (resume it with: proton-drive-sync resume)." } else { "" }
    );
    if systemd::timer_enabled() {
        println!("Background timer: on, every {} minutes.", config.interval_minutes);
    } else {
        println!("Background timer: off (turn it on with: proton-drive-sync timer on).");
    }
    let history = history::load(&state_dir);
    let stopped = history.last().is_some_and(|last| last.stopped);
    for (pair, info) in config.pairs.iter().zip(&pairs) {
        println!();
        println!("{} ↔ {}{}", paths::display_path(&pair.local_path()), pair.remote, if pair.enabled { "" } else { "  (disabled)" });
        let status = match info["status"].as_str() {
            Some("synced") => "up to date",
            Some("syncing") if running => "syncing",
            Some("syncing") if stopped => "stopped; the next sync goes on from there",
            Some("syncing") => "interrupted",
            Some("failed") => "last sync failed",
            Some("paused") => "paused",
            _ => "never synced",
        };
        println!("  status: {status}");
        match info["last_success"].as_i64() {
            Some(secs) => println!("  last completed sync: {}", local_time(secs)),
            None => println!("  last completed sync: never"),
        }
        if info["verification_pending"] == true && !running {
            println!("  an interrupted download will be checked at the start of the next sync");
        }
    }
    if let Some(last) = history.last() {
        println!();
        println!("Last run ({}): {}", local_time(last.finished), last.summary());
        for error in last.errors.iter().take(5) {
            println!("  {}", error.lines().next().unwrap_or(""));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Seconds a run gets to finish its current step after being asked to stop.
const STOP_PATIENCE: Duration = Duration::from_secs(30);

fn cmd_stop() -> Result<ExitCode, String> {
    let mut config = Config::load();
    config.paused = true;
    config.save().map_err(|e| format!("could not save the settings: {e}"))?;
    if engine::stop_runs(&config, &paths::state_dir(), true, STOP_PATIENCE, true) {
        println!("Syncing is paused. Resume it with: proton-drive-sync resume");
        Ok(ExitCode::SUCCESS)
    } else {
        Err("syncing is paused, but a run is still finishing; the folders show it when it ends".into())
    }
}

/// Seconds a run of an older version gets to stop after an update.
const HANDOVER_PATIENCE: Duration = Duration::from_secs(60);

/// Run by the setup after an update: a sync still running the replaced
/// program (an older version, with older rules) is stopped and this version
/// carries on with it at once.
fn cmd_handover() -> Result<ExitCode, String> {
    let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
    let stopped = engine::stop_outdated_runs(&paths::state_dir(), &exe, HANDOVER_PATIENCE);
    if stopped == 0 {
        println!("No sync of an older version is running.");
        return Ok(ExitCode::SUCCESS);
    }
    if Config::load().paused {
        println!("Stopped the sync of the older version; syncing is paused.");
    } else if systemd::units_installed() && systemd::available() {
        systemd::start_service()?;
        println!("Stopped the sync of the older version; this version carries on with it now.");
    } else {
        println!("Stopped the sync of the older version; this version carries on with it at the next sync.");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_start() -> Result<ExitCode, String> {
    let mut config = Config::load();
    config.paused = false;
    config.save().map_err(|e| format!("could not save the settings: {e}"))?;
    if systemd::units_installed() && systemd::available() {
        systemd::start_service()?;
        println!("Syncing is on again; a run has started in the background.");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("Syncing is on again.");
        cmd_sync(&[])
    }
}

fn cmd_timer(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("on") => {
            let config = Config::load();
            let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
            systemd::install_units(&exe, config.interval_minutes)?;
            println!("The sync now runs every {} minutes in the background.", config.interval_minutes);
        }
        Some("off") => {
            systemd::remove_units()?;
            println!("The background timer is off.");
        }
        Some("status") | None => println!("{}", if systemd::timer_enabled() { "on" } else { "off" }),
        Some(other) => return Err(format!("unknown timer command: {other} (use on, off or status)")),
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_autostart(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("on") => {
            let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
            let gui = exe.with_file_name("proton-drive-sync-gui");
            if !gui.is_file() {
                return Err(format!("{} is not installed", gui.display()));
            }
            systemd::set_autostart(&gui, true).map_err(|e| e.to_string())?;
            println!("The tray icon starts at login.");
        }
        Some("off") => {
            systemd::set_autostart(&PathBuf::new(), false).map_err(|e| e.to_string())?;
            println!("The tray icon no longer starts at login.");
        }
        Some("status") | None => println!("{}", if systemd::autostart_file().exists() { "on" } else { "off" }),
        Some(other) => return Err(format!("unknown autostart command: {other} (use on, off or status)")),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (command, rest) = match args.split_first() {
        // sync's options without a command belong to `sync`
        Some((first, _)) if first == "--force" || first == "--pair" || first == "--full" => ("sync", &args[..]),
        Some((first, rest)) => (first.as_str(), rest),
        None => ("sync", &args[..]),
    };
    let result = match command {
        "sync" => cmd_sync(rest),
        "mark-result" | "--mark-result" => Ok(cmd_mark_result()),
        "status" => cmd_status(rest),
        "stop" | "pause" => cmd_stop(),
        "start" | "resume" => cmd_start(),
        "handover" => cmd_handover(),
        "timer" => cmd_timer(rest),
        "autostart" => cmd_autostart(rest),
        "version" | "--version" | "-V" => {
            println!("proton-drive-sync {}", pds_core::VERSION);
            Ok(ExitCode::SUCCESS)
        }
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command: {other}\n\n{USAGE}")),
    };
    match result {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("proton-drive-sync: {msg}");
            ExitCode::from(2)
        }
    }
}
