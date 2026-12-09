//! OpenMausBot to the coding-agent plugins and back, over the node's MCP server.
//!
//! The bots call the `harness.*` and `deepseek_harness.*` tools through the
//! `pom` MCP connector the installer writes into OpenMausBot's config
//! (`installer::register_pom_mcp`). This module keeps one more MCP session of
//! its own on `/mcp?plugins=harness,deepseek_harness` (rmcp client,
//! streamable HTTP; the node skips a plugin that is not installed) only to
//! hear their events (`notifications/message` with `data: {plugin, type,
//! payload}`) and posts `agent.finished`, `agent.needs_input` and
//! `agent.failed` into the room that started that agent, marked with the
//! plugin (`[harness]`, `[deepseek]`).
//!
//! Which room started an agent: the bots' calls go to the node directly, so
//! this plugin does not see them. A bot names the agent `#<room> ...` (the
//! convention `docs/getting-started.md` gives the operator for the team
//! brief); the first event of an agent records `agent -> room` in
//! `<plugin dir>/agent-rooms.json`, and later events use that record even if
//! the name changes. An agent with neither is not posted anywhere.
//!
//! The other way, `room.message {room, bot, text}` goes to the node
//! (`POST <host_api>/event`) for a bot message in a room that addresses the
//! harness (`@harness`), read from `openmausbot events --kind message`.

// The node carries plugin events as MCP logging notifications, which the
// protocol marks deprecated (SEP-2577); that is the node's contract today.
#![allow(deprecated)]

use crate::context::HostApi;
use crate::tools::Cli;
use rmcp::model::{ClientConfig, LoggingMessageNotificationParam};
use rmcp::service::NotificationContext;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const RELAYED: [&str; 3] = ["agent.finished", "agent.needs_input", "agent.failed"];
/// The plugins whose agent events reach the rooms, with the room's mark for each.
pub const AGENT_PLUGINS: [(&str, &str); 2] =
    [("harness", "harness"), ("deepseek_harness", "deepseek")];
const RETRY: Duration = Duration::from_secs(5);

/// `agent -> room`, persisted as one JSON object.
pub struct RoomMap {
    path: PathBuf,
    lock: Mutex<()>,
}

impl RoomMap {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn load(&self) -> Map<String, Value> {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    pub fn get(&self, agent: &str) -> Option<String> {
        let _guard = self.lock.lock().unwrap();
        self.load()
            .get(agent)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    pub fn remember(&self, agent: &str, room: &str) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let mut map = self.load();
        if map.get(agent).and_then(Value::as_str) == Some(room) {
            return Ok(());
        }
        map.insert(agent.into(), json!(room));
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let part = self.path.with_extension("json.partial");
        fs::write(&part, Value::Object(map).to_string()).map_err(|error| error.to_string())?;
        fs::rename(&part, &self.path).map_err(|error| error.to_string())
    }
}

/// `#<room> ...` in an agent's name: the room, up to the first space.
fn room_in_name(name: &str) -> Option<&str> {
    let rest = name.trim().strip_prefix('#')?;
    let room = rest.split_whitespace().next()?;
    crate::tools::safe_name(room).then_some(room)
}

/// The room an event's agent belongs to, recording one learned from its name.
pub fn room_for(rooms: &RoomMap, payload: &Value) -> Option<String> {
    let agent = payload["agent"].as_str()?;
    if let Some(room) = rooms.get(agent) {
        return Some(room);
    }
    let room = room_in_name(payload["name"].as_str().unwrap_or_default())?.to_owned();
    let _ = rooms.remember(agent, &room);
    Some(room)
}

/// What the room reads for one agent event of the plugin marked `mark`.
fn room_text(mark: &str, kind: &str, payload: &Value) -> String {
    let who = payload["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| payload["agent"].as_str())
        .unwrap_or("agent");
    let summary = payload["summary"].as_str().unwrap_or_default().trim();
    let what = match kind {
        "agent.finished" => "finished",
        "agent.needs_input" => "needs input",
        _ => "failed",
    };
    if summary.is_empty() {
        format!("[{mark}] {who} {what}.")
    } else {
        format!("[{mark}] {who} {what}: {summary}")
    }
}

/// One `notifications/message` data from the node: a relayed harness event is
/// posted into its agent's room through `post(room, text)`. Returns the room.
pub fn relay_event(
    data: &Value,
    rooms: &RoomMap,
    post: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Option<String> {
    let plugin = data["plugin"].as_str()?;
    let (_, mark) = AGENT_PLUGINS.iter().find(|(code, _)| *code == plugin)?;
    let kind = data["type"].as_str()?;
    if !RELAYED.contains(&kind) {
        return None;
    }
    let room = room_for(rooms, &data["payload"])?;
    post(&room, &room_text(mark, kind, &data["payload"])).ok()?;
    Some(room)
}

/// Posts into a room with OpenMausBot's `send`.
pub fn post_with_cli(cli: &Cli, room: &str, text: &str) -> Result<(), String> {
    match cli.run(&["send", room, "--text", text])? {
        (_, 0) => Ok(()),
        (value, _) => Err(value.to_string()),
    }
}

struct Listener {
    events: mpsc::Sender<Value>,
}

impl ClientHandler for Listener {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::default()
    }

    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.events.send(params.data);
    }
}

/// The node's MCP session for the harness events.
pub struct Session {
    stop: Arc<AtomicBool>,
}

impl Session {
    /// Opens `url` with `api_key` on a thread of its own and calls `on_event`
    /// for each `notifications/message` data, reconnecting after a drop until
    /// `stop`.
    pub fn start(url: String, api_key: String, on_event: impl Fn(Value) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (events, received) = mpsc::channel::<Value>();
        let flag = stop.clone();
        std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match received.recv_timeout(Duration::from_millis(500)) {
                    Ok(data) => on_event(data),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        let flag = stop.clone();
        std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                while !flag.load(Ordering::SeqCst) {
                    let transport = StreamableHttpClientTransport::from_config(
                        StreamableHttpClientTransportConfig::with_uri(url.clone())
                            .auth_header(api_key.clone()),
                    );
                    let listener = Listener {
                        events: events.clone(),
                    };
                    if let Ok(client) = listener.serve(transport).await {
                        while !flag.load(Ordering::SeqCst) && !client.is_closed() {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        let _ = client.cancel().await;
                    }
                    let mut waited = Duration::ZERO;
                    while waited < RETRY && !flag.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        waited += Duration::from_millis(250);
                    }
                }
            });
        });
        Self { stop }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// `POST <host_api>/event {type, payload}` with the host token.
