//! Background install and the supervised OpenMausBot server. IPC never waits
//! for a download or a start: `query` only reads the status snapshot.
use crate::{
    access::{self, Access, Way},
    account::Login,
    bridge::{self, Bridge},
    context::Context,
    installer::{self, InstallMode, Step},
    plugin_directory, pom_mcp,
    tools::Cli,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const START_TIMEOUT: Duration = Duration::from_secs(120);
const LEGACY_POM_MCP_KEY_FILE: &str = "pom-api-key";

#[derive(Clone)]
pub struct Status {
    pub phase: String,
    pub detail: String,
    port: Option<u16>,
    token: Option<String>,
    step: Option<(Step, Instant, Option<f64>)>,
    mode: Option<&'static str>,
}

impl Status {
    fn new(phase: &str, detail: &str) -> Self {
        Self {
            phase: phase.into(),
            detail: detail.into(),
            port: None,
            token: None,
            step: None,
            mode: None,
        }
    }

    pub fn public(&self) -> Value {
        let mut public = json!({"status": self.phase, "detail": self.detail});
        if self.phase == "installing" {
            if let Some((step, since, measured)) = self.step {
                public["step"] = json!(step.code());
                public["progress"] = json!(progress_at(step, since.elapsed(), measured));
            }
            if let Some(mode) = self.mode {
                public["mode"] = json!(mode);
            }
        }
        public
    }

    pub fn upstream(&self) -> Value {
        match self.phase.as_str() {
            "ready" => json!({"status": "ready", "port": self.port, "token": self.token}),
            "error" => json!({"status": "error", "error": self.detail}),
            _ => json!({"status": "starting"}),
        }
    }
}

/// Each step's share of the bar, `(start, end)`, and for an unmeasured step
/// the time constant of its creep.
fn weights(step: Step) -> (f64, f64, f64) {
    match step {
        Step::Node => (0.0, 40.0, 0.0),
        Step::Packages => (40.0, 95.0, 40.0),
        Step::Connect => (95.0, 100.0, 5.0),
    }
}

/// A download follows its bytes, any other step creeps toward its end with
/// time; neither reaches the end before the step really finished.
pub fn progress_at(step: Step, elapsed: Duration, measured: Option<f64>) -> u8 {
    let (start, end, tau) = weights(step);
    let fraction = match measured {
        Some(done) => done.clamp(0.0, 1.0),
        None if tau > 0.0 => 1.0 - (-elapsed.as_secs_f64() / tau).exp(),
        None => 0.0,
    };
    (start + (end - start) * 0.95 * fraction).floor() as u8
}

struct Running {
    child: Child,
    _bridge: Option<Bridge>,
}

pub struct Supervisor {
    status: Mutex<Status>,
    process: Mutex<Option<Running>>,
    installer: Mutex<Option<Child>>,
    context: Mutex<Context>,
    busy: Mutex<bool>,
    login: Arc<Login>,
    /// The headless CLI against the running server, for the MCP tools.
    cli: Mutex<Option<Cli>>,
    /// The harness event session and the room watcher's stop flag.
    links: Mutex<Option<(Option<pom_mcp::Session>, Arc<AtomicBool>)>>,
    /// Why the server runs without the phone access chosen (it failed to start with it).
    access_failed: Mutex<Option<String>>,
}

impl Supervisor {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(Status::new("waiting", "Install OpenMausBot to begin")),
            process: Mutex::new(None),
            installer: Mutex::new(None),
            context: Mutex::new(Context::default()),
            busy: Mutex::new(false),
            login: Arc::new(Login::default()),
            cli: Mutex::new(None),
            links: Mutex::new(None),
            access_failed: Mutex::new(None),
        })
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn set(&self, phase: &str, detail: &str) {
        *self.status.lock().unwrap() = Status::new(phase, detail);
    }

    /// Keeps the node's context; an installed OpenMausBot starts at once (the
    /// plugin is on demand: the host only runs while the screen is open). A
    /// first install waits for the screen, which is the opt-in.
    pub fn configure(self: &Arc<Self>, context: Context) {
        let changed = {
            let mut current = self.context.lock().unwrap();
            let changed = *current != context;
            *current = context;
            changed
        };
        if plugin_directory().is_ok_and(|base| base.join(".installed").exists()) {
            if changed && self.status().phase == "ready" {
                self.restart();
            } else {
                self.launch();
            }
        }
    }

    /// `None` while another launch runs; `Some(false)` when the server is up;
    /// `Some(true)` when the caller starts it, with the phase already off any
    /// previous error so the screen's next poll sees the new attempt.
    fn begin_launch(&self) -> Option<bool> {
        let mut busy = self.busy.lock().unwrap();
        if *busy {
            return None;
        }
        if self.status().phase == "ready" {
            return Some(false);
        }
        *busy = true;
        self.set("starting", "Starting OpenMausBot");
        Some(true)
    }

    pub fn launch(self: &Arc<Self>) -> bool {
        match self.begin_launch() {
            None => return false,
            Some(false) => return true,
            Some(true) => {}
        }
        let this = Arc::clone(self);
        thread::spawn(move || {
            // This thread lives as long as the server: the child's
            // PDEATHSIG follows the thread that spawned it.
            let result = this.start();
            if let Err(error) = result {
                this.stop();
                this.set("error", &error);
            }
            *this.busy.lock().unwrap() = false;
        });
        true
    }

    /// The phone access settings, what each way needs and the sign-in state.
    pub fn access(&self) -> Result<Value, String> {
        let base = plugin_directory()?;
        let data = self.data_directory(&base);
        let mut reply = Access::load(&base).to_json();
        reply["tunnel_account"] = json!(access::tunnel_account_saved(&data));
        reply["tailscale_installed"] = json!(access::tailscale_installed());
        reply["login"] = self.login.public();
        if let Some(error) = self.access_failed.lock().unwrap().clone() {
            reply["failed"] = json!(error);
        }
        Ok(reply)
    }

    /// Saves the settings and restarts the server with them.
    pub fn set_access(self: &Arc<Self>, request: &Value) -> Result<Value, String> {
        let base = plugin_directory()?;
        let data = self.data_directory(&base);
        let access = Access::from_json(request)?;
        access.validate()?;
        if access.way == Way::Tunnel && !access::tunnel_account_saved(&data) {
            return Err("Sign in to an OpenMausBot account before turning on the tunnel".into());
        }
        if access.way == Way::Tailscale && !access::tailscale_installed() {
            return Err("Tailscale is not installed on this machine".into());
        }
        fs::create_dir_all(&base).map_err(|_| "Cannot create OpenMausBot runtime directory")?;
        access.save(&base)?;
        self.restart();
        self.access()
    }

    pub fn login_start(&self, email: &str) -> Result<Value, String> {
        let base = plugin_directory()?;
        if !matches!(installer::install_mode(&base), InstallMode::Installed) {
            return Err("Install OpenMausBot first".into());
        }
        let data = self.data_directory(&base);
        let home = data.join("home");
        fs::create_dir_all(&home).map_err(|_| "Cannot create OpenMausBot data directory")?;
        self.login.start(email, &base, &data, &home)?;
        Ok(self.login.public())
    }

    pub fn login_code(&self, code: &str) -> Result<Value, String> {
        self.login.code(code)?;
        Ok(self.login.public())
    }

    pub fn cli(&self) -> Option<Cli> {
        self.cli.lock().unwrap().clone()
    }

    /// The CLI for a tool call, waiting up to `wait` for a server that is
    /// starting. The host starts on demand, so the first call often arrives
    /// while the server is still coming up (it used to fail at once and the
    /// Chat gave up). An installed server that is not running is launched
    /// here. Without the CLI in time, the error tells the agent what to do.
    pub fn cli_within(self: &Arc<Self>, wait: Duration) -> Result<Cli, String> {
        if let Some(cli) = self.cli() {
            return Ok(cli);
        }
        let installed = plugin_directory().is_ok_and(|base| base.join(".installed").exists());
        if installed && !matches!(self.status().phase.as_str(), "starting" | "installing") {
            self.launch();
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if let Some(cli) = self.cli() {
                return Ok(cli);
            }
            if !matches!(
                self.status().phase.as_str(),
                "starting" | "installing" | "ready"
            ) {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        if let Some(cli) = self.cli() {
            return Ok(cli);
        }
        let status = self.status();
        Err(not_ready_message(&status.phase, &status.detail, installed))
    }

    /// The node's loopback plugin API, where finished jobs are published.
    pub fn host_api(&self) -> Option<crate::context::HostApi> {
        self.context.lock().unwrap().host_api.clone()
    }

    /// The CLI, the harness event session and the room watcher, once the
    /// server answers on `port`.
    fn start_links(&self, base: &Path, home: &Path, port: u16, mcp: Option<(String, String)>) {
        let mut env = installer::node_env_pairs(base, home);
        env.push(("OMB_PORT".into(), port.to_string().into()));
        let cli = Cli {
            program: installer::node_binary(base),
            prefix: vec![installer::omb_cli(base).into_os_string()],
            env,
        };
        *self.cli.lock().unwrap() = Some(cli.clone());
        let session = mcp.map(|(url, key)| {
            let rooms = pom_mcp::RoomMap::new(pom_mcp::rooms_file(base));
            let poster = cli.clone();
            pom_mcp::Session::start(url, key, move |data| {
                pom_mcp::relay_event(&data, &rooms, &|room, text| {
                    pom_mcp::post_with_cli(&poster, room, text)
                });
            })
        });
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(host) = self.context.lock().unwrap().host_api.clone() {
            pom_mcp::watch_rooms(cli, host, stop.clone());
        }
        *self.links.lock().unwrap() = Some((session, stop));
    }

    fn stop_links(&self) {
        self.cli.lock().unwrap().take();
        if let Some((_session, stop)) = self.links.lock().unwrap().take() {
            stop.store(true, Ordering::SeqCst);
        }
    }

    /// Stops the server and starts it again once the old launch thread ended.
    pub fn restart(self: &Arc<Self>) {
        let this = Arc::clone(self);
        thread::spawn(move || {
            this.stop();
            this.set("starting", "Restarting OpenMausBot");
            for _ in 0..100 {
                if !*this.busy.lock().unwrap() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            this.set("waiting", "Restarting OpenMausBot");
            this.launch();
        });
    }

    /// OpenMausBot's data lives in the plugin's own folder, out of the
    /// person's workspace. A data folder an earlier release kept in the
    /// workspace (`<workspace>/.openmausbot`) moves here once, in `start`.
    fn data_directory(&self, base: &Path) -> PathBuf {
        base.join("data")
    }

    fn start(self: &Arc<Self>) -> Result<(), String> {
        let base = plugin_directory()?;
        fs::create_dir_all(&base).map_err(|_| "Cannot create OpenMausBot runtime directory")?;
        private_directory(&base)?;
        let _ = fs::remove_file(base.join(LEGACY_POM_MCP_KEY_FILE));
        self.stop();
        let data = self.data_directory(&base);
        // Only here, with the server stopped.
        let legacy = self.context.lock().unwrap().workspace_state_dir();
        if let Some(legacy) = legacy {
            move_legacy_data(&legacy, &data);
        }
        let home = data.join("home");
        fs::create_dir_all(&home).map_err(|_| "Cannot create OpenMausBot data directory")?;
        private_directory(&data)?;

        let mode = match installer::install_mode(&base) {
            InstallMode::Fresh => Some("install"),
            InstallMode::Update => Some("update"),
            InstallMode::Installed => None,
        };
        if mode.is_some() {
            self.set("installing", "Installing OpenMausBot (see install.log)");
        }
        let report = |step: Step, measured: Option<f64>| {
            let Some(mode) = mode else { return };
            let mut status = self.status.lock().unwrap();
            let since = match status.step {
                Some((current, since, _)) if current == step => since,
                _ => Instant::now(),
            };
            status.step = Some((step, since, measured));
            status.mode = Some(mode);
        };
        installer::ensure(
            &base,
            &home,
            |command| self.run_install_step(command, &base),
            &report,
        )?;

        let gateway = self.context.lock().unwrap().gateway.clone();
        if let Some(gateway) = &gateway {
            report(Step::Connect, None);
            let served = installer::gateway_models(&gateway.openai_base_url, &gateway.api_key);
            installer::register_pom(&data, &gateway.openai_base_url, served.as_deref())?;
        }
        let node_mcp = self.context.lock().unwrap().mcp.clone();
        let mcp = match (&gateway, node_mcp) {
            (Some(_), Some(mcp)) => {
                installer::register_pom_mcp(&data, &mcp.url, &mcp.api_key)?;
                // The event session opens the coding-agent plugins explicitly.
                Some((installer::pom_harness_mcp_url(&mcp.url), mcp.api_key))
            }
            _ => {
                installer::remove_pom_mcp(&data)?;
                None
            }
        };

        self.set("starting", "Starting OpenMausBot");
        let access = Access::load(&base);
        let port = match self.serve(&base, &data, &home, &access, gateway.as_ref()) {
            Ok(port) => {
                *self.access_failed.lock().unwrap() = None;
                port
            }
            // Phone access is optional: a way in that fails (Tailscale not
            // allowed, tunnel down, port taken) must not keep OpenMausBot
            // closed. Start it on this machine only and say why.
            Err(error) if access.exposed() => {
                self.stop();
                *self.access_failed.lock().unwrap() = Some(error);
                self.serve(&base, &data, &home, &Access::default(), gateway.as_ref())?
            }
            Err(error) => return Err(error),
        };
        self.start_links(&base, &home, port, mcp);
        let bridge = bridge::start(port).map_err(|_| "Cannot start the OpenMausBot bridge")?;
        let (bridge_port, token) = (bridge.port, bridge.token.clone());
        if let Some(running) = self.process.lock().unwrap().as_mut() {
            running._bridge = Some(bridge);
        }
        let detail = if self.access_failed.lock().unwrap().is_some() {
            "OpenMausBot is running; phone access failed (see Phone access)"
        } else {
            "OpenMausBot is running"
        };
        *self.status.lock().unwrap() = Status {
            port: Some(bridge_port),
            token: Some(token),
            ..Status::new("ready", detail)
        };
        loop {
            thread::sleep(Duration::from_secs(2));
            if self.process.lock().unwrap().is_none() {
                return Ok(());
            }
            if self.exited() {
                self.process.lock().unwrap().take();
                self.stop_links();
                self.set("error", "OpenMausBot stopped; see server.log");
                return Ok(());
            }
        }
    }

    /// Starts `serve` with this access and waits until it answers: its loopback port.
    fn serve(
        &self,
        base: &Path,
        data: &Path,
        home: &Path,
        access: &Access,
        gateway: Option<&crate::context::Gateway>,
    ) -> Result<u16, String> {
        clear_foreign_lease(data, &host_name());
        let port = if access.exposed() {
            fixed_port(access.port, access.lan)?
        } else {
            free_port()?
        };
        let webhook = free_port()?;
        let log =
            fs::File::create(base.join("server.log")).map_err(|_| "Cannot open server log")?;
        let errors = log.try_clone().map_err(|_| "Cannot open server log")?;
        let mut command = Command::new(installer::node_binary(base));
        command
            .arg(installer::omb_cli(base))
            .args([
                "serve",
                "--no-pair",
                "--port",
                &port.to_string(),
                "--data-dir",
            ])
            .arg(data)
            .args(access.serve_args())
            .current_dir(data);
        installer::node_environment(&mut command, base, home);
        command
            .env("OMB_DATA_DIR", data)
            .env("OMB_WEBHOOK_PORT", webhook.to_string())
            .env("OMB_SERVER_NAME", "POM");
        if let Some(gateway) = gateway {
            command.env(installer::POM_KEY_ENV, &gateway.api_key);
        }
        // Chrome's own sandbox moves into a new user namespace; where the
        // node cannot make one (a container's seccomp, the plugin host's
        // sandbox), Chrome aborts at start and every bot loses its browser.
        // There the browser runs without it, inside the container and the
        // plugin host's sandbox, as OpenMausBot itself advises; an operator's
        // own `OMB_BROWSER_SANDBOX` is left as set.
        if std::env::var_os("OMB_BROWSER_SANDBOX").is_none()
            && !user_namespaces_available(&installer::node_binary(base))
        {
            command.env("OMB_BROWSER_SANDBOX", "0");
        }
        command.stdin(Stdio::null()).stdout(log).stderr(errors);
        own_process_group(&mut command);
        let child = command
            .spawn()
            .map_err(|_| "Cannot start OpenMausBot; see server.log")?;
        *self.process.lock().unwrap() = Some(Running {
            child,
            _bridge: None,
        });

        let deadline = Instant::now() + START_TIMEOUT;
        while !healthy(port) {
            if self.exited() {
                return Err(last_log_line(&base.join("server.log")).map_or_else(
                    || "OpenMausBot stopped while starting; see server.log".into(),
                    |line| format!("OpenMausBot stopped while starting: {line}"),
                ));
            }
            if Instant::now() > deadline {
                return Err("OpenMausBot did not answer in time; see server.log".into());
            }
            thread::sleep(Duration::from_millis(500));
        }
        Ok(port)
    }

    fn exited(&self) -> bool {
        match self.process.lock().unwrap().as_mut() {
            Some(running) => !matches!(running.child.try_wait(), Ok(None)),
            None => true,
        }
    }

    fn run_install_step(&self, mut command: Command, base: &Path) -> Result<(), String> {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(base.join("install.log"))
            .map_err(|_| "Cannot open install log")?;
        let errors = log.try_clone().map_err(|_| "Cannot open install log")?;
        command.stdin(Stdio::null()).stdout(log).stderr(errors);
        own_process_group(&mut command);
        *self.installer.lock().unwrap() = Some(
            command
                .spawn()
                .map_err(|_| "Cannot run npm; see install.log")?,
        );
        loop {
            let outcome = {
                let mut installer = self.installer.lock().unwrap();
                match installer.as_mut() {
                    None => return Err("OpenMausBot installation interrupted".into()),
                    Some(child) => match child.try_wait() {
                        Ok(Some(exit)) => {
                            *installer = None;
                            Some(exit)
                        }
                        Ok(None) => None,
                        Err(_) => return Err("Cannot monitor the installation".into()),
                    },
                }
            };
            if let Some(exit) = outcome {
                return if exit.success() {
                    Ok(())
                } else {
                    Err("OpenMausBot installation failed; see install.log".into())
                };
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Ends the install and the server with everything they started: the
    /// bots' engines, shells and browsers live in the server's process group.
    pub fn stop(&self) {
        self.stop_links();
        if let Some(child) = self.installer.lock().unwrap().take() {
            end_group(child);
        }
        if let Some(running) = self.process.lock().unwrap().take() {
            end_group(running.child);
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether a process started here can move into a new user namespace, as
/// Chrome's sandbox does: `program` (any binary, run with `--version`) is
/// started after `unshare(CLONE_NEWUSER)` in the child. Only Linux has the
/// question; elsewhere the answer is yes.
fn user_namespaces_available(program: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let mut probe = Command::new(program);
        probe
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            probe.pre_exec(|| {
                if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        probe.status().is_ok_and(|status| status.success())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = program;
        true
    }
}

fn own_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// SIGTERM to the group, SIGKILL after a grace time (Windows: `taskkill /T`).
fn end_group(mut child: Child) {
    #[cfg(unix)]
    unsafe {
        libc::killpg(child.id() as i32, libc::SIGTERM);
        for _ in 0..50 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        libc::killpg(child.id() as i32, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|_| "No free loopback port".into())
}

/// The server's last words, which name what it refused (a way in it
/// cannot open, a port in use).
fn last_log_line(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(|line| line.chars().take(400).collect())
}

/// The operator's port, checked free where the server will listen.
fn fixed_port(port: u16, lan: bool) -> Result<u16, String> {
    let host = if lan { "0.0.0.0" } else { "127.0.0.1" };
    TcpListener::bind((host, port))
        .map(|_| port)
        .map_err(|_| format!("Port {port} is in use; choose another in Phone access"))
}

/// `GET /api/health` answers and names OpenMausBot.
fn healthy(port: u16) -> bool {
    let Ok(mut stream) =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let request =
        format!("GET /api/health HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nconnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut reply = String::new();
    let _ = stream.take(64 * 1024).read_to_string(&mut reply);
    reply.starts_with("HTTP/1.1 200") && reply.contains("openmausbot")
}

fn private_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| "Cannot secure OpenMausBot directory")?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// OpenMausBot's lock on its data folder (upstream `acquireDataDirLease`).
const LEASE_FILE: &str = "openmausbot-server.lease";

/// Moves the workspace's `legacy` folder to `data`. A `data` that already
/// holds files (a start before the move) is kept aside as
/// `data.before-workspace-move`, never deleted. The workspace and the plugin
/// folder are often different mounts (a container), where a rename fails: the
/// folder is then copied, and the old one renamed `.openmausbot.moved` only
/// after the copy succeeded.
fn move_legacy_data(legacy: &Path, data: &Path) {
    if !legacy.is_dir() {
        return;
    }
    let empty = |path: &Path| {
        fs::read_dir(path).map_or(true, |mut entries| {
            entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == "home"))
        })
    };
    if data.exists() {
        if empty(data) {
            let _ = fs::remove_dir_all(data);
        } else {
            let aside = data.with_file_name("data.before-workspace-move");
            if aside.exists() || fs::rename(data, &aside).is_err() {
                return;
            }
        }
    }
    if let Some(parent) = data.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::rename(legacy, data).is_ok() {
        return;
    }
    if copy_tree(legacy, data).is_ok() {
        let _ = fs::rename(legacy, legacy.with_file_name(".openmausbot.moved"));
    } else {
        // A half copy must not be taken for the data next time.
        let _ = fs::remove_dir_all(data);
    }
}

/// Copies a folder with its files, folders and symlinks.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    fs::set_permissions(to, fs::metadata(from)?.permissions())?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// This machine's (or container's) host name, as OpenMausBot records it.
fn host_name() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            return String::from_utf8_lossy(&buffer[..end]).into_owned();
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// The data folder is this plugin's own, so a lease another host name wrote
/// is a server that is gone: a container recreated with a new name leaves
/// one, and OpenMausBot refuses to start over it. A lease of this host stays:
/// OpenMausBot checks its process itself.
fn clear_foreign_lease(data: &Path, host: &str) {
    let path = data.join(LEASE_FILE);
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let owner = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|lease| lease["host"].as_str().map(str::to_owned));
    if host.is_empty() || owner.as_deref() == Some(host) {
        return;
    }
    let _ = fs::remove_file(path);
}

/// What a tool call answers when the server is not up in time.
fn not_ready_message(phase: &str, detail: &str, installed: bool) -> String {
    match phase {
        "installing" => format!(
            "OpenMausBot is still installing ({detail}): call the same tool again in a minute"
        ),
        "starting" | "ready" => {
            "OpenMausBot is starting: call the same tool again in a few seconds".into()
        }
        "error" => format!("OpenMausBot failed to start: {detail}. Open it in POM to see why"),
        _ if !installed => "OpenMausBot is not installed yet: open it in POM to install it".into(),
        _ => "OpenMausBot is starting: call the same tool again in a few seconds".into(),
    }
}

#[cfg(test)]
mod tests {

    /// A probe that cannot run answers "no namespaces", so the browser is
    /// never left with a sandbox that cannot start; a probe that runs agrees
    /// with whether this process may unshare at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_user_namespace_probe_runs_a_program() {
        assert!(!user_namespaces_available(Path::new(
            "/nonexistent/program"
        )));
        // A program that answers `--version` with success: Ubuntu's `sh` (dash)
        // refuses the flag, so it would read as "no namespaces" everywhere.
        let program = Path::new("/bin/true");
        if program.exists() {
            let direct = Command::new("unshare")
                .args(["-U", "true"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success());
            if let Ok(expected) = direct {
                assert_eq!(user_namespaces_available(program), expected);
            }
        }
    }
    use super::*;
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn progress_never_goes_back_or_reaches_a_step_end_early() {
        assert_eq!(progress_at(Step::Node, Duration::ZERO, Some(0.5)), 19);
        let mut last = 0;
        for seconds in 0..600 {
            let now = progress_at(Step::Packages, SECOND * seconds, None);
            assert!(now >= last);
            last = now;
        }
        assert!(last < 95);
    }

    #[test]
    fn status_never_leaks_the_bridge_token() {
        let status = Status {
            port: Some(42),
            token: Some("secret-secret-secret".into()),
            ..Status::new("ready", "ok")
        };
        assert!(!status.public().to_string().contains("secret"));
        assert_eq!(status.upstream()["token"], "secret-secret-secret");
        assert_eq!(
            Status::new("installing", "x").upstream()["status"],
            "starting"
        );
        assert_eq!(Status::new("error", "boom").upstream()["error"], "boom");
    }

    #[test]
    fn a_tool_call_without_the_server_says_what_to_do() {
        assert!(not_ready_message("starting", "x", true).contains("again in a few seconds"));
        assert!(not_ready_message("installing", "npm", true).contains("again in a minute"));
        assert!(not_ready_message("error", "boom", true).contains("boom"));
        assert!(not_ready_message("waiting", "x", false).contains("not installed"));
    }

    #[test]
    fn an_accepted_launch_leaves_the_error_at_once() {
        let supervisor = Supervisor::new();
        supervisor.set("error", "download interrupted");
        assert_eq!(supervisor.begin_launch(), Some(true));
        assert_eq!(supervisor.status().phase, "starting");
        assert_eq!(supervisor.begin_launch(), None);
    }

    #[test]
    fn a_lease_of_another_host_is_removed_and_ours_is_kept() {
        let data = std::env::temp_dir().join(format!("omb-lease-{}", std::process::id()));
        fs::create_dir_all(&data).unwrap();
        let lease = data.join(LEASE_FILE);
        fs::write(&lease, r#"{"pid":1,"host":"old-container"}"#).unwrap();
        clear_foreign_lease(&data, "new-container");
        assert!(!lease.exists());
        fs::write(&lease, r#"{"pid":1,"host":"new-container"}"#).unwrap();
        clear_foreign_lease(&data, "new-container");
        assert!(lease.exists());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn workspace_data_moves_into_the_plugin_folder_once() {
        let root = std::env::temp_dir().join(format!("omb-move-{}", std::process::id()));
        let legacy = root.join("workspace/.openmausbot");
        let data = root.join("plugin/data");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.json"), "{}").unwrap();
        fs::create_dir_all(data.join("home")).unwrap();
        move_legacy_data(&legacy, &data);
        assert!(data.join("config.json").is_file());
        assert!(!legacy.exists());
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.json"), "old").unwrap();
        fs::create_dir_all(legacy.join("bots")).unwrap();
        move_legacy_data(&legacy, &data);
        // The workspace's data wins; what started without it is kept aside.
        assert_eq!(fs::read_to_string(data.join("config.json")).unwrap(), "old");
        assert!(data.join("bots").is_dir());
        assert_eq!(
            fs::read_to_string(root.join("plugin/data.before-workspace-move/config.json")).unwrap(),
            "{}"
        );
        let copied = root.join("copy");
        fs::create_dir_all(root.join("tree/a")).unwrap();
        fs::write(root.join("tree/a/f"), "x").unwrap();
        copy_tree(&root.join("tree"), &copied).unwrap();
        assert_eq!(fs::read_to_string(copied.join("a/f")).unwrap(), "x");
        let _ = fs::remove_dir_all(&root);
    }
}
