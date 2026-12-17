//! `proton-drive-sync mcp`: a Model Context Protocol server on standard
//! input and output, so that an AI agent (Claude Code, Claude Desktop and
//! other MCP clients) can use this program's commands as tools.
//!
//! Each tool runs one command of this same program, as a terminal would, and
//! answers with what it printed. Nothing here syncs, signs in or decides on
//! its own: the agent's client asks the person before a tool that changes
//! something, as the tools' annotations tell it. The commands only the
//! background services use (`watch`, `handover`, `mark-result`) are not
//! offered.
//!
//! Messages are JSON-RPC 2.0, one per line.

use std::io::{self, BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// The longest a command may take before it is stopped (a sync is started
/// in the background instead, and a dry run may take this long).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Told to the agent at the start.
const INSTRUCTIONS: &str = "Proton Drive Sync keeps local folders in step with Proton Drive. \
Start with `status` to see each synced folder's state and whether a sync is running. \
`sync` starts a sync in the background and returns at once; follow it with `status`. \
Use `sync` with dry_run to see what a sync would do without changing anything. \
`changes` lists files that wait for the person's decision; `changes_keep` and `changes_remove` \
decide about them, so ask the person first. Signing the events helper in opens the person's browser.";

/// Whether a tool only reads, and whether what it changes is hard to undo.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Reads,
    Changes,
    Removes,
}

struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    kind: Kind,
    /// JSON Schema properties of its arguments.
    properties: fn() -> Value,
}

fn no_arguments() -> Value {
    json!({})
}

fn pair_argument() -> Value {
    json!({ "pair": { "type": "string", "description": "Only this synced folder (its id, as `status` shows it). All of them when left out." } })
}

fn changes_arguments() -> Value {
    json!({
        "paths": { "type": "array", "items": { "type": "string" }, "description": "The files to decide about, as `changes` lists them. Every waiting file when left out." },
        "pair": { "type": "string", "description": "Only this synced folder (its id)." }
    })
}

fn sync_arguments() -> Value {
    json!({
        "pair": { "type": "string", "description": "Only this synced folder (its id). All enabled ones when left out." },
        "force": { "type": "boolean", "description": "Run even when syncing is paused." },
        "full": { "type": "boolean", "description": "Look through every Drive folder, also those that seem to hold nothing new (finds renames on Drive at once; slower)." },
        "dry_run": { "type": "boolean", "description": "Only tell what the sync would rename, move, remove, fetch and send; change nothing. Waits for the answer." }
    })
}

fn events_on_arguments() -> Value {
    json!({ "path": { "type": "string", "description": "The events helper program. The one the setup installed when left out." } })
}