pub fn post_node_event(host: &HostApi, kind: &str, payload: &Value) -> Result<(), String> {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .try_proxy_from_env(false)
        .build()
        .post(&format!("{}/event", host.base_url))
        .set("x-pom-plugin-host-token", &host.token)
        .send_json(json!({"type": kind, "payload": payload}))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A bot message in a room that addresses the harness, as the
/// `room.message` payload `{room, bot, text}`; `None` for anything else.
pub fn addressed_message(frame: &Value) -> Option<Value> {
    if frame["kind"] != "message" {
        return None;
    }
    let message = if frame["message"].is_object() {
        &frame["message"]
    } else {
        frame
    };
    if message["role"] == "user" {
        return None;
    }
    let text = message["text"].as_str()?;
    if !text.to_lowercase().contains("@harness") {
        return None;
    }
    let room = frame["groupId"]
        .as_str()
        .or_else(|| message["groupId"].as_str())
        .or_else(|| frame["channelId"].as_str())
        .or_else(|| frame["threadId"].as_str())?;
    let bot = message["from"]["name"]
        .as_str()
        .or_else(|| message["botName"].as_str())
        .unwrap_or("bot");
    Some(json!({"room": room, "bot": bot, "text": text}))
}

/// Follows `openmausbot events --kind message` and posts `room.message` for
/// each addressed message, until `stop` or the child ends.
pub fn watch_rooms(cli: Cli, host: HostApi, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let mut command = Command::new(&cli.program);
            command
                .args(&cli.prefix)
                .args(["events", "--kind", "message"])
                .env_clear()
                .envs(cli.env.iter().map(|(key, value)| (key, value)))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let Ok(mut child) = command.spawn() else {
                std::thread::sleep(RETRY);
                continue;
            };
            if let Some(stdout) = child.stdout.take() {
                for line in BufReader::new(stdout).lines() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(line) = line else { break };
                    let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(payload) = addressed_message(&frame) {
                        let _ = post_node_event(&host, "room.message", &payload);
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            std::thread::sleep(RETRY);
        }
    });
}

