//! The MCP tools this plugin offers through the node (`release/manifest.json`,
//! section `tools`): each one runs OpenMausBot's headless CLI against the
//! running server and answers MCP content blocks. A call arrives as
//! `rpc.tools.call {params: {name, arguments}, profile, caller_plugin?}`.
//!
//! The CLI is `node cli.js <verb> ... --json` with the same cleared
//! environment as the server (`TMPDIR` kept) and `OMB_PORT` naming the
//! server's loopback port; OpenMausBot trusts its owner on loopback.
//!
//! `send` to a bot is the exception: it posts to the server's own API on that
//! loopback port (`Server`) with `followUp: "queue"`, which the CLI cannot
//! say. A message that reaches a bot while it works then waits for the turn
//! to end instead of being steered into it, where the bot's model took the
//! newest words as the whole request and dropped the earlier one.

use crate::context::HostApi;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// The plugin host serves one request at a time and the node gives every
/// other call of this plugin (its screen's included) 3 s, so no tool may hold
/// it long: a verb answers in a fraction of a second, and every CLI child (its
/// whole process group) is killed after this. A job is waited for on a thread
/// of its own instead (`crate::runs`), which publishes how it ended.
const CLI_TIMEOUT: Duration = Duration::from_secs(3);
/// `wait --timeout` of `wait_run`, well under the kill.
const MAX_CLI_WAIT_S: u64 = 1;
/// What a job still running answers: the Chat hears the end as an event.
const RUNNING_NOTE: &str = "OpenMausBot publishes run.finished (or run.needs_input, run.failed) with this run_id when the job ends: no need to keep calling wait_run";
const TIMED_OUT: &str = "openmausbot did not answer within";

/// How to run OpenMausBot's CLI.
#[derive(Clone, Debug)]
pub struct Cli {
    pub program: PathBuf,
    pub prefix: Vec<OsString>,
    /// The whole environment of the child (it starts cleared).
    pub env: Vec<(String, OsString)>,
}

impl Cli {
    /// The server's loopback base URL, from the `OMB_PORT` the CLI gets.
    pub fn base_url(&self) -> Option<String> {
        self.env
            .iter()
            .find(|(key, _)| key == "OMB_PORT")
            .and_then(|(_, port)| port.to_str())
            .and_then(|port| port.trim().parse::<u16>().ok())
            .map(|port| format!("http://127.0.0.1:{port}"))
    }

    /// One call to the server's API on loopback, as the CLI makes it (no
    /// token: OpenMausBot trusts its owner on loopback), within `CLI_TIMEOUT`.
    pub fn api(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let base = self
            .base_url()
            .ok_or("OpenMausBot's port is not known yet: open it in POM first")?;
        let agent = ureq::AgentBuilder::new()
            .timeout(CLI_TIMEOUT)
            .redirects(0)
            .build();
        let request = agent.request(method, &format!("{base}{path}"));
        let response = match body {
            Some(body) => request.send_json(body.clone()),
            None => request.call(),
        };
        match response {
            Ok(response) => response
                .into_json::<Value>()
                .map_err(|error| format!("openmausbot answered something unreadable: {error}")),
            Err(ureq::Error::Status(code, response)) => {
                let body = response.into_json::<Value>().unwrap_or(Value::Null);
                let message = body["error"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("openmausbot answered HTTP {code}"));
                Err(message)
            }
            Err(error) => Err(format!("cannot reach openmausbot: {error}")),
        }
    }

    /// Runs one verb with `--json` and returns its JSON document and exit code.
    pub fn run(&self, args: &[&str]) -> Result<(Value, i32), String> {
        self.run_for(args, CLI_TIMEOUT)
    }