const TOOLS: &[Tool] = &[
    Tool { name: "status", title: "Sync status", description: "The state of each synced folder, whether a sync runs now and how far it is, and the last runs.", kind: Kind::Reads, properties: no_arguments },
    Tool { name: "sync", title: "Sync now", description: "Starts a sync of every enabled folder (or one) in the background and returns at once; its output goes to manual-run.log in the state folder. With dry_run it waits and returns what a sync would do, changing nothing.", kind: Kind::Changes, properties: sync_arguments },
    Tool { name: "changes", title: "Files waiting for a decision", description: "Lists the files that wait for the person's decision: files here that are no longer on Proton Drive, and files deleted here (many at once) that are still on Drive.", kind: Kind::Reads, properties: pair_argument },
    Tool { name: "changes_keep", title: "Keep waiting files", description: "Keeps files that wait for a decision: files no longer on Drive are uploaded again, files deleted here are fetched from Drive again, at the next sync.", kind: Kind::Changes, properties: changes_arguments },
    Tool { name: "changes_remove", title: "Remove waiting files", description: "Moves files that wait for a decision to the trash at the next sync: here for files no longer on Drive, Drive's trash for files deleted here. Ask the person first.", kind: Kind::Removes, properties: changes_arguments },
    Tool { name: "pause", title: "Pause syncing", description: "Ends the sync in progress, skips automatic syncs and shows the folders as paused, until resume.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "resume", title: "Resume syncing", description: "Turns automatic syncs back on and starts a sync now.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "timer_status", title: "Background sync status", description: "Whether the systemd user timer that syncs in the background, and the watcher, are installed and running.", kind: Kind::Reads, properties: no_arguments },
    Tool { name: "timer_on", title: "Turn background sync on", description: "Installs and enables the systemd user timer and the watcher that starts a sync as soon as something changes.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "timer_off", title: "Turn background sync off", description: "Removes the systemd user timer and the watcher: nothing syncs until a sync is started by hand.", kind: Kind::Removes, properties: no_arguments },
    Tool { name: "events_status", title: "Events helper status", description: "Whether changes on Proton Drive are told at once: whether the events helper is set, signed in and used.", kind: Kind::Reads, properties: no_arguments },
    Tool { name: "events_on", title: "Use the events helper", description: "Uses the events helper, a separate third-party program (not Proton's) that only reads which items changed on Drive.", kind: Kind::Changes, properties: events_on_arguments },
    Tool { name: "events_off", title: "Stop using the events helper", description: "Stops using the events helper: changes on Drive are found by the timed syncs.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "events_sign_in", title: "Sign the events helper in", description: "Opens the person's browser to sign the events helper in, and returns at once; check with events_status afterwards. The person signs in themselves.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "events_sign_out", title: "Sign the events helper out", description: "Signs the events helper out of Proton Drive.", kind: Kind::Removes, properties: no_arguments },
    Tool { name: "autostart_status", title: "Tray at login status", description: "Whether the tray icon starts at login.", kind: Kind::Reads, properties: no_arguments },
    Tool { name: "autostart_on", title: "Start the tray at login", description: "Starts the tray icon (with the window hidden) at login.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "autostart_off", title: "Do not start the tray at login", description: "No longer starts the tray icon at login.", kind: Kind::Changes, properties: no_arguments },
    Tool { name: "version", title: "Version", description: "This program's version.", kind: Kind::Reads, properties: no_arguments },
];

/// How a tool is carried out.
#[derive(Debug, PartialEq, Eq)]
enum Run {
    /// Runs the command and answers with what it printed.
    Wait(Vec<String>),
    /// Starts the command on its own and answers at once.
    Start { args: Vec<String>, log: Option<&'static str>, said: &'static str },
}

fn text_arg(args: &Value, name: &str) -> Result<Option<String>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        // (a value that looks like an option would be read as one)
        Some(Value::String(text)) if text.starts_with('-') => Err(format!("{name} may not start with “-”")),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{name} must be a string")),
    }
}

fn flag_arg(args: &Value, name: &str) -> Result<bool, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(on)) => Ok(*on),
        Some(_) => Err(format!("{name} must be true or false")),
    }
}

fn paths_arg(args: &Value) -> Result<Vec<String>, String> {
    match args.get("paths") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(path) if path.starts_with('-') => Err("a path may not start with “-”".to_string()),
                Value::String(path) if !path.is_empty() => Ok(path.clone()),
                _ => Err("paths must be a list of file paths".to_string()),
            })
            .collect(),
        Some(_) => Err("paths must be a list of file paths".into()),
    }
}

/// The command a tool runs, with its arguments checked.
fn command_for(tool: &str, args: &Value) -> Result<Run, String> {
    let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let with_pair = |mut command: Vec<String>| -> Result<Vec<String>, String> {
        if let Some(pair) = text_arg(args, "pair")? {
            command.extend(["--pair".to_string(), pair]);
        }
        Ok(command)
    };
    Ok(match tool {
        "status" => Run::Wait(words(&["status"])),
        "sync" => {
            let mut command = with_pair(words(&["sync"]))?;
            for (name, option) in [("force", "--force"), ("full", "--full")] {
                if flag_arg(args, name)? {
                    command.push(option.into());
                }
            }
            if flag_arg(args, "dry_run")? {
                command.push("--dry-run".into());
                Run::Wait(command)
            } else {
                Run::Start { args: command, log: Some("manual-run.log"), said: "The sync started in the background. Follow it with the status tool; its output goes to manual-run.log in the state folder." }
            }
        }
        "changes" => Run::Wait(with_pair(words(&["changes"]))?),
        "changes_keep" | "changes_remove" => {
            let mut command = with_pair(words(&["changes", if tool == "changes_keep" { "keep" } else { "remove" }]))?;
            command.extend(paths_arg(args)?);
            Run::Wait(command)
        }
        "pause" => Run::Wait(words(&["pause"])),
        "resume" => Run::Wait(words(&["resume"])),
        "timer_status" => Run::Wait(words(&["timer", "status"])),
        "timer_on" => Run::Wait(words(&["timer", "on"])),
        "timer_off" => Run::Wait(words(&["timer", "off"])),
        "events_status" => Run::Wait(words(&["events", "status"])),
        "events_on" => {
            let mut command = words(&["events", "on"]);
            command.extend(text_arg(args, "path")?);
            Run::Wait(command)
        }
        "events_off" => Run::Wait(words(&["events", "off"])),
        "events_sign_in" => Run::Start { args: words(&["events", "sign-in"]), log: None, said: "The person's browser opens to sign the events helper in. Check with events_status once they are done." },
        "events_sign_out" => Run::Wait(words(&["events", "sign-out"])),
        "autostart_status" => Run::Wait(words(&["autostart", "status"])),
        "autostart_on" => Run::Wait(words(&["autostart", "on"])),
        "autostart_off" => Run::Wait(words(&["autostart", "off"])),
        "version" => Run::Wait(words(&["version"])),
        other => return Err(format!("unknown tool: {other}")),
    })
}