/// `<plugin dir>/agent-rooms.json`.
pub fn rooms_file(base: &Path) -> PathBuf {
    base.join("agent-rooms.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{LoggingLevel, ServerCapabilities, ServerConfig};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };
    use rmcp::{RoleServer, ServerHandler};

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("omb-mcp-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// A node stand-in: once a session is initialized it keeps sending one
    /// harness event, as the node relays the harness plugin's events.
    #[derive(Clone)]
    struct FakeNode;

    impl ServerHandler for FakeNode {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_logging().build())
        }

        async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
            let peer = context.peer.clone();
            tokio::spawn(async move {
                for _ in 0..100 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let data = json!({
                        "plugin": "harness",
                        "type": "agent.finished",
                        "payload": {"agent": "ag-1", "name": "fixer", "summary": "tests pass"}
                    });
                    #[allow(deprecated)]
                    if peer
                        .notify_logging_message(LoggingMessageNotificationParam::new(
                            LoggingLevel::Info,
                            data,
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    }

    fn serve_fake_node() -> String {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let service = StreamableHttpService::new(
                    || Ok(FakeNode),
                    Arc::new(LocalSessionManager::default()),
                    StreamableHttpServerConfig::default(),
                );
                let app = axum::Router::new().nest_service("/mcp", service);
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                sender.send(listener.local_addr().unwrap()).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        let address = receiver.recv().unwrap();
        format!("http://{address}/mcp?plugins=harness")
    }

    #[test]
    fn a_harness_event_is_posted_to_its_room() {
        let directory = temp("relay");
        let rooms = Arc::new(RoomMap::new(rooms_file(&directory)));
        rooms.remember("ag-1", "launch-room").unwrap();
        let (sent, texts) = mpsc::channel::<(String, String)>();
        let sent = Mutex::new(sent);
        let (posted, received) = mpsc::channel::<String>();
        let posted = Mutex::new(posted);
        let url = serve_fake_node();
        let relay_rooms = rooms.clone();
        let _session = Session::start(url, "key".into(), move |data| {
            if let Some(room) = relay_event(&data, &relay_rooms, &|room, text| {
                let _ = sent.lock().unwrap().send((room.into(), text.into()));
                Ok(())
            }) {
                let _ = posted.lock().unwrap().send(room);
            }
        });
        let room = received
            .recv_timeout(Duration::from_secs(20))
            .expect("the event reached the room");
        assert_eq!(room, "launch-room");
        assert_eq!(
            texts.recv().unwrap(),
            (
                "launch-room".to_owned(),
                "[harness] fixer finished: tests pass".to_owned()
            )
        );
    }

    #[test]
    fn a_deepseek_event_is_posted_with_its_mark() {
        let dir = std::env::temp_dir().join(format!("omb-ds-rooms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rooms = RoomMap::new(dir.join("agent-rooms.json"));
        let posted = std::cell::RefCell::new(Vec::new());
        let post = |room: &str, text: &str| {
            posted.borrow_mut().push((room.to_owned(), text.to_owned()));
            Ok(())
        };
        let data = json!({"plugin": "deepseek_harness", "type": "agent.finished",
            "payload": {"agent": "session-1", "name": "#engenharia fix", "summary": "tests pass"}});
        assert_eq!(
            relay_event(&data, &rooms, &post).as_deref(),
            Some("engenharia")
        );
        assert_eq!(
            posted.borrow()[0],
            (
                "engenharia".to_owned(),
                "[deepseek] #engenharia fix finished: tests pass".to_owned()
            )
        );
        let other = json!({"plugin": "logs", "type": "agent.finished", "payload": data["payload"]});
        assert_eq!(relay_event(&other, &rooms, &post), None);
    }

    #[test]
    fn the_room_comes_from_the_map_or_the_agent_name() {
        let directory = temp("names");
        let rooms = RoomMap::new(rooms_file(&directory));
        let payload = json!({"agent": "ag-2", "name": "#research dig into logs"});
        assert_eq!(room_for(&rooms, &payload).as_deref(), Some("research"));
        // Recorded: a later event without the convention still finds it.
        assert_eq!(
            room_for(&rooms, &json!({"agent": "ag-2", "name": "renamed"})).as_deref(),
            Some("research")
        );
        assert_eq!(
            room_for(&rooms, &json!({"agent": "ag-3", "name": "plain"})),
            None
        );
        let other = json!({"plugin": "harness", "type": "agent.started", "payload": payload});
        assert_eq!(relay_event(&other, &rooms, &|_, _| Ok(())), None);
        let foreign = json!({"plugin": "chat", "type": "agent.finished", "payload": payload});
        assert_eq!(relay_event(&foreign, &rooms, &|_, _| Ok(())), None);
    }

    #[test]
    fn only_bot_messages_that_address_the_harness_become_room_messages() {
        let frame = json!({"kind": "message", "groupId": "g1",
            "message": {"role": "assistant", "text": "@harness please run the tests", "from": {"name": "Ada"}}});
        assert_eq!(
            addressed_message(&frame),
            Some(json!({"room": "g1", "bot": "Ada", "text": "@harness please run the tests"}))
        );
        let plain = json!({"kind": "message", "groupId": "g1",
            "message": {"role": "assistant", "text": "hello"}});
        assert_eq!(addressed_message(&plain), None);
        let user = json!({"kind": "message", "groupId": "g1",
            "message": {"role": "user", "text": "@harness hi"}});
        assert_eq!(addressed_message(&user), None);
    }
}
