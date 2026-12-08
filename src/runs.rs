//! Jobs started by the `run` tool, watched until they end.
//!
//! A Chat that starts a bot job cannot sit in `wait_run`: the plugin host
//! serves one request at a time, so a long wait held every other call of the
//! plugin (its screen included) past the node's timeout. Instead each job a
//! `run` starts gets a thread of its own that waits on it with the CLI, outside
//! the IPC, remembers how it ended (`wait_run` answers from that at once) and
//! publishes it to the node (`POST <host_api>/event`): the Chat that started it
//! hears `run.finished`, `run.needs_input` or `run.failed` with
//! `{run_id, bot, status, output}` and tells the person, with no polling.

use crate::context::HostApi;
use crate::tools::Cli;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// One `wait` of the watcher; the CLI is killed a little after it.
const WAIT_SLICE: &str = "300s";
const WAIT_KILL: Duration = Duration::from_secs(320);
/// A job still running after this is left alone (nothing is published).
const WATCH_FOR: Duration = Duration::from_secs(6 * 3600);
/// The CLI failing this many times in a row (the server stopped) ends the watch.
const MAX_FAILURES: u32 = 30;
const FAILURE_PAUSE: Duration = Duration::from_secs(10);
/// The node takes at most 64 KiB of payload; the reply is cut well before.
const MAX_OUTPUT_CHARS: usize = 16_000;
/// Ended jobs remembered for `wait_run`.
const REMEMBERED: usize = 64;

#[derive(Default)]
struct Ended {
    order: VecDeque<String>,
    by_id: HashMap<String, Value>,
}

fn ended() -> &'static Mutex<Ended> {
    static ENDED: OnceLock<Mutex<Ended>> = OnceLock::new();
    ENDED.get_or_init(Mutex::default)
}

/// How a watched job ended, the same document `wait_run` would answer.
pub fn outcome(run_id: &str) -> Option<Value> {
    ended().lock().unwrap().by_id.get(run_id).cloned()
}

fn remember(run_id: &str, value: Value) {
    let mut ended = ended().lock().unwrap();
    if ended.by_id.insert(run_id.to_string(), value).is_none() {
        ended.order.push_back(run_id.to_string());
    }
    while ended.order.len() > REMEMBERED {
        if let Some(old) = ended.order.pop_front() {
            ended.by_id.remove(&old);
        }
    }
}

/// `0` done, `3` needs an answer, `4` still running, anything else failed.
pub fn state_of(code: i32) -> &'static str {
    match code {
        0 => "done",
        3 => "needs_input",
        4 => "running",
        _ => "failed",
    }
}

/// The bot's text replies of the job (messages since `since`), joined and cut.
pub fn bot_reply(value: &Value, since: i64) -> String {
    let texts: Vec<&str> = value["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| {
                    message["role"] == "bot"
                        && message["kind"] == "text"
                        && message["at"].as_i64().unwrap_or(i64::MAX) >= since
                })
                .filter_map(|message| message["text"].as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let joined = texts.join("\n\n");
    match joined.char_indices().nth(MAX_OUTPUT_CHARS) {
        Some((cut, _)) => format!("{}…", &joined[..cut]),
        None => joined,
    }
}

/// The event payload (and `wait_run` answer) of a job that ended.
pub fn summary(run_id: &str, bot: &str, since: i64, value: &Value, code: i32) -> Value {
    let status = state_of(code);
    let mut summary = json!({
        "run_id": run_id,
        "bot": bot,
        "status": status,
        "output": bot_reply(value, since),
    });
    if status == "needs_input" {
        summary["needs_input"] = value["job"]["needsInput"].clone();
    }
    if status == "failed" {
        if let Some(reason) = value["job"]["reason"]
            .as_str()
            .or_else(|| value["error"].as_str())
        {
            summary["reason"] = json!(reason);
        }
    }
    summary
}