fn tool_list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "title": tool.title,
                "description": tool.description,
                "inputSchema": { "type": "object", "properties": (tool.properties)(), "additionalProperties": false },
                "annotations": {
                    "title": tool.title,
                    "readOnlyHint": tool.kind == Kind::Reads,
                    "destructiveHint": tool.kind == Kind::Removes,
                    "idempotentHint": tool.kind == Kind::Reads,
                    "openWorldHint": true,
                }
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// Runs this program with `args` and gives back what it printed, and
/// whether it succeeded. Stopped after `COMMAND_TIMEOUT`.
fn wait_for(program: &Path, args: &[String]) -> (bool, String) {
    let child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return (false, format!("could not run {}: {e}", program.display())),
    };
    let readers: Vec<_> = [child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>), child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>)]
        .into_iter()
        .flatten()
        .map(|mut pipe| {
            std::thread::spawn(move || {
                let mut text = Vec::new();
                let _ = pipe.read_to_end(&mut text);
                String::from_utf8_lossy(&text).into_owned()
            })
        })
        .collect();
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > COMMAND_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let said: Vec<String> = readers.into_iter().filter_map(|r| r.join().ok()).map(|t| t.trim_end().to_string()).filter(|t| !t.is_empty()).collect();
    let mut text = said.join("\n");
    match status {
        Some(status) if status.success() => (true, if text.is_empty() { "Done.".into() } else { text }),
        Some(status) => (false, if text.is_empty() { format!("It ended with {status}.") } else { text }),
        None => {
            text.push_str(&format!("\nStopped: it took longer than {} minutes.", COMMAND_TIMEOUT.as_secs() / 60));
            (false, text)
        }
    }
}

/// Starts this program with `args` in a session of its own, so it goes on
/// after this server ends; its output goes to `log` in the state folder.
fn start(program: &Path, args: &[String], log: Option<&str>) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null());
    match log {
        Some(name) => {
            let state = pds_core::paths::state_dir();
            std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
            let file = std::fs::File::create(state.join(name)).map_err(|e| e.to_string())?;
            command.stderr(file.try_clone().map_err(|e| e.to_string())?).stdout(file);
        }
        None => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    // SAFETY: setsid and nice are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            libc::nice(10);
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| format!("could not start {}: {e}", program.display()))?;
    // reaped by a thread, so it never lingers as a zombie while the server runs
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub struct Server {
    /// This program, whose commands the tools run.
    program: PathBuf,
}

impl Server {
    pub fn new(program: PathBuf) -> Server {
        Server { program }
    }

