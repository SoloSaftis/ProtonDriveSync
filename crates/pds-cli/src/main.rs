//! `proton-drive-sync`: runs the sync (this is what the systemd timer starts)
//! and a few commands to look at and control it from a terminal.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pds_core::cli::Cancel;
use pds_core::config::{Config, Pair};
use pds_core::engine;
use pds_core::links::{self, Decision, HeldItem};
use pds_core::{events, history, paths, systemd, util, watch};

mod mcp;

const USAGE: &str = "\
Usage: proton-drive-sync [COMMAND]

Commands:
  sync [--pair ID] [--force] [--full] [--dry-run]
                               Sync every enabled folder now (the default command).
                               --pair syncs one folder; --force runs even when paused;
                               --full looks through every Drive folder, also those
                               that seem to hold nothing new (this finds what was
                               only renamed on Drive at once); --dry-run tells what a
                               sync would rename, move, remove, fetch and send, and
                               changes nothing.
  status [--json]              Show the state of each synced folder.
  changes [--pair ID]          Show the files that wait for your decision: files that
                               are here and no longer on Proton Drive, and files that
                               were deleted here (many at once) and are still on Drive.
  changes remove [PATH...]     At the next sync, move them to the trash: here for files
                               no longer on Drive, Drive's trash for files deleted here.
                               All of them, or only those at the paths given (as listed).
  changes keep [PATH...]       Keep them: files no longer on Drive are uploaded again,
                               files deleted here are fetched from Drive again.
  pause                        Pause syncing: end the run in progress, skip automatic
                               runs and show the folders as paused (what Pause sync
                               and Quit in the tray do). Also: stop.
  resume                       Sync again: automatic runs are back on and a run starts
                               now. Also: start.
  timer on | off | status      Install and enable, or remove, the systemd user timer
                               that runs the sync in the background, and the watcher
                               that starts a sync as soon as something changes.
  events status                Tell whether changes on Proton Drive are told at once:
                               whether the events helper is set, signed in and used.
  events on [PATH] | off       Use the events helper (PATH, or the one the setup
                               installed), or stop using it. The helper is a second
                               program that only reads which items changed on Drive.
                               It is not Proton's program and has a login of its own.
  events sign-in | sign-out    Sign the events helper in (in your browser) or out.
  mcp                          Serve these commands to an AI agent (Claude Code,
                               Claude Desktop or another MCP client) over standard
                               input and output. Nothing uses it unless such a client
                               is set up to start it.
  watch                        Used by the background service: starts a sync as soon
                               as something changes here or on Proton Drive.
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

/// A line of a sync's output. (A sync goes on when nobody reads what it
/// says any more: a closed pipe never ends it.)
fn log(msg: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout().lock(), "{msg}");
}