    /// `run` with its own kill deadline, for the job watcher off the IPC.
    pub fn run_for(&self, args: &[&str], timeout: Duration) -> Result<(Value, i32), String> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.prefix)
            .args(args)
            .arg("--json")
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        // The sandbox points TMPDIR at the plugin's own folder: keep it.
        if !self.env.iter().any(|(key, _)| key == "TMPDIR") {
            if let Some(tmp) = std::env::var_os("TMPDIR") {
                command.env("TMPDIR", tmp);
            }
        }
        let child = command
            .spawn()
            .map_err(|error| format!("cannot run openmausbot: {error}"))?;
        let id = child.id();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(child.wait_with_output());
        });
        let output = match receiver.recv_timeout(timeout) {
            Ok(output) => output.map_err(|error| error.to_string())?,
            Err(_) => {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(id as i32), libc::SIGKILL);
                }
                // No process groups on Windows: end the child's tree.
                #[cfg(windows)]
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &id.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                return Err(format!("{TIMED_OUT} {} s; try again", timeout.as_secs()));
            }
        };
        let code = output.status.code().unwrap_or(1);
        let text = String::from_utf8_lossy(&output.stdout);
        let value = serde_json::from_str(text.trim()).unwrap_or_else(|_| json!({"output": text}));
        Ok((value, code))
    }
}

fn text_block(value: &Value) -> Value {
    let text = match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    json!({"type": "text", "text": text})
}

fn reply(value: Value, is_error: bool) -> Value {
    json!({"content": [text_block(&value)], "is_error": is_error})
}

fn string<'a>(arguments: &'a Value, key: &str) -> Result<&'a str, String> {
    arguments[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("`{key}` is required"))
}

/// A bot, room or thread name passed to the CLI as a positional or a flag
/// value: never one that reads as an option or breaks a line.
pub fn safe_name(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.chars().any(char::is_control)
}

fn checked_name<'a>(arguments: &'a Value, key: &str) -> Result<&'a str, String> {
    let value = string(arguments, key)?;
    if safe_name(value) {
        Ok(value)
    } else {
        Err(format!(
            "`{key}` must not start with '-' or contain control characters"
        ))
    }
}

/// One CLI verb, its JSON document as the tool's answer; a failed verb (an
/// exit code other than 0) is a tool error, with OpenMausBot's message.
fn verb(run: Runner, args: &[&str]) -> Value {
    match run(args) {
        Ok((value, 0)) => reply(value, false),
        Ok((value, _)) => reply(value, true),
        Err(error) => reply(json!(error), true),
    }
}

/// `rpc.tools.call`: `{content, is_error}`; an unknown tool is an error of the call.
/// With the node's `host` a job `run` starts is watched until it ends
/// (`crate::runs`).
pub fn call(
    cli: Result<&Cli, &str>,
    host: Option<&HostApi>,
    name: &str,
    arguments: &Value,
) -> Result<Value, String> {
    if !matches!(
        name,
        "list_bots" | "list_rooms" | "send" | "run" | "read_room" | "wait_run" | "set_model"
    ) {
        return Err(format!("unknown tool: {name}"));
    }
    let cli = match cli {
        Ok(cli) => cli,
        Err(why) => return Ok(reply(json!(why), true)),
    };
    let server = |method: &str, path: &str, body: Option<&Value>| cli.api(method, path, body);
    // without the server's port (an older setup) `send` stays on the CLI
    let api: Option<Server> = if cli.base_url().is_some() {
        Some(&server)
    } else {
        None
    };
    let answer = call_with_server(&|args: &[&str]| cli.run(args), api, name, arguments)?;
    if let (Some(host), "run", Some(run_id)) = (host, name, started_run(&answer)) {
        let bot = arguments["bot"].as_str().unwrap_or_default().to_string();
        crate::runs::watch(cli.clone(), host.clone(), run_id, bot);
    }
    Ok(answer)
}

/// The `run_id` of a successful `run` answer.
fn started_run(answer: &Value) -> Option<String> {
    if answer["is_error"] != false {
        return None;
    }
    let text = answer["content"][0]["text"].as_str()?;
    let value: Value = serde_json::from_str(text).ok()?;
    value["run_id"].as_str().map(str::to_string)
}

/// What runs one CLI verb: `Cli::run` in production, a stand-in in tests.
pub type Runner<'a> = &'a dyn Fn(&[&str]) -> Result<(Value, i32), String>;

/// What makes one call to the server's API: `Cli::api` in production, a stand-in in tests.
pub type Server<'a> = &'a dyn Fn(&str, &str, Option<&Value>) -> Result<Value, String>;

/// `call` with the CLI behind `run` and no server API (`send` goes through the CLI).
#[cfg(test)]
pub fn call_with(run: Runner, name: &str, arguments: &Value) -> Result<Value, String> {
    call_with_server(run, None, name, arguments)
}