    fn call(&self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let answer = |ok: bool, text: String| json!({ "content": [{ "type": "text", "text": text }], "isError": !ok });
        if !args.is_object() {
            return answer(false, "arguments must be an object".into());
        }
        if let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) {
            let known = (tool.properties)();
            if let Some(extra) = args.as_object().into_iter().flatten().map(|(key, _)| key).find(|key| known.get(key.as_str()).is_none()) {
                return answer(false, format!("{name} takes no argument “{extra}”"));
            }
        }
        match command_for(name, &args) {
            Err(why) => answer(false, why),
            Ok(Run::Wait(command)) => {
                let (ok, text) = wait_for(&self.program, &command);
                answer(ok, text)
            }
            Ok(Run::Start { args, log, said }) => match start(&self.program, &args, log) {
                Ok(()) => answer(true, said.into()),
                Err(why) => answer(false, why),
            },
        }
    }

    /// The answer to one message; `None` for a notification.
    pub fn handle(&self, message: &Value) -> Option<Value> {
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let result = match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "proton-drive-sync", "title": "Proton Drive Sync", "version": pds_core::VERSION },
                    "instructions": INSTRUCTIONS,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(tool_list()),
            "tools/call" => Ok(self.call(&params)),
            _ if id.is_none() => return None, // notifications/initialized, cancelled and the like
            other => Err((-32601, format!("unknown method: {other}"))),
        };
        let id = id?;
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
        })
    }

    /// Answers messages from `input` on `output` until `input` ends.
    pub fn serve(&self, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let answer = match serde_json::from_str::<Value>(&line) {
                Ok(message) => self.handle(&message),
                Err(e) => Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("not JSON: {e}") } })),
            };
            if let Some(answer) = answer {
                writeln!(output, "{answer}")?;
                output.flush()?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        Server::new(PathBuf::from("/bin/echo"))
    }

    #[test]
    fn every_tool_has_a_command_and_unknown_ones_none() {
        for tool in TOOLS {
            assert!(command_for(tool.name, &json!({})).is_ok(), "{}", tool.name);
        }
        assert!(command_for("watch", &json!({})).is_err(), "the services' own commands are not offered");
        assert!(command_for("handover", &json!({})).is_err());
    }

    #[test]
    fn arguments_become_options_and_nothing_else() {
        let sync = command_for("sync", &json!({ "pair": "work", "full": true, "dry_run": true })).unwrap();
        assert_eq!(sync, Run::Wait(vec!["sync".into(), "--pair".into(), "work".into(), "--full".into(), "--dry-run".into()]));
        assert!(matches!(command_for("sync", &json!({})).unwrap(), Run::Start { .. }), "a real sync goes on in the background");
        let remove = command_for("changes_remove", &json!({ "paths": ["Documents/a.txt", "b c.pdf"] })).unwrap();
        assert_eq!(remove, Run::Wait(vec!["changes".into(), "remove".into(), "Documents/a.txt".into(), "b c.pdf".into()]));
        // what would be read as an option is refused
        assert!(command_for("changes_keep", &json!({ "paths": ["--pair"] })).is_err());
        assert!(command_for("sync", &json!({ "pair": "--full" })).is_err());
        assert!(command_for("sync", &json!({ "force": "yes" })).is_err());
        assert!(command_for("changes_keep", &json!({ "paths": "a.txt" })).is_err());
    }

    #[test]
    fn tools_say_whether_they_change_something() {
        let list = tool_list();
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        let of = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap()["annotations"].clone();
        assert_eq!(of("status")["readOnlyHint"], true);
        assert_eq!(of("sync")["readOnlyHint"], false);
        assert_eq!(of("changes_remove")["destructiveHint"], true);
        assert_eq!(of("events_sign_out")["destructiveHint"], true);
        assert_eq!(of("changes_keep")["destructiveHint"], false);
    }

    #[test]
    fn speaks_json_rpc_line_by_line() {
        let input = [
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "status", "arguments": {} } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "status", "arguments": { "nope": 1 } } }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }),
        ]
        .iter()
        .map(|m| format!("{m}\n"))
        .collect::<String>()
            + "not json\n";
        let mut out = Vec::new();
        server().serve(input.as_bytes(), &mut out).unwrap();
        let answers: Vec<Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(answers.len(), 5, "the notification gets no answer");
        assert_eq!(answers[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(answers[0]["result"]["serverInfo"]["name"], "proton-drive-sync");
        // (echo stands in for this program: it prints the command it was given)
        assert_eq!(answers[1]["result"]["content"][0]["text"], "status");
        assert_eq!(answers[1]["result"]["isError"], false);
        assert_eq!(answers[2]["result"]["isError"], true);
        assert_eq!(answers[3]["error"]["code"], -32601);
        assert_eq!(answers[4]["error"]["code"], -32700);
    }
}