fn cmd_sync(args: &[String]) -> Result<ExitCode, String> {
    let mut only: Option<String> = None;
    let mut force = false;
    let mut full = false;
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--force" => force = true,
            "--full" => full = true,
            "--dry-run" => dry_run = true,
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
    if dry_run {
        if full {
            return Err("--dry-run tells what a sync without --full would do: leave one of the two out".into());
        }
        let cancel = Cancel::new();
        stop_on_signals(&cancel);
        let result = engine::preview(&config, &paths::state_dir(), only.as_deref(), &cancel, &log);
        return Ok(match result {
            engine::RunResult::Busy => ExitCode::FAILURE,
            result if result.stopped() => ExitCode::from(engine::STOPPED_EXIT),
            result if result.success() => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        });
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
    let verdict = pds_core::verdict::check(&config, &state_dir, util::now_secs());
    // what each folder shows as a whole: on its entry in the file manager's Places and on the folder itself
    let shown = pds_core::shown::folder_states(&config, &state_dir, running, &verdict);
    let pairs: Vec<serde_json::Value> = config
        .pairs
        .iter()
        .map(|pair| {
            let dir = pair.state_dir();
            let shows = shown.iter().find(|(local, _)| pair.enabled && *local == pair.local_path()).map(|(_, state)| state.as_str());
            serde_json::json!({
                "id": pair.id,
                "enabled": pair.enabled,
                "local": pair.local_path(),
                "remote": pair.remote,
                "status": util::read_trimmed(&dir.join("status")),
                "shows": shows,
                "last_success": util::mtime_secs(&dir.join("last-success")),
                "verification_pending": dir.join("download-in-progress").exists(),
            })
        })
        .collect();
    if json {
        let doc = serde_json::json!({
            "synced": verdict.synced,
            "verdict": verdict.headline,
            "verdict_detail": verdict.detail,
            "waiting": verdict.waiting,
            "held": verdict.held,
            "last_complete_sync": verdict.last_complete,
            "running": running,
            "paused": config.paused,
            "timer_enabled": systemd::timer_enabled(),
            "watching": config.watch && systemd::watch_running(),
            "drive_events": events::Helper::find(&config.events_path).is_some(),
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
    if verdict.held > 0 {
        println!("  See and answer with: proton-drive-sync changes");
    }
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
    let helper = events::Helper::find(&config.events_path).is_some();
    if !config.watch {
        println!("Sync at once when something changes: off in the settings.");
    } else if !systemd::watch_running() {
        println!("Sync at once when something changes: the watcher is not running (start it with: proton-drive-sync timer on).");
    } else if helper {
        println!("Sync at once when something changes: on, here and on Proton Drive.");
    } else {
        println!("Sync at once when something changes: on for changes here. Changes on Proton Drive are found by the timer's syncs (see: proton-drive-sync events status).");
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
        if let Some(shows) = info["shows"].as_str() {
            println!("  shown in the file manager as: {shows}");
        }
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

/// One held item as `changes` lists it.
fn held_line(pair: &Pair, item: &HeldItem) -> String {
    let what = if item.dir {
        format!("folder with {} file(s)", item.files)
    } else if item.proven || item.gone_here {
        "file".to_string()
    } else {
        format!("file, {}, last changed {}", util::format_size(Some(item.size)), local_time(item.mtime / 1_000_000_000))
    };
    let why = match (item.gone_here, item.proven) {
        (true, _) => "deleted here, still on Drive",
        (_, true) => "deleted on Drive",
        _ => "not on Drive",
    };
    format!("    {}  ({what}; {why})\n      {}", item.path, paths::display_path(&pair.local_path().join(&item.path)))
}

/// A path given to `changes remove` or `changes keep`, as the held items
/// are listed: relative to the synced folder. A path of the file itself
/// (absolute, or from the home folder) inside `pair`'s folder is taken too.
fn held_path(pair: &Pair, given: &str) -> Option<String> {
    let trimmed = given.trim_end_matches('/');
    if given.starts_with('/') || given.starts_with('~') {
        let full = paths::expand_tilde(trimmed);
        let rel = full.strip_prefix(pair.local_path()).ok()?;
        return rel.to_str().filter(|rel| !rel.is_empty()).map(str::to_string);
    }
    Some(trimmed.trim_start_matches("./").to_string())
}

fn cmd_changes(args: &[String]) -> Result<ExitCode, String> {
    let mut only: Option<String> = None;
    let mut decision: Option<Decision> = None;
    let mut given: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--pair" => only = Some(iter.next().ok_or("--pair needs the id of a synced folder")?.clone()),
            "remove" if decision.is_none() => decision = Some(Decision::Remove),
            "keep" if decision.is_none() => decision = Some(Decision::Keep),
            other if other.starts_with("--") => return Err(format!("unknown option for changes: {other}")),
            other if decision.is_some() => given.push(other.to_string()),
            other => return Err(format!("unknown command for changes: {other} (use remove or keep)")),
        }
    }
    let config = Config::try_load()?;
    if let Some(id) = &only {
        if !config.pairs.iter().any(|p| &p.id == id) {
            let known: Vec<&str> = config.pairs.iter().map(|p| p.id.as_str()).collect();
            return Err(format!("no synced folder with id “{id}” (known: {})", known.join(", ")));
        }
    }
    // (only folders whose renames, moves and deletions are synced have anything to ask)
    let pairs: Vec<&Pair> =
        config.enabled_pairs().filter(|pair| config.follows_changes(pair) && only.as_ref().is_none_or(|id| &pair.id == id)).collect();
    if !config.sync_moves_and_deletions {
        println!("Syncing renames, moves and deletions is switched off in the settings: nothing is removed, and nothing is asked.");
    }

    let Some(decision) = decision else {
        // what waits, and what was answered and waits for the next sync
        let (mut waiting, mut waiting_gone, mut answered) = (0u64, 0u64, 0usize);
        for pair in &pairs {
            let state = pair.state_dir();
            let items = links::undecided(&state);
            let answers = links::answers_waiting(&state);
            answered += answers.len();
            if items.is_empty() {
                continue;
            }
            let count = |gone: bool| items.iter().filter(|item| item.gone_here == gone).map(|item| item.files.max(1)).sum::<u64>();
            let (files, gone) = (count(false), count(true));
            waiting += files;
            waiting_gone += gone;
            println!("{} ↔ {}", paths::display_path(&pair.local_path()), pair.remote);
            match files {
                0 => {}
                1 => println!("  1 file here is no longer on Proton Drive, and is neither removed nor uploaded until you decide:"),
                n => println!("  {n} files here are no longer on Proton Drive, and are neither removed nor uploaded until you decide:"),
            }
            for item in items.iter().filter(|item| !item.gone_here) {
                println!("{}", held_line(pair, item));
            }
            match gone {
                0 => {}
                1 => println!("  1 file was deleted here and is still on Proton Drive. It is neither moved to Drive's trash nor fetched again until you decide:"),
                n => println!("  {n} files were deleted here and are still on Proton Drive. They are neither moved to Drive's trash nor fetched again until you decide:"),
            }
            for item in items.iter().filter(|item| item.gone_here) {
                println!("{}", held_line(pair, item));
            }
            if gone > 0 {
                println!(
                    "  “deleted here, still on Drive”: more files were deleted here at once than go to Drive's trash without asking ({}),",
                    config.removal_limit
                );
                println!("  or the folder they were in is not the one that was synced before.");
            }
            if items.iter().any(|item| !item.proven && !item.gone_here) {
                println!("  “not on Drive”: the file was here at the last complete sync, and Drive does not have it now. Most likely it was");
                println!("  deleted on Drive (on the web, or by another device) before this program began to remember deletions.");
            }
            if items.iter().any(|item| item.proven) {
                println!(
                    "  “deleted on Drive”: more files were deleted on Drive at once than are removed here without asking ({}).",
                    config.removal_limit
                );
            }
            println!();
        }
        if waiting + waiting_gone == 0 {
            println!("Nothing waits for your decision.");
        }
        if waiting > 0 {
            println!("To move what is here and no longer on Drive to the trash here (the desktop's trash, from where it can be put back):");
            println!("  proton-drive-sync changes remove");
            println!("To keep it here and upload it to Proton Drive again:");
            println!("  proton-drive-sync changes keep");
        }
        if waiting_gone > 0 {
            println!("To move what was deleted here to Proton Drive's trash (from where it can be put back; nothing is deleted for good):");
            println!("  proton-drive-sync changes remove");
            println!("To fetch it from Proton Drive again:");
            println!("  proton-drive-sync changes keep");
        }
        if waiting > 0 && waiting_gone > 0 {
            println!("Both kinds are listed: give the paths to answer for one kind only.");
        }
        if waiting + waiting_gone > 0 {
            println!("To decide about a part of it only, add the paths as listed above (in quotes if they have spaces).");
        }
        if answered > 0 {
            println!("{answered} answer(s) of yours are carried out by the next sync (start one now with: proton-drive-sync sync).");
        }
        return Ok(ExitCode::SUCCESS);
    };

    // the paths given, for each folder pair: every one has to be something that waits
    let mut chosen: Vec<(&Pair, Vec<String>)> = Vec::new();
    let mut unknown: Vec<&String> = Vec::new();
    for pair in &pairs {
        chosen.push((pair, Vec::new()));
    }
    for path in &given {
        let mut found = false;
        for (pair, paths) in &mut chosen {
            let Some(rel) = held_path(pair, path) else { continue };
            if links::undecided(&pair.state_dir()).iter().any(|item| item.path == rel) {
                paths.push(rel);
                found = true;
            }
        }
        if !found {
            unknown.push(path);
        }
    }
    if !unknown.is_empty() {
        let list: Vec<String> = unknown.iter().map(|path| format!("“{path}”")).collect();
        return Err(format!("not waiting for a decision: {} (see: proton-drive-sync changes). Nothing was decided.", list.join(", ")));
    }
    // what the answer is for: items that are here and not on Drive, and items that were deleted here
    let (mut there, mut here) = (0usize, 0usize);
    for (pair, paths) in &chosen {
        if given.is_empty() || !paths.is_empty() {
            for item in links::undecided(&pair.state_dir()).iter().filter(|item| paths.is_empty() || paths.contains(&item.path)) {
                match item.gone_here {
                    true => here += 1,
                    false => there += 1,
                }
            }
        }
    }
    if given.is_empty() && there > 0 && here > 0 {
        return Err("two kinds of items wait: files that are here and no longer on Drive, and files that were deleted here and are still on Drive. \
                    One answer means something else for each: give the paths it is for (see: proton-drive-sync changes). Nothing was decided."
            .into());
    }
    let mut count = 0;
    for (pair, paths) in &chosen {
        if given.is_empty() || !paths.is_empty() {
            count += links::decide(&pair.state_dir(), decision, paths).map_err(|e| format!("could not note the decision: {e}"))?;
        }
    }
    if count == 0 {
        println!("Nothing waits for your decision.");
        return Ok(ExitCode::SUCCESS);
    }
    if there > 0 {
        match decision {
            Decision::Remove => println!("{there} item(s) are moved to the trash here by the next sync, each only if it did not change since."),
            Decision::Keep => println!("{there} item(s) stay here, and the next sync uploads them to Proton Drive again."),
        }
    }
    if here > 0 {
        match decision {
            Decision::Remove => println!("{here} item(s) that were deleted here are moved to Proton Drive's trash by the next sync, each only if Drive still has it as it was here."),
            Decision::Keep => println!("{here} item(s) that were deleted here are fetched from Proton Drive again by the next sync."),
        }
    }
    println!("The next sync does it; start one now with: proton-drive-sync sync");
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

/// Starts a sync in the background for the watcher.
fn start_sync() -> Result<(), String> {
    if systemd::units_installed() && systemd::available() {
        return systemd::start_service();
    }
    // without the timer's units: a sync of its own, which goes on when the watcher ends
    let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = std::process::Command::new(exe);
    command.arg("sync").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn cmd_watch() -> Result<ExitCode, String> {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    loop {
        let config = Config::load();
        match watch::run(&config, &paths::state_dir(), &start_sync, &STOP, &log) {
            watch::Ended::Stopped => return Ok(ExitCode::SUCCESS),
            watch::Ended::SettingsChanged => log("the settings changed: watching with the new ones"),
        }
    }
}

fn cmd_events(args: &[String]) -> Result<ExitCode, String> {
    let mut config = Config::load();
    let helper = || events::Helper::find(&config.events_path);
    const NOT_SET: &str = "No events helper is set. Build it with helper/build.sh, then: proton-drive-sync events on";
    match args.first().map(String::as_str) {
        Some("status") | None => {
            let Some(helper) = helper() else {
                println!("Changes on Proton Drive are found by the timer's syncs: no events helper is set.");
                if events::default_path().is_file() {
                    println!("One is installed at {}. Use it with: proton-drive-sync events on", paths::display_path(&events::default_path()));
                }
                return Ok(ExitCode::SUCCESS);
            };
            println!("Events helper: {}", paths::display_path(helper.program()));
            match helper.signed_in() {
                Ok(true) => println!("  signed in; Proton Drive answers it."),
                Ok(false) => println!("  not signed in. Sign it in with: proton-drive-sync events sign-in"),
                Err(err) => println!("  it could not ask Proton Drive now: {err}"),
            }
            for pair in config.enabled_pairs() {
                let follows = events::Position::load(&pair.state_dir()).is_some();
                println!(
                    "  {}: {}",
                    paths::display_path(&pair.local_path()),
                    if follows { "changes on Drive are told at once" } else { "not yet (from its next complete sync on, if it syncs both ways)" }
                );
            }
            println!("{}", if config.watch && systemd::watch_running() { "The watcher is running: a change starts a sync." } else { "The watcher is not running: what Drive tells is used by the timer's syncs." });
        }
        Some("on") => {
            let path = match args.get(1) {
                Some(path) => paths::expand_tilde(path),
                None => events::default_path(),
            };
            if !path.is_file() {
                return Err(format!("{} is not there. {NOT_SET} [PATH]", path.display()));
            }
            config.events_path = path.display().to_string();
            config.save().map_err(|e| format!("could not save the settings: {e}"))?;
            println!("The events helper is set: {}", paths::display_path(&path));
            match events::Helper::new(path).signed_in() {
                Ok(true) => println!("It is signed in. From the next sync on, changes on Proton Drive are told at once."),
                Ok(false) => println!("It is not signed in yet. Sign it in with: proton-drive-sync events sign-in"),
                Err(err) => println!("It could not ask Proton Drive now: {err}"),
            }
        }
        Some("off") => {
            config.events_path.clear();
            config.save().map_err(|e| format!("could not save the settings: {e}"))?;
            events::note_signed_out(&paths::state_dir(), false);
            println!("The events helper is no longer used: changes on Proton Drive are found by the timer's syncs. (It stays signed in; sign it out with: proton-drive-sync events sign-out, after turning it on again.)");
        }
        Some("sign-in") => {
            let helper = helper().or_else(|| Some(events::default_path()).filter(|path| path.is_file()).map(events::Helper::new)).ok_or(NOT_SET)?;
            println!("The events helper is a third-party program, not officially supported by Proton.");
            let status = std::process::Command::new(helper.program()).args(["auth", "login"]).status().map_err(|e| format!("could not run the events helper: {e}"))?;
            if !status.success() {
                return Err("the events helper was not signed in".into());
            }
            events::note_signed_out(&paths::state_dir(), false);
            if config.events_path.is_empty() {
                println!("Use it with: proton-drive-sync events on");
            }
        }
        Some("sign-out") => {
            let helper = helper().or_else(|| Some(events::default_path()).filter(|path| path.is_file()).map(events::Helper::new)).ok_or(NOT_SET)?;
            helper.sign_out().map_err(|e| e.to_string())?;
            println!("The events helper is signed out.");
        }
        Some(other) => return Err(format!("unknown events command: {other} (use status, on, off, sign-in or sign-out)")),
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_timer(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("on") => {
            let config = Config::load();
            let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
            systemd::install_units(&exe, config.interval_minutes)?;
            println!("The sync now runs every {} minutes in the background, and at once when something changes.", config.interval_minutes);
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

/// Serves the commands to an MCP client until it closes standard input.
fn cmd_mcp() -> Result<ExitCode, String> {
    let program = std::env::current_exe().map_err(|e| format!("could not find this program: {e}"))?;
    mcp::Server::new(program).serve(std::io::stdin().lock(), std::io::stdout().lock()).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (command, rest) = match args.split_first() {
        // sync's options without a command belong to `sync`
        Some((first, _)) if first == "--force" || first == "--pair" || first == "--full" || first == "--dry-run" => ("sync", &args[..]),
        Some((first, rest)) => (first.as_str(), rest),
        None => ("sync", &args[..]),
    };
    // A report that is piped into `head` or `grep -q` ends quietly when its
    // reader has enough, like other programs do. (Not the commands that sync
    // or change something: those go on, whoever listens.)
    if matches!(command, "status" | "changes" | "help" | "--help" | "-h" | "version" | "--version" | "-V") {
        // SAFETY: only sets a signal's action back to the system's default, before any thread is started.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let result = match command {
        "sync" => cmd_sync(rest),
        "mark-result" | "--mark-result" => Ok(cmd_mark_result()),
        "status" => cmd_status(rest),
        "changes" => cmd_changes(rest),
        "stop" | "pause" => cmd_stop(),
        "start" | "resume" => cmd_start(),
        "handover" => cmd_handover(),
        "timer" => cmd_timer(rest),
        "events" => cmd_events(rest),
        "watch" => cmd_watch(),
        "mcp" => cmd_mcp(),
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