/// `call` with the CLI behind `run` and the server's API behind `server`.
pub fn call_with_server(
    run: Runner,
    server: Option<Server>,
    name: &str,
    arguments: &Value,
) -> Result<Value, String> {
    match tool(run, server, name, arguments) {
        Ok(value) => Ok(value),
        Err(error) => Ok(reply(json!(error), true)),
    }
}

/// `send` to a bot through the server's API: the bot's current conversation,
/// queued behind a turn that is running (`followUp: "queue"`). The bot is
/// named by id or by name, as the CLI takes it.
fn send_queued(server: Server, bot: &str, text: &str) -> Result<Value, String> {
    let fleet = server("GET", "/api/bots?messages=0", None)?;
    let bots = fleet["bots"].as_array().cloned().unwrap_or_default();
    let found = bots
        .iter()
        .find(|candidate| candidate["id"].as_str() == Some(bot))
        .or_else(|| {
            bots.iter().find(|candidate| {
                candidate["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(bot))
            })
        })
        .ok_or_else(|| format!("no bot named {bot}"))?;
    let id = found["id"].as_str().ok_or("the bot has no id")?;
    let thread = found["threadId"]
        .as_str()
        .ok_or("the bot has no open conversation")?;
    let path = format!("/api/bots/{}/messages", url_segment(id));
    let receipt = server(
        "POST",
        &path,
        Some(&json!({"text": text, "threadId": thread, "followUp": "queue"})),
    )?;
    let mut answer = json!({"success": true, "botId": id, "taskId": thread});
    if receipt["queued"] == true {
        // the bot is working: the message waits for its turn to end
        answer["queued"] = json!(true);
    }
    if let Some(message) = receipt["message"]["id"].as_str() {
        answer["messageId"] = json!(message);
    }
    Ok(answer)
}

/// One path segment, percent-encoded.
fn url_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

fn tool(
    cli: Runner,
    server: Option<Server>,
    name: &str,
    arguments: &Value,
) -> Result<Value, String> {
    Ok(match name {
        "list_bots" => verb(cli, &["bots", "list"]),
        "list_rooms" => verb(cli, &["channels"]),
        "send" => {
            let bot = checked_name(arguments, "bot")?;
            let text = string(arguments, "text")?;
            let room = match arguments["room"].as_str().map(str::trim) {
                Some(room) if !room.is_empty() => Some(checked_name(arguments, "room")?),
                _ => None,
            };
            match room {
                // In a room the message names the bot, as a person would.
                Some(room) => {
                    let addressed = format!("@{bot} {text}");
                    verb(cli, &["send", room, "--text", &addressed])
                }
                None => match server {
                    Some(server) => match send_queued(server, bot, text) {
                        Ok(answer) => reply(answer, false),
                        Err(error) => reply(json!(error), true),
                    },
                    None => verb(cli, &["send", bot, "--text", text]),
                },
            }
        }
        "run" => {
            let bot = checked_name(arguments, "bot")?;
            let task = string(arguments, "task")?;
            let (value, code) = cli(&["run", bot, "--text", task, "--wait", "none"])?;
            let thread = value["threadId"].as_str();
            match (code, thread) {
                (0, Some(thread)) => {
                    let since = value["since"].as_i64().unwrap_or(0);
                    let run_id = format!("{thread}:{since}");
                    reply(json!({"run_id": run_id, "note": RUNNING_NOTE}), false)
                }
                _ => reply(value, true),
            }
        }
        "wait_run" => {
            let run_id = string(arguments, "run_id")?;
            let (thread, since) = run_id
                .rsplit_once(':')
                .filter(|(thread, since)| safe_name(thread) && since.parse::<i64>().is_ok())
                .ok_or("`run_id` is not one `run` returned")?;
            // A watched job that ended answers at once.
            if let Some(outcome) = crate::runs::outcome(run_id) {
                let failed = outcome["status"] == "failed";
                return Ok(reply(outcome, failed));
            }
            let seconds = arguments["timeout_s"]
                .as_u64()
                .unwrap_or(MAX_CLI_WAIT_S)
                .clamp(1, MAX_CLI_WAIT_S);
            let timeout = format!("{seconds}s");
            let running = || {
                reply(
                    json!({"status": "running", "run_id": run_id, "note": RUNNING_NOTE}),
                    false,
                )
            };
            let outcome = cli(&[
                "wait",
                "--thread",
                thread,
                "--since",
                since,
                "--timeout",
                &timeout,
                "--on-input",
                "exit",
            ]);
            let (value, code) = match outcome {
                Err(error) if error.starts_with(TIMED_OUT) => return Ok(running()),
                other => other?,
            };
            // 0 done, 3 needs an answer, 4 still running: answers, not failures.
            let state = crate::runs::state_of(code);
            if state == "running" {
                return Ok(running());
            }
            let mut value = if value.is_object() {
                value
            } else {
                json!({"output": value})
            };
            value["status"] = json!(state);
            reply(value, state == "failed")
        }
        "read_room" => {
            let room = checked_name(arguments, "room")?;
            let (value, code) = cli(&["messages", room, "--limit", "200"])?;
            if code != 0 {
                return Ok(reply(value, true));
            }
            let since = arguments["since"]
                .as_str()
                .filter(|since| !since.is_empty());
            reply(read_since(&value, since), false)
        }
        "set_model" => {
            let bot = checked_name(arguments, "bot")?;
            let model = checked_name(arguments, "model")?;
            // A POM model id (`pom.list_models`) goes through the `pom` instance.
            let instance = match arguments["instance"].as_str().map(str::trim) {
                Some(instance) if !instance.is_empty() => checked_name(arguments, "instance")?,
                _ => crate::installer::POM_INSTANCE,
            };
            let target = format!("{instance}/{model}");
            let mut args = vec!["set-model", bot, "--model", &target];
            let effort = match arguments["effort"].as_str().map(str::trim) {
                Some(effort) if !effort.is_empty() => Some(checked_name(arguments, "effort")?),
                _ => None,
            };
            if let Some(effort) = effort {
                args.extend(["--effort", effort]);
            }
            verb(cli, &args)
        }
        _ => unreachable!(),
    })
}

fn message_id(message: &Value) -> Option<String> {
    match &message["id"] {
        Value::String(id) => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

/// The messages after `since` (a message id a previous call returned as its
/// `cursor`) and the new cursor, the id of the last message.
pub fn read_since(result: &Value, since: Option<&str>) -> Value {
    let all = result["messages"].as_array().cloned().unwrap_or_default();
    let start = since
        .and_then(|since| {
            all.iter()
                .position(|message| message_id(message).as_deref() == Some(since))
        })
        .map_or(0, |index| index + 1);
    let messages: Vec<Value> = all[start..].to_vec();
    let cursor = all
        .last()
        .and_then(message_id)
        .or_else(|| since.map(str::to_owned));
    json!({"messages": messages, "cursor": cursor})
}

#[cfg(test)]
pub mod tests {
    use super::*;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::path::Path;

    /// A fake `openmausbot` (POSIX shell) on a PATH of its own: it records its arguments
    /// and environment and prints `reply`.
    #[cfg(unix)]
    pub fn fake_cli(directory: &Path, reply: &str) -> Cli {
        fs::create_dir_all(directory).unwrap();
        let script = directory.join("openmausbot");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{dir}/args\"\nenv > \"{dir}/env\"\ncat <<'EOF'\n{reply}\nEOF\n",
                dir = directory.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Cli {
            program: "openmausbot".into(),
            prefix: Vec::new(),
            env: vec![
                (
                    "PATH".into(),
                    format!("{}:/usr/bin:/bin", directory.display()).into(),
                ),
                ("TMPDIR".into(), directory.join("tmp").into()),
            ],
        }
    }

    #[cfg(unix)]
    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("omb-tools-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[cfg(unix)]
    #[test]
    fn tools_call_send_runs_the_cli_with_bot_and_text() {
        let directory = temp("send");
        let cli = fake_cli(&directory, r#"{"ok": true, "threadId": "t1"}"#);
        let answer = call(
            Ok(&cli),
            None,
            "send",
            &json!({"bot": "Ada", "text": "hello there"}),
        )
        .unwrap();
        assert_eq!(answer["is_error"], false);
        let args = fs::read_to_string(directory.join("args")).unwrap();
        assert_eq!(args, "send\nAda\n--text\nhello there\n--json\n");
        let env = fs::read_to_string(directory.join("env")).unwrap();
        assert!(env.contains("TMPDIR="), "{env}");

        call(
            Ok(&cli),
            None,
            "send",
            &json!({"bot": "Ada", "text": "hi", "room": "Launch"}),
        )
        .unwrap();
        let args = fs::read_to_string(directory.join("args")).unwrap();
        assert_eq!(args, "send\nLaunch\n--text\n@Ada hi\n--json\n");
    }

    #[cfg(unix)]
    #[test]
    fn run_returns_a_run_id_that_wait_run_reads() {
        let directory = temp("run");
        let cli = fake_cli(
            &directory,
            r#"{"ok": true, "threadId": "th-9", "since": 1234}"#,
        );
        let answer = call(
            Ok(&cli),
            None,
            "run",
            &json!({"bot": "Ada", "task": "build it"}),
        )
        .unwrap();
        let text = answer["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("th-9:1234"), "{text}");
        let args = fs::read_to_string(directory.join("args")).unwrap();
        assert_eq!(args, "run\nAda\n--text\nbuild it\n--wait\nnone\n--json\n");

        call(
            Ok(&cli),
            None,
            "wait_run",
            &json!({"run_id": "th-9:1234", "timeout_s": 500}),
        )
        .unwrap();
        let args = fs::read_to_string(directory.join("args")).unwrap();
        assert_eq!(
            args,
            "wait\n--thread\nth-9\n--since\n1234\n--timeout\n1s\n--on-input\nexit\n--json\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_run_answers_running_with_the_run_id_when_not_done() {
        let directory = temp("running");
        let cli = fake_cli(&directory, r#"{"ok": false, "exitCode": 4}"#);
        let script = directory.join("openmausbot");
        let body = fs::read_to_string(&script)
            .unwrap()
            .replace("\nEOF\n", "\nEOF\nexit 4\n");
        fs::write(&script, body).unwrap();
        let answer = call(Ok(&cli), None, "wait_run", &json!({"run_id": "th-1:5"})).unwrap();
        assert_eq!(answer["is_error"], false);
        let text: Value =
            serde_json::from_str(answer["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            text,
            json!({"status": "running", "run_id": "th-1:5", "note": RUNNING_NOTE})
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_cli_is_killed_with_a_clear_error() {
        let directory = temp("slow");
        let cli = fake_cli(&directory, "{}");
        let script = directory.join("openmausbot");
        fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let started = std::time::Instant::now();
        let answer = call(Ok(&cli), None, "list_bots", &json!({})).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(answer["is_error"], true);
        assert!(answer["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("within 3 s"));
    }

    #[cfg(unix)]
    #[test]
    fn a_wait_run_that_outlasts_the_kill_answers_running() {
        let directory = temp("slow-wait");
        let cli = fake_cli(&directory, "{}");
        fs::write(directory.join("openmausbot"), "#!/bin/sh\nexec sleep 30\n").unwrap();
        let answer = call(Ok(&cli), None, "wait_run", &json!({"run_id": "th-1:5"})).unwrap();
        assert_eq!(answer["is_error"], false);
        let text: Value =
            serde_json::from_str(answer["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            text,
            json!({"status": "running", "run_id": "th-1:5", "note": RUNNING_NOTE})
        );
    }

    #[test]
    fn names_that_read_as_options_are_refused() {
        let ran = std::cell::Cell::new(false);
        let run = |_: &[&str]| {
            ran.set(true);
            Ok((json!({}), 0))
        };
        for arguments in [
            json!({"bot": "--url=http://evil", "text": "x"}),
            json!({"bot": "Ada", "text": "x", "room": "-r"}),
            json!({"bot": "Ada\nB", "text": "x"}),
            json!({"room": "--port"}),
        ] {
            let tool = if arguments.get("text").is_some() {
                "send"
            } else {
                "read_room"
            };
            let answer = call_with(&run, tool, &arguments).unwrap();
            assert_eq!(answer["is_error"], true, "{arguments}");
        }
        let bad_run = call_with(&run, "wait_run", &json!({"run_id": "--x:5"})).unwrap();
        assert_eq!(bad_run["is_error"], true);
        assert!(!ran.get());
    }

    #[test]
    fn unknown_tools_fail_and_missing_arguments_are_tool_errors() {
        assert!(call(Err("down"), None, "nope", &json!({})).is_err());
        let not_running = call(Err("starting"), None, "list_bots", &json!({})).unwrap();
        assert_eq!(not_running["is_error"], true);
        assert_eq!(not_running["content"][0]["text"], "starting");
        let run = |_: &[&str]| Ok((json!({}), 0));
        let missing = call_with(&run, "send", &json!({"bot": "Ada"})).unwrap();
        assert_eq!(missing["is_error"], true);
    }

    /// Runs `call_with` against a stand-in CLI that records the verb and
    /// answers `outcome`; portable, no process.
    fn with_stand_in(
        name: &str,
        arguments: Value,
        outcome: Result<(Value, i32), String>,
    ) -> (Value, Vec<String>) {
        let seen = std::cell::RefCell::new(Vec::new());
        let run = |args: &[&str]| {
            *seen.borrow_mut() = args.iter().map(|arg| arg.to_string()).collect();
            outcome.clone()
        };
        let answer = call_with(&run, name, &arguments).unwrap();
        let args = seen.borrow().clone();
        (answer, args)
    }

    #[test]
    fn send_to_a_bot_queues_behind_its_running_turn() {
        let calls = std::cell::RefCell::new(Vec::new());
        let server = |method: &str, path: &str, body: Option<&Value>| {
            calls
                .borrow_mut()
                .push((method.to_string(), path.to_string(), body.cloned()));
            Ok(if method == "GET" {
                json!({"bots": [
                    {"id": "b1", "name": "Other", "threadId": "t0"},
                    {"id": "b 2", "name": "OpenMausBot", "threadId": "t9"},
                ]})
            } else {
                json!({"ok": true, "queued": true, "queueId": "q1"})
            })
        };
        let ran = std::cell::Cell::new(false);
        let run = |_: &[&str]| {
            ran.set(true);
            Ok((json!({}), 0))
        };
        let answer = call_with_server(
            &run,
            Some(&server),
            "send",
            &json!({"bot": "openmausbot", "text": "a previsão do tempo"}),
        )
        .unwrap();
        assert_eq!(answer["is_error"], false);
        assert!(!ran.get(), "the CLI cannot ask to queue: the API is used");
        let calls = calls.borrow();
        assert_eq!(calls[0].1, "/api/bots?messages=0");
        assert_eq!(calls[1].0, "POST");
        assert_eq!(calls[1].1, "/api/bots/b%202/messages");
        assert_eq!(
            calls[1].2,
            Some(json!({"text": "a previsão do tempo", "threadId": "t9", "followUp": "queue"}))
        );
        let reported = answer_json(&answer);
        assert_eq!(reported["queued"], true);
        assert_eq!(reported["taskId"], "t9");
    }

    #[test]
    fn send_to_an_unknown_bot_is_a_tool_error() {
        let server = |_: &str, _: &str, _: Option<&Value>| Ok(json!({"bots": []}));
        let run = |_: &[&str]| Ok((json!({}), 0));
        let answer = call_with_server(
            &run,
            Some(&server),
            "send",
            &json!({"bot": "Ada", "text": "x"}),
        )
        .unwrap();
        assert_eq!(answer["is_error"], true);
    }

    #[test]
    fn the_server_url_comes_from_omb_port() {
        let cli = Cli {
            program: PathBuf::from("node"),
            prefix: vec![],
            env: vec![("OMB_PORT".into(), "41234".into())],
        };
        assert_eq!(cli.base_url().as_deref(), Some("http://127.0.0.1:41234"));
        let none = Cli { env: vec![], ..cli };
        assert!(none.base_url().is_none());
    }

    fn answer_json(answer: &Value) -> Value {
        serde_json::from_str(answer["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn each_tool_builds_its_cli_verb() {
        let ok = || Ok((json!({"ok": true}), 0));
        let (_, args) = with_stand_in("list_bots", json!({}), ok());
        assert_eq!(args, ["bots", "list"]);
        let (_, args) = with_stand_in("list_rooms", json!({}), ok());
        assert_eq!(args, ["channels"]);
        let (answer, args) = with_stand_in("send", json!({"bot": "Ada", "text": "hi"}), ok());
        assert_eq!(answer["is_error"], false);
        assert_eq!(args, ["send", "Ada", "--text", "hi"]);
        let (_, args) = with_stand_in(
            "send",
            json!({"bot": "Ada", "text": "hi", "room": "Launch"}),
            ok(),
        );
        assert_eq!(args, ["send", "Launch", "--text", "@Ada hi"]);
        let (answer, args) = with_stand_in(
            "run",
            json!({"bot": "Ada", "task": "build"}),
            Ok((json!({"threadId": "th-9", "since": 1234}), 0)),
        );
        assert_eq!(args, ["run", "Ada", "--text", "build", "--wait", "none"]);
        assert_eq!(
            answer_json(&answer),
            json!({"run_id": "th-9:1234", "note": RUNNING_NOTE})
        );
        let (answer, args) = with_stand_in(
            "read_room",
            json!({"room": "Launch", "since": "a"}),
            Ok((json!({"messages": [{"id": "a"}, {"id": "b"}]}), 0)),
        );
        assert_eq!(args, ["messages", "Launch", "--limit", "200"]);
        assert_eq!(answer_json(&answer)["cursor"], "b");
        let (_, args) = with_stand_in(
            "set_model",
            json!({"bot": "Ada", "model": "deepseek-v4-pro@deepseek"}),
            ok(),
        );
        assert_eq!(
            args,
            [
                "set-model",
                "Ada",
                "--model",
                "pom/deepseek-v4-pro@deepseek"
            ]
        );
        let (_, args) = with_stand_in(
            "set_model",
            json!({"bot": "Ada", "model": "m", "instance": "claude", "effort": "high"}),
            ok(),
        );
        assert_eq!(
            args,
            [
                "set-model",
                "Ada",
                "--model",
                "claude/m",
                "--effort",
                "high"
            ]
        );
    }

    #[test]
    fn wait_run_stays_under_the_kill_and_answers_running() {
        let (answer, args) = with_stand_in(
            "wait_run",
            json!({"run_id": "th-1:5", "timeout_s": 500}),
            Ok((json!({"ok": true, "reply": "done"}), 0)),
        );
        assert_eq!(
            args,
            [
                "wait",
                "--thread",
                "th-1",
                "--since",
                "5",
                "--timeout",
                "1s",
                "--on-input",
                "exit"
            ]
        );
        assert_eq!(answer_json(&answer)["status"], "done");
        let running = json!({"status": "running", "run_id": "th-1:5", "note": RUNNING_NOTE});
        let (answer, _) =
            with_stand_in("wait_run", json!({"run_id": "th-1:5"}), Ok((json!({}), 4)));
        assert_eq!(answer_json(&answer), running);
        let killed = Err(format!("{TIMED_OUT} 3 s; try again"));
        let (answer, _) = with_stand_in("wait_run", json!({"run_id": "th-1:5"}), killed);
        assert_eq!(answer["is_error"], false);
        assert_eq!(answer_json(&answer), running);
        let (answer, _) =
            with_stand_in("wait_run", json!({"run_id": "th-1:5"}), Ok((json!({}), 3)));
        assert_eq!(answer_json(&answer)["status"], "needs_input");
    }

    /// A real child that outlives the kill, on every platform.
    #[test]
    fn a_child_that_outlives_the_kill_is_ended_with_a_clear_error() {
        let cli = if cfg!(windows) {
            Cli {
                program: "powershell".into(),
                prefix: ["-NoProfile", "-Command", "Start-Sleep 30 #"]
                    .map(OsString::from)
                    .to_vec(),
                env: std::env::vars_os()
                    .filter_map(|(key, value)| Some((key.into_string().ok()?, value)))
                    .collect(),
            }
        } else {
            Cli {
                program: "sh".into(),
                prefix: ["-c", "exec sleep 30", "sh"].map(OsString::from).to_vec(),
                env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            }
        };
        let started = std::time::Instant::now();
        let error = cli.run(&["bots", "list"]).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(error.contains("within 3 s"), "{error}");
    }

    #[test]
    fn read_room_returns_messages_after_the_cursor() {
        let result = json!({"messages": [{"id": "a"}, {"id": "b"}, {"id": "c"}]});
        let all = read_since(&result, None);
        assert_eq!(all["messages"].as_array().unwrap().len(), 3);
        assert_eq!(all["cursor"], "c");
        let newer = read_since(&result, Some("b"));
        assert_eq!(newer["messages"], json!([{"id": "c"}]));
        let none = read_since(&result, Some("c"));
        assert_eq!(none["messages"], json!([]));
        assert_eq!(none["cursor"], "c");
    }
}