/// Watches the job `run_id` (`<thread>:<since>`) of `bot` on a thread of its
/// own and publishes how it ended.
pub fn watch(cli: Cli, host: HostApi, run_id: String, bot: String) {
    let Some((thread, since)) = run_id
        .rsplit_once(':')
        .and_then(|(thread, since)| Some((thread.to_string(), since.parse::<i64>().ok()?)))
    else {
        return;
    };
    std::thread::spawn(move || {
        let since_text = since.to_string();
        let started = Instant::now();
        let mut failures = 0;
        while started.elapsed() < WATCH_FOR && failures < MAX_FAILURES {
            let args = [
                "wait",
                "--thread",
                &thread,
                "--since",
                &since_text,
                "--timeout",
                WAIT_SLICE,
                "--on-input",
                "exit",
            ];
            match cli.run_for(&args, WAIT_KILL) {
                Ok((_, 4)) => failures = 0,
                Ok((value, code)) => {
                    let summary = summary(&run_id, &bot, since, &value, code);
                    remember(&run_id, summary.clone());
                    let kind = format!("run.{}", summary["status"].as_str().unwrap_or("failed"));
                    let kind = if kind == "run.done" {
                        "run.finished".into()
                    } else {
                        kind
                    };
                    let _ = crate::pom_mcp::post_node_event(&host, &kind, &summary);
                    return;
                }
                Err(_) => {
                    failures += 1;
                    std::thread::sleep(FAILURE_PAUSE);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reply_is_the_bots_text_since_the_job_started() {
        let value = json!({"messages": [
            {"role": "user", "kind": "text", "at": 10, "text": "weather?"},
            {"role": "bot", "kind": "text", "at": 5, "text": "older answer"},
            {"role": "bot", "kind": "text", "at": 11, "text": "Looking it up.\n\n"},
            {"role": "bot", "kind": "activity", "at": 12, "tool": {"name": "browser"}},
            {"role": "bot", "kind": "text", "at": 13, "text": "19 to 27 °C today."},
            {"role": "bot", "kind": "digest", "at": 14, "text": "[digest] ..."}
        ]});
        assert_eq!(
            bot_reply(&value, 10),
            "Looking it up.\n\n19 to 27 °C today."
        );
        assert_eq!(bot_reply(&json!({}), 0), "");
    }

    #[test]
    fn a_long_reply_is_cut() {
        let text = "é".repeat(MAX_OUTPUT_CHARS + 10);
        let value = json!({"messages": [{"role": "bot", "kind": "text", "at": 1, "text": text}]});
        let reply = bot_reply(&value, 0);
        assert_eq!(reply.chars().count(), MAX_OUTPUT_CHARS + 1);
        assert!(reply.ends_with('…'));
    }

    #[test]
    fn the_summary_names_the_run_the_bot_and_the_status() {
        let value = json!({
            "messages": [{"role": "bot", "kind": "text", "at": 7, "text": "done it"}],
            "job": {"needsInput": [{"question": "which city?"}], "reason": "boom"}
        });
        let done = summary("th:5", "news", 5, &value, 0);
        assert_eq!(
            done,
            json!({"run_id": "th:5", "bot": "news", "status": "done", "output": "done it"})
        );
        let asking = summary("th:5", "news", 5, &value, 3);
        assert_eq!(asking["status"], "needs_input");
        assert_eq!(asking["needs_input"][0]["question"], "which city?");
        let failed = summary("th:5", "news", 5, &value, 1);
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["reason"], "boom");
    }

    #[test]
    fn ended_jobs_are_remembered_up_to_a_limit() {
        for index in 0..REMEMBERED + 5 {
            remember(&format!("remember-test:{index}"), json!({"index": index}));
        }
        assert_eq!(outcome("remember-test:0"), None);
        let last = format!("remember-test:{}", REMEMBERED + 4);
        assert_eq!(outcome(&last).unwrap()["index"], REMEMBERED + 4);
    }
}
