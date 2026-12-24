use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct TestEnv {
    home: PathBuf,
    daemon: Option<Child>,
    session_ttl_secs: Option<u64>,
    reaper_interval_ms: Option<u64>,
    mcp_request_timeout_secs: Option<u64>,
    mcp_probe_timeout_secs: Option<u64>,
    fake_mcp_hang_tool: Option<String>,
    fake_mcp_hang_secs: Option<u64>,
    fake_mcp_persist_pages: bool,
    upload_file_cdp_fallback: bool,
    devtools: Vec<FakeDevTools>,
    extra_env: Vec<(String, String)>,
}

struct FakeDevTools {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    state: Arc<Mutex<FakeState>>,
}

struct FakeTarget {
    id: String,
    url: String,
    history: Vec<String>,
    history_index: usize,
    nav_marker: Option<String>,
}

impl FakeTarget {
    fn new(id: String, url: String) -> Self {
        Self {
            id,
            history: vec![url.clone()],
            url,
            history_index: 0,
            nav_marker: None,
        }
    }
}

struct FakeState {
    targets: Vec<FakeTarget>,
    markers: HashMap<String, String>,
    file_input_calls: Vec<(String, Vec<String>)>,
    dialog_watchers: usize,
    pending_dialogs: Vec<(String, String)>,
    handled_dialogs: Vec<(String, bool)>,
    init_scripts: Vec<String>,
    removed_init_scripts: Vec<String>,
    reloads: Vec<bool>,
    mouse_clicks: Vec<(String, f64, f64)>,
}

impl FakeDevTools {
    fn navigate(&self, id: &str, url: &str) {
        let mut state = self.state.lock().unwrap();
        let target = state
            .targets
            .iter_mut()
            .find(|target| target.id == id)
            .unwrap();
        target.url = url.to_string();
    }

    fn remove_target(&self, id: &str) {
        let mut state = self.state.lock().unwrap();
        state.targets.retain(|target| target.id != id);
    }

    fn target_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|target| target.id.clone())
            .collect()
    }

    fn file_input_calls(&self) -> Vec<(String, Vec<String>)> {
        self.state.lock().unwrap().file_input_calls.clone()
    }

    fn dialog_watcher_count(&self) -> usize {
        self.state.lock().unwrap().dialog_watchers
    }

    fn queue_dialog(&self, target_id: &str, dialog_type: &str) {
        self.state
            .lock()
            .unwrap()
            .pending_dialogs
            .push((target_id.to_string(), dialog_type.to_string()));
    }

    fn handled_dialogs(&self) -> Vec<(String, bool)> {
        self.state.lock().unwrap().handled_dialogs.clone()
    }
}

static NEXT_TEST_ENV_ID: AtomicU64 = AtomicU64::new(1);

impl TestEnv {
    fn new(tag: &str) -> Self {
        Self::new_with_options(tag, None, None, None, None, None, None)
    }

    fn new_with_reaper(
        tag: &str,
        session_ttl_secs: Option<u64>,
        reaper_interval_ms: Option<u64>,
    ) -> Self {
        Self::new_with_options(
            tag,
            session_ttl_secs,
            reaper_interval_ms,
            None,
            None,
            None,
            None,
        )
    }

    fn new_with_mcp_timeout(tag: &str, timeout_secs: u64, hang_tool: &str) -> Self {
        Self::new_with_options(
            tag,
            None,
            None,
            Some(timeout_secs),
            Some(1),
            Some(hang_tool.to_string()),
            None,
        )
    }

    fn new_with_transient_mcp_timeout(
        tag: &str,
        timeout_secs: u64,
        probe_timeout_secs: u64,
        hang_tool: &str,
        hang_secs: u64,
    ) -> Self {
        Self::new_with_options(
            tag,
            None,
            None,
            Some(timeout_secs),
            Some(probe_timeout_secs),
            Some(hang_tool.to_string()),
            Some(hang_secs),
        )
    }

    fn new_with_persistent_mcp(tag: &str) -> Self {
        let mut env = Self::new(tag);
        env.fake_mcp_persist_pages = true;
        env
    }

    fn new_with_upload_file_fallback(tag: &str) -> Self {
        let mut env = Self::new(tag);
        env.upload_file_cdp_fallback = true;
        env
    }

    fn new_with_options(
        tag: &str,
        session_ttl_secs: Option<u64>,
        reaper_interval_ms: Option<u64>,
        mcp_request_timeout_secs: Option<u64>,
        mcp_probe_timeout_secs: Option<u64>,
        fake_mcp_hang_tool: Option<String>,
        fake_mcp_hang_secs: Option<u64>,
    ) -> Self {
        let home = std::env::temp_dir().join(format!(
            "cdt-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEST_ENV_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join(".config/chrome-devtools")).unwrap();
        fs::create_dir_all(home.join(".cache/chrome-devtools/daemons")).unwrap();
        fs::write(
            home.join(".config/chrome-devtools/config.toml"),
            "[[profiles]]\nname = \"default\"\n",
        )
        .unwrap();

        let devtools = spawn_fake_devtools();
        fs::write(
            home.join(".cache/chrome-devtools/daemons/default.port"),
            devtools.port.to_string(),
        )
        .unwrap();

        Self {
            home,
            daemon: None,
            session_ttl_secs,
            reaper_interval_ms,
            mcp_request_timeout_secs,
            mcp_probe_timeout_secs,
            fake_mcp_hang_tool,
            fake_mcp_hang_secs,
            fake_mcp_persist_pages: false,
            upload_file_cdp_fallback: false,
            devtools: vec![devtools],
            extra_env: Vec::new(),
        }
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_chrome-devtools"));
        command
            .env("HOME", &self.home)
            .env("CHROME_DEVTOOLS_MCP_COMMAND", fake_mcp_path())
            .env("CHROME", "/nonexistent-chrome-for-tests")
            // Never start a real sellaite desktop (sway) from the tests.
            .env("CHROME_DEVTOOLS_SELLAITE_COMMAND", "")
            .env_remove("CHROME_DEVTOOLS_DISPLAY")
            .env_remove("CHROME_DEVTOOLS_CHROME_EXTRA_ARGS")
            .env_remove("CHROME_DEVTOOLS_DISABLED_TOOLS");
        if let Some(value) = self.session_ttl_secs {
            command.env("CHROME_DEVTOOLS_SESSION_IDLE_TTL_SECS", value.to_string());
        }
        if let Some(value) = self.reaper_interval_ms {
            command.env(
                "CHROME_DEVTOOLS_SESSION_REAPER_INTERVAL_MS",
                value.to_string(),
            );
        }
        if let Some(value) = self.mcp_request_timeout_secs {
            command.env(
                "CHROME_DEVTOOLS_MCP_REQUEST_TIMEOUT_SECS",
                value.to_string(),
            );
            // Lower the timeout of heavy tools (take_snapshot etc.) to the same value so the
            // timeout reproduction tests work
            command.env(
                "CHROME_DEVTOOLS_MCP_HEAVY_REQUEST_TIMEOUT_SECS",
                value.to_string(),
            );
        }
        if let Some(value) = self.mcp_probe_timeout_secs {
            command.env("CHROME_DEVTOOLS_MCP_PROBE_TIMEOUT_SECS", value.to_string());
        }
        if let Some(value) = self.fake_mcp_hang_tool.as_ref() {
            command.env("FAKE_MCP_HANG_TOOL", value);
        }
        if let Some(value) = self.fake_mcp_hang_secs {
            command.env("FAKE_MCP_HANG_SECS", value.to_string());
        }
        if self.fake_mcp_persist_pages {
            command.env("FAKE_MCP_PERSIST_PAGES", "1");
        }
        if self.upload_file_cdp_fallback {
            command.env("CHROME_DEVTOOLS_UPLOAD_FILE_CDP_FALLBACK", "1");
        } else {
            command.env_remove("CHROME_DEVTOOLS_UPLOAD_FILE_CDP_FALLBACK");
        }
        for (key, value) in &self.extra_env {
            command.env(key, value);
        }
        command
    }

    fn use_devtools_port(&self, port: u16) {
        fs::write(
            self.home
                .join(".cache/chrome-devtools/daemons/default.port"),
            port.to_string(),
        )
        .unwrap();
    }

    fn replace_devtools(&mut self) -> u16 {
        self.devtools.clear();
        let devtools = spawn_fake_devtools();
        let port = devtools.port;
        fs::write(
            self.home
                .join(".cache/chrome-devtools/daemons/default.port"),
            port.to_string(),
        )
        .unwrap();
        self.devtools.push(devtools);
        port
    }

    fn start_daemon(&mut self) {
        let stderr_path = self.home.join("daemon.stderr");
        let stderr = fs::File::create(&stderr_path).unwrap();
        let child = self
            .cli()
            .args(["daemon", "run-daemon", "--profile", "default"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap();
        self.daemon = Some(child);
        let socket = self.socket_path();
        let started = Instant::now();
        while !socket.exists() {
            if started.elapsed() >= Duration::from_secs(10) {
                let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
                let status = self
                    .daemon
                    .as_mut()
                    .and_then(|child| child.try_wait().ok().flatten())
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "running".to_string());
                panic!(
                    "daemon socket did not appear within 10s: socket={} status={status} stderr={stderr}",
                    socket.display()
                );
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn socket_path(&self) -> PathBuf {
        self.home
            .join(".cache/chrome-devtools/daemons/default.sock")
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(self.socket_path()).unwrap()
    }

    fn run_cli(&self, args: &[&str]) -> (bool, String) {
        let output = self.cli().args(args).output().unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), combined)
    }

    fn run_json(&self, args: &[&str]) -> (bool, serde_json::Value, String) {
        let output = self.cli().args(args).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let combined = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
        let value = serde_json::from_str(&stdout).unwrap_or(serde_json::Value::Null);
        (output.status.success(), value, combined)
    }

    fn daemon_status(&self) -> serde_json::Value {
        let (ok, value, output) =
            self.run_json(&["daemon", "get-daemon-status", "--profile", "default"]);
        assert!(ok, "status failed: {output}");
        value
    }

    fn session_ids(&self) -> Vec<String> {
        let (ok, value, output) =
            self.run_json(&["session", "list-sessions", "--profile", "default"]);
        assert!(ok, "session list-sessions failed: {output}");
        value["Sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|session| session["SessionId"].as_str().map(str::to_string))
            .collect()
    }

    fn wait_status_field_at_least(&self, key: &str, expected: u64) -> serde_json::Value {
        let started = Instant::now();
        loop {
            let status = self.daemon_status();
            if status[key].as_u64().is_some_and(|value| value >= expected) {
                return status;
            }
            if started.elapsed() >= Duration::from_secs(5) {
                panic!("{key} did not reach {expected}: {status}");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_session(
        &self,
        session: &str,
        check: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let started = Instant::now();
        loop {
            let (ok, value, output) =
                self.run_json(&["session", "list-sessions", "--profile", "default"]);
            assert!(ok, "session list-sessions failed: {output}");
            if let Some(state) = value["Sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|state| state["SessionId"] == session && check(state))
            {
                return state.clone();
            }
            if started.elapsed() >= Duration::from_secs(5) {
                panic!("session {session} did not reach the expected state: {value}");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn create_session(&self) -> String {
        let (ok, value, output) =
            self.run_json(&["session", "create-session", "--profile", "default"]);
        assert!(ok, "session create-session failed: {output}");
        value["SessionId"]
            .as_str()
            .expect("session id in output")
            .to_string()
    }

    fn close_session(&self, session: &str) {
        // A client that just disconnected may still hold the session until the daemon notices.
        let started = Instant::now();
        loop {
            let (ok, output) = self.run_cli(&[
                "session",
                "close-session",
                "--profile",
                "default",
                "--session-id",
                session,
            ]);
            if ok {
                return;
            }
            if !output.contains("session in use") || started.elapsed() >= Duration::from_secs(5) {
                panic!("session close-session failed: {output}");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!(
                "daemon stderr:\n{}",
                fs::read_to_string(self.home.join("daemon.stderr")).unwrap_or_default()
            );
        }
        if let Some(child) = self.daemon.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let daemons = self.home.join(".cache/chrome-devtools/daemons");
        // A daemon restarted by the CLI and an on-demand sellaite supervisor are not children of
        // the test; stop them by their recorded pids.
        if let Ok(pid) = fs::read_to_string(daemons.join("default.pid")) {
            let _ = Command::new("kill")
                .arg(pid.trim())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(pid) = fs::read_to_string(daemons.join("default.sellaite.json"))
            .ok()
            .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
            .and_then(|value| value["SupervisorPid"].as_u64())
        {
            let _ = Command::new("kill")
                .arg(pid.to_string())
                .stderr(Stdio::null())
                .status();
        }
        let mut escaped_home = String::new();
        for character in self.home.display().to_string().chars() {
            if "\\.^$|?*+()[]{}".contains(character) {
                escaped_home.push('\\');
            }
            escaped_home.push(character);
        }
        let _ = Command::new("pkill")
            .args(["-f", "--"])
            .arg(format!("{escaped_home}/"))
            .status();
        let _ = fs::remove_dir_all(&self.home);
    }
}

impl Drop for FakeDevTools {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn fake_mcp_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-mcp.sh")
}

fn spawn_fake_devtools() -> FakeDevTools {
    spawn_fake_devtools_on(TcpListener::bind("127.0.0.1:0").unwrap())
}

fn spawn_fake_devtools_on(listener: TcpListener) -> FakeDevTools {
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let state = Arc::new(Mutex::new(FakeState {
        targets: vec![FakeTarget::new(
            "FAKETARGET1".to_string(),
            "about:blank".to_string(),
        )],
        markers: HashMap::new(),
        file_input_calls: Vec::new(),
        dialog_watchers: 0,
        pending_dialogs: Vec::new(),
        handled_dialogs: Vec::new(),
        init_scripts: Vec::new(),
        removed_init_scripts: Vec::new(),
        reloads: Vec::new(),
        mouse_clicks: Vec::new(),
    }));
    let state_for_thread = Arc::clone(&state);
    let handle = thread::spawn(move || {
        while !stop_for_thread.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            let mut buffer = [0u8; 1024];
            let bytes = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..bytes]).to_string();
            let request_line = request.lines().next().unwrap_or("").to_string();
            let path = request_line.split_whitespace().nth(1).unwrap_or("");
            if request.starts_with("GET /json/version ") {
                let body = format!(
                    r#"{{"Browser":"fake","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/fake"}}"#
                );
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if request.starts_with("GET /json ") {
                let items = state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .iter()
                    .map(|target| {
                        format!(
                            r#"{{"id":"{id}","type":"page","url":"{url}","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/{id}"}}"#,
                            id = target.id,
                            url = target.url
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let body = format!("[{items}]");
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if request.contains("Upgrade: websocket") {
                let target_id = path
                    .strip_prefix("/devtools/page/")
                    .unwrap_or("")
                    .to_string();
                let _ = stream.write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: fake\r\n\r\n",
                );
                // The dialog watcher keeps a persistent connection per tab, so blocking the accept
                // loop on a single connection would leave subsequent /json requests unread.
                let state = Arc::clone(&state_for_thread);
                thread::spawn(move || handle_fake_cdp(stream, state, target_id));
            } else if let Some(close_id) = path.strip_prefix("/json/close/") {
                state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .retain(|target| target.id != close_id);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nTarget is closing",
                );
            } else if let Some(url) = request
                .strip_prefix("PUT /json/new?")
                .and_then(|rest| rest.split_whitespace().next())
            {
                let id = format!(
                    "FAKENEW{}",
                    state_for_thread.lock().unwrap().targets.len() + 1
                );
                state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .push(FakeTarget::new(id.clone(), url.to_string()));
                let body = format!(r#"{{"id":"{id}","type":"page","url":"{url}","title":""}}"#);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if let Some(query) = path.strip_prefix("/__fake/add?") {
                let (id, url) = fake_query_pair(query, "id", "url");
                state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .push(FakeTarget::new(id, url));
                respond_fake_ok(&mut stream);
            } else if let Some(query) = path.strip_prefix("/__fake/marker?") {
                let (id, value) = fake_query_pair(query, "id", "value");
                state_for_thread.lock().unwrap().markers.insert(id, value);
                respond_fake_ok(&mut stream);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"Browser\":\"fake\"}",
                );
            }
        }
    });
    FakeDevTools {
        port,
        stop,
        handle: Some(handle),
        state,
    }
}

fn fake_query_pair(query: &str, first: &str, second: &str) -> (String, String) {
    let rest = query.strip_prefix(&format!("{first}=")).unwrap();
    let (first_value, rest) = rest.split_once(&format!("&{second}=")).unwrap();
    (first_value.to_string(), rest.to_string())
}

fn respond_fake_ok(stream: &mut TcpStream) {
    let _ =
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
}

fn pop_next_dialog(state: &Arc<Mutex<FakeState>>, target_id: &str) -> Option<String> {
    let mut guard = state.lock().unwrap();
    let pos = guard
        .pending_dialogs
        .iter()
        .position(|(tid, _)| tid == target_id)?;
    Some(guard.pending_dialogs.remove(pos).1)
}

fn send_dialog_event(stream: &mut TcpStream, dialog_type: &str) -> bool {
    let event = serde_json::json!({
        "method": "Page.javascriptDialogOpening",
        "params": {
            "type": dialog_type,
            "message": format!("fake {dialog_type}")
        }
    })
    .to_string();
    write_fake_ws_text(stream, &event).is_ok()
}

fn handle_fake_cdp(mut stream: TcpStream, state: Arc<Mutex<FakeState>>, target_id: String) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
    let mut is_dialog_watcher = false;
    let mut dialog_open = false;
    loop {
        if is_dialog_watcher && !dialog_open {
            if let Some(dialog_type) = pop_next_dialog(&state, &target_id) {
                if !send_dialog_event(&mut stream, &dialog_type) {
                    break;
                }
                dialog_open = true;
            }
        }
        let text = match read_fake_ws_text(&mut stream) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(_) => break,
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let id = value["id"].clone();
        let response = match value["method"].as_str().unwrap_or("") {
            "DOM.getDocument" => serde_json::json!({
                "id": id,
                "result": {
                    "root": {
                        "nodeId": 1
                    }
                }
            }),
            "DOM.querySelector" => serde_json::json!({
                "id": id,
                "result": {
                    "nodeId": 7
                }
            }),
            "DOM.setFileInputFiles" => {
                let files = value["params"]["files"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                state
                    .lock()
                    .unwrap()
                    .file_input_calls
                    .push((target_id.clone(), files));
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Runtime.evaluate" if value["params"]["returnByValue"] == serde_json::json!(false) => {
                // Evaluation that grabs an element. Real Chrome returns a remote object, and the
                // caller passes its objectId to DOM.setFileInputFiles.
                serde_json::json!({
                    "id": id,
                    "result": {
                        "result": {
                            "objectId": "fake-object-1"
                        }
                    }
                })
            }
            "Page.enable" => {
                if value.get("params").is_none() {
                    is_dialog_watcher = true;
                    state.lock().unwrap().dialog_watchers += 1;
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.handleJavaScriptDialog" => {
                let accept = value["params"]["accept"].as_bool().unwrap_or(false);
                dialog_open = false;
                state
                    .lock()
                    .unwrap()
                    .handled_dialogs
                    .push((target_id.clone(), accept));
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                let src = value["params"]["source"].as_str().unwrap_or("").to_string();
                state.lock().unwrap().init_scripts.push(src);
                serde_json::json!({
                    "id": id,
                    "result": {"identifier": "fake-init-1"}
                })
            }
            "Page.removeScriptToEvaluateOnNewDocument" => {
                let ident = value["params"]["identifier"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                state.lock().unwrap().removed_init_scripts.push(ident);
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.reload" => {
                let ignore_cache = value["params"]["ignoreCache"].as_bool().unwrap_or(false);
                let mut state = state.lock().unwrap();
                state.reloads.push(ignore_cache);
                if let Some(target) = state.targets.iter_mut().find(|t| t.id == target_id) {
                    target.nav_marker = None;
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.getNavigationHistory" => {
                let state = state.lock().unwrap();
                let (current_index, entries) = state
                    .targets
                    .iter()
                    .find(|t| t.id == target_id)
                    .map(|t| {
                        let entries: Vec<serde_json::Value> = t
                            .history
                            .iter()
                            .enumerate()
                            .map(|(idx, u)| serde_json::json!({"id": (idx + 1) as i64, "url": u}))
                            .collect();
                        (t.history_index as i64, entries)
                    })
                    .unwrap_or((0, Vec::new()));
                serde_json::json!({
                    "id": id,
                    "result": {
                        "currentIndex": current_index,
                        "entries": entries
                    }
                })
            }
            "Page.navigateToHistoryEntry" => {
                let entry_id = value["params"]["entryId"].as_i64().unwrap_or(1);
                let idx = (entry_id - 1).max(0) as usize;
                let mut state = state.lock().unwrap();
                if let Some(target) = state.targets.iter_mut().find(|t| t.id == target_id) {
                    if let Some(url) = target.history.get(idx).cloned() {
                        target.history_index = idx;
                        target.url = url;
                        target.nav_marker = None;
                    }
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.printToPDF" => {
                use base64::Engine;
                serde_json::json!({
                    "id": id,
                    "result": {
                        "data": base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fake-pdf\n")
                    }
                })
            }
            "Input.dispatchMouseEvent" => {
                if value["params"]["type"] == "mousePressed" {
                    let x = value["params"]["x"].as_f64().unwrap_or(0.0);
                    let y = value["params"]["y"].as_f64().unwrap_or(0.0);
                    state
                        .lock()
                        .unwrap()
                        .mouse_clicks
                        .push((target_id.clone(), x, y));
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Runtime.evaluate" => {
                let expression = value["params"]["expression"].as_str().unwrap_or("");
                let result_value = if let Some(token) = expression
                    .strip_prefix("window.__cdtNavigation = '")
                    .and_then(|rest| rest.strip_suffix('\''))
                {
                    if let Some(target) = state
                        .lock()
                        .unwrap()
                        .targets
                        .iter_mut()
                        .find(|t| t.id == target_id)
                    {
                        target.nav_marker = Some(token.to_string());
                    }
                    serde_json::Value::Null
                } else if expression
                    .contains("document.readyState === 'complete' ? location.href : null")
                {
                    let state = state.lock().unwrap();
                    match state.targets.iter().find(|t| t.id == target_id) {
                        Some(target)
                            if !expression.contains("window.__cdtNavigation")
                                || target.nav_marker.is_none() =>
                        {
                            serde_json::json!(target.url)
                        }
                        _ => serde_json::Value::Null,
                    }
                } else if expression.contains("const els = (")
                    && expression.contains("scrollIntoView")
                {
                    let label = if expression.contains("els[1]") {
                        "Read Docs"
                    } else {
                        "Place Order"
                    };
                    serde_json::json!({"x": 42.0, "y": 84.0, "label": label, "disabled": false})
                } else if expression.contains("querySelectorAll('a, button, input") {
                    serde_json::json!([
                        {"tag": "button", "type": "", "label": "Place Order", "href": "", "disabled": false},
                        {"tag": "a", "type": "", "label": "Read Docs", "href": "https://example.test/docs", "disabled": false}
                    ])
                } else if expression.contains("getBoundingClientRect") {
                    serde_json::json!({"x": 100.0, "y": 200.0})
                } else if expression.contains("__cdt_pin") {
                    match state.lock().unwrap().markers.remove(&target_id) {
                        Some(marker) => serde_json::json!(marker),
                        None => serde_json::Value::Null,
                    }
                } else if expression.contains("readyState: document.readyState") {
                    let state = state.lock().unwrap();
                    let url = state
                        .targets
                        .iter()
                        .find(|target| target.id == target_id)
                        .map(|target| target.url.clone())
                        .unwrap_or_default();
                    serde_json::json!({"url": url, "title": "Fake Title", "readyState": "loading"})
                } else if expression.contains("JSON.stringify") {
                    serde_json::json!("false")
                } else if expression == "location.href" {
                    let state = state.lock().unwrap();
                    state
                        .targets
                        .iter()
                        .find(|target| target.id == target_id)
                        .map(|target| serde_json::json!(target.url))
                        .unwrap_or(serde_json::Value::Null)
                } else if expression.contains("__ready") {
                    serde_json::json!(true)
                } else {
                    serde_json::json!(false)
                };
                serde_json::json!({
                    "id": id,
                    "result": {
                        "result": {
                            "value": result_value
                        }
                    }
                })
            }
            "Runtime.callFunctionOn" => {
                let declaration = value["params"]["functionDeclaration"]
                    .as_str()
                    .unwrap_or("");
                let result_value = if declaration.contains("JSON.stringify(this)") {
                    serde_json::json!("{\"scriptMode\":true,\"answer\":42}")
                } else if declaration.contains("getBoundingClientRect") {
                    serde_json::json!({"x": 100.0, "y": 200.0})
                } else {
                    serde_json::json!(true)
                };
                serde_json::json!({
                    "id": id,
                    "result": {
                        "result": {
                            "value": result_value
                        }
                    }
                })
            }
            "Page.navigate" => {
                let url = value["params"]["url"].as_str().unwrap_or("").to_string();
                if let Some(target) = state
                    .lock()
                    .unwrap()
                    .targets
                    .iter_mut()
                    .find(|target| target.id == target_id)
                {
                    let next_idx = target.history_index + 1;
                    target.history.truncate(next_idx);
                    target.history.push(url.clone());
                    target.history_index = next_idx;
                    target.url = url;
                    target.nav_marker = None;
                }
                serde_json::json!({
                    "id": id,
                    "result": {"frameId": "fake-frame", "loaderId": "fake-loader"}
                })
            }
            "Target.createTarget" => {
                let url = value["params"]["url"].as_str().unwrap_or("").to_string();
                let mut state = state.lock().unwrap();
                let new_id = format!("FAKENATIVE{}", state.targets.len() + 1);
                state.targets.push(FakeTarget::new(new_id.clone(), url));
                serde_json::json!({
                    "id": id,
                    "result": {"targetId": new_id}
                })
            }
            "Page.captureScreenshot" => {
                use base64::Engine;
                serde_json::json!({
                    "id": id,
                    "result": {"data": base64::engine::general_purpose::STANDARD.encode(&target_id)}
                })
            }
            _ => serde_json::json!({
                "id": id,
                "result": {}
            }),
        };
        let _ = write_fake_ws_text(&mut stream, &response.to_string());
    }
}

fn read_fake_ws_text(stream: &mut TcpStream) -> Result<Option<String>, String> {
    let mut head = [0_u8; 2];
    match stream.read_exact(&mut head) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    }
    let opcode = head[0] & 0x0f;
    if opcode == 0x8 {
        return Err("closed".to_string());
    }
    let masked = head[1] & 0x80 != 0;
    let mut len = (head[1] & 0x7f) as u64;
    if len == 126 {
        let mut extended = [0_u8; 2];
        stream
            .read_exact(&mut extended)
            .map_err(|error| error.to_string())?;
        len = u16::from_be_bytes(extended) as u64;
    } else if len == 127 {
        let mut extended = [0_u8; 8];
        stream
            .read_exact(&mut extended)
            .map_err(|error| error.to_string())?;
        len = u64::from_be_bytes(extended);
    }
    let mut mask = [0_u8; 4];
    if masked {
        stream
            .read_exact(&mut mask)
            .map_err(|error| error.to_string())?;
    }
    let mut payload = vec![0_u8; len as usize];
    stream
        .read_exact(&mut payload)
        .map_err(|error| error.to_string())?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    String::from_utf8(payload)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn write_fake_ws_text(stream: &mut TcpStream, text: &str) -> Result<(), String> {
    let payload = text.as_bytes();
    let mut frame = Vec::new();
    frame.push(0x81);
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame).map_err(|error| error.to_string())
}

fn control_roundtrip(stream: &mut UnixStream, command: &str) -> String {
    stream
        .write_all(format!("__chrome_devtools_daemon__:{command}\n").as_bytes())
        .unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    line.trim_end().to_string()
}

fn bind_stream(stream: &mut UnixStream, session: &str) {
    let bound = control_roundtrip(stream, &format!("bind session={session}"));
    assert_eq!(bound, format!("bound={session}"));
}

fn json_roundtrip(stream: &mut UnixStream, request: serde_json::Value) -> serde_json::Value {
    stream
        .write_all(request.to_string().as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(line.trim_end()).unwrap()
}

fn tool_call(
    stream: &mut UnixStream,
    id: u64,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    json_roundtrip(
        stream,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }),
    )
}

fn content_text(response: &serde_json::Value) -> &str {
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("response has no text content: {response}"))
}

fn uid_token(response: &serde_json::Value) -> String {
    uid_tokens(response).remove(0)
}

fn uid_tokens(response: &serde_json::Value) -> Vec<String> {
    let text = content_text(response);
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find("uid=u:") {
        let after = &rest[index + 4..];
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        tokens.push(after[..end].to_string());
        rest = &after[end..];
    }
    assert!(!tokens.is_empty(), "uid token in response: {text}");
    tokens
}

fn selected_page_id(response: &serde_json::Value) -> u64 {
    response["result"]["structuredContent"]["pages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|page| page["selected"] == true)
        .and_then(|page| page["id"].as_u64())
        .unwrap()
}

fn page_ids(response: &serde_json::Value) -> Vec<u64> {
    response["result"]["structuredContent"]["pages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|page| page["id"].as_u64())
        .collect()
}

#[test]
fn smoke_session_create_and_batch() {
    let mut env = TestEnv::new("smoke");
    env.start_daemon();
    let session = env.create_session();

    let script = env.home.join("batch.json");
    fs::write(
        &script,
        r#"[{"Type":"tool","Name":"take_snapshot","Args":{}}]"#,
    )
    .unwrap();
    let steps = format!("file://{}", script.display());
    let (ok, output) = env.run_cli(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        &session,
        "--steps",
        &steps,
    ]);
    assert!(ok, "batch failed: {output}");
    assert!(output.contains("snapshot page="), "batch output: {output}");
}

#[test]
fn batch_failure_emits_json_error_on_stdout() {
    let mut env = TestEnv::new("batcherr");
    env.start_daemon();
    let script = env.home.join("batch.json");
    fs::write(
        &script,
        r#"[{"Type":"tool","Name":"take_snapshot","Args":{}}]"#,
    )
    .unwrap();
    let steps = format!("file://{}", script.display());
    let output = env
        .cli()
        .args([
            "mcp",
            "run-batch",
            "--profile",
            "default",
            "--session-id",
            "sess-bogus",
            "--steps",
            &steps,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(254));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    assert_eq!(parsed["Steps"], serde_json::json!([]));
    assert!(
        parsed["Error"]
            .as_str()
            .unwrap()
            .contains("unknown session")
    );
}

fn write_script(env: &TestEnv, body: &str) -> PathBuf {
    let script = env.home.join("script.json");
    fs::write(&script, body).unwrap();
    script
}

fn batch_args(session: &str, script: &Path) -> Vec<String> {
    [
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        session,
        "--steps",
        &format!("file://{}", script.display()),
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

fn arg_refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

#[test]
fn batch_treats_a_navigation_context_loss_as_navigated() {
    let mut env = TestEnv::new("batchnav");
    env.start_daemon();
    let session = env.create_session();
    let script = write_script(
        &env,
        r#"[{"Type":"tool","Name":"navigating_click","Label":"nav"},{"Type":"tool","Name":"take_snapshot","Label":"after"}]"#,
    );
    let mut args = batch_args(&session, &script);
    args.push("--fail-fast".to_string());
    let (ok, value, output) = env.run_json(&arg_refs(&args));
    assert!(ok, "batch failed: {output}");
    let results = &value["Steps"];
    assert_eq!(results[0]["Navigated"], serde_json::json!(true));
    assert_eq!(results[0]["Error"], serde_json::Value::Null);
    assert_eq!(results[0]["Result"]["isError"], serde_json::json!(false));
    assert!(
        results[1]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("snapshot page="),
        "output: {output}"
    );
    assert!(results[1].get("Navigated").is_none());
}

#[test]
fn batch_rejects_a_sleep_tool_step_before_running_anything() {
    let mut env = TestEnv::new("batchsleep");
    env.start_daemon();
    let script = write_script(
        &env,
        r#"[{"Type":"tool","Name":"take_snapshot"},{"Type":"tool","Name":"sleep_ms","Args":{"ms":1000}}]"#,
    );
    let output = env
        .cli()
        .args(batch_args("sess-bogus", &script))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(252));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("step 2: 'sleep_ms' is a step type, not a tool")
            && error.contains("Step types: tool, sleep_ms"),
        "error: {error}"
    );
}

#[test]
fn batch_reports_the_keys_of_a_step_without_type() {
    let mut env = TestEnv::new("batchkeys");
    env.start_daemon();
    let script = write_script(&env, r#"[{"Name":"take_snapshot","Args":{}}]"#);
    let (ok, output) = env.run_cli(&arg_refs(&batch_args("sess-bogus", &script)));
    assert!(!ok);
    assert!(
        output.contains("step 1 missing 'Type' (found: Name, Args)"),
        "output: {output}"
    );
}

#[test]
fn session_in_use_names_the_holder() {
    let mut env = TestEnv::new("inuse");
    env.start_daemon();
    let session = env.create_session();
    let mut holder = env.connect();
    let bound = control_roundtrip(&mut holder, &format!("bind session={session} pid=4242"));
    assert_eq!(bound, format!("bound={session}"));

    let script = write_script(&env, r#"[{"Type":"tool","Name":"take_snapshot"}]"#);
    let (ok, output) = env.run_cli(&arg_refs(&batch_args(&session, &script)));
    assert!(!ok);
    assert!(
        output.contains(&format!("session in use: {session} (held by pid 4242 for ")),
        "output: {output}"
    );
    let state = env.wait_session(&session, |_| true);
    assert_eq!(state["OwnerPid"], 4242, "state: {state}");
}

#[test]
fn goto_and_wait_failures_report_the_page_state() {
    let mut env = TestEnv::new("waitdiag");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let goto = tool_error_text(&tool_call(
        &mut stream,
        500,
        "goto",
        serde_json::json!({"url": "https://slow.test/", "waitExpression": "window.__never", "timeout": 300, "interval": 50}),
    ));
    assert!(
        goto.contains("goto timed out after 300ms while waiting for window.__never")
            && goto.contains("current url: https://slow.test/")
            && goto.contains("title: \"Fake Title\"")
            && goto.contains("condition evaluated to: false"),
        "message: {goto}"
    );

    let wait = tool_error_text(&tool_call(
        &mut stream,
        501,
        "wait_for_js",
        serde_json::json!({"expression": "window.__never", "timeout": 300, "interval": 50}),
    ));
    assert!(
        wait.contains("wait_for_js timed out after 300ms")
            && wait.contains("current url: https://slow.test/"),
        "message: {wait}"
    );
}

#[test]
fn direct_list_goes_through_the_running_daemon() {
    let mut env = TestEnv::new("directlist");
    env.start_daemon();
    let (ok, output) = env.run_cli(&["mcp", "list-direct-tools", "--profile", "default"]);
    assert!(ok, "list-direct-tools failed: {output}");
    assert!(
        output.contains("holds the profile lock") && output.contains("\"Tools\""),
        "output: {output}"
    );
}

#[test]
fn client_disconnect_does_not_kill_daemon() {
    let mut env = TestEnv::new("disconnect");
    env.start_daemon();
    let session = env.create_session();

    {
        let mut stream = env.connect();
        let bound = control_roundtrip(&mut stream, &format!("bind session={session}"));
        assert_eq!(bound, format!("bound={session}"));
        stream
            .write_all(
                br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"click","arguments":{}}}"#,
            )
            .unwrap();
        stream.write_all(b"\n").unwrap();
        stream.flush().unwrap();
    }

    thread::sleep(Duration::from_secs(1));
    let mut stream = env.connect();
    let status = control_roundtrip(&mut stream, "status");
    assert!(
        status.contains("daemon=ready"),
        "daemon died after client disconnect: {status}"
    );

    let sessions = env.session_ids();
    assert!(
        sessions.contains(&session),
        "session lost after another client's disconnect: {sessions:?}"
    );
}

#[test]
fn client_kill_during_bound_tool_keeps_session() {
    let mut env = TestEnv::new_with_mcp_timeout("killcall", 1, "take_snapshot");
    env.start_daemon();
    let session = env.create_session();

    {
        let mut stream = env.connect();
        let bound = control_roundtrip(&mut stream, &format!("bind session={session}"));
        assert_eq!(bound, format!("bound={session}"));
        stream
            .write_all(
                br#"{"jsonrpc":"2.0","id":171,"method":"tools/call","params":{"name":"take_snapshot","arguments":{}}}"#,
            )
            .unwrap();
        stream.write_all(b"\n").unwrap();
        stream.flush().unwrap();
    }

    env.wait_session(&session, |state| state["Owned"] == false);
    thread::sleep(Duration::from_secs(2));
    let status = env.daemon_status();
    assert_eq!(status["Respawns"], 0, "status: {status}");
    env.wait_session(&session, |state| state["Owned"] == false);
}

#[test]
fn string_jsonrpc_id_roundtrips_through_daemon() {
    let mut env = TestEnv::new("stringid");
    env.start_daemon();
    let session = env.create_session();

    let mut stream = env.connect();
    let bound = control_roundtrip(&mut stream, &format!("bind session={session}"));
    assert_eq!(bound, format!("bound={session}"));
    stream
        .write_all(br#"{"jsonrpc":"2.0","id":"client-a","method":"tools/list","params":{}}"#)
        .unwrap();
    stream.write_all(b"\n").unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(value["id"], "client-a");
    let click = value["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "click")
        .unwrap();
    assert!(click["inputSchema"]["properties"].get("pageId").is_none());
}

#[test]
fn unbound_tool_call_is_rejected() {
    let mut env = TestEnv::new("unbound");
    env.start_daemon();

    let mut stream = env.connect();
    stream
        .write_all(
            br#"{"jsonrpc":"2.0","id":"client-a","method":"tools/call","params":{"name":"click","arguments":{}}}"#,
        )
        .unwrap();
    stream.write_all(b"\n").unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(value["id"], "client-a");
    assert_eq!(
        value["error"]["message"],
        "session bind required for MCP forwarding"
    );
}

#[test]
fn control_commands_respond_while_client_bound() {
    let mut env = TestEnv::new("busy");
    env.start_daemon();
    let session = env.create_session();

    let mut holder = env.connect();
    let bound = control_roundtrip(&mut holder, &format!("bind session={session}"));
    assert_eq!(bound, format!("bound={session}"));

    let mut stream = env.connect();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(b"__chrome_devtools_daemon__:session_create\n")
        .unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("session_create should answer within 5s while another client is bound");
    assert!(line.starts_with("session="), "unexpected response: {line}");
}

#[test]
fn daemon_starts_mcp_with_page_id_routing_and_hides_page_id_schema() {
    let mut env = TestEnv::new("pageidflag");
    env.start_daemon();
    let args = fs::read_to_string(env.home.join("fake-mcp-args")).unwrap();
    assert!(args.contains("--pageIdRouting"), "args: {args}");

    let (ok, value, output) = env.run_json(&["mcp", "list-tools", "--profile", "default"]);
    assert!(ok, "mcp list-tools failed: {output}");
    let tools = value["Tools"].as_array().unwrap();
    let click = tools.iter().find(|tool| tool["name"] == "click").unwrap();
    let select_page = tools
        .iter()
        .find(|tool| tool["name"] == "select_page")
        .unwrap();
    assert!(
        click["inputSchema"]["properties"].get("pageId").is_none(),
        "output: {output}"
    );
    assert!(
        click["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry.as_str() != Some("pageId")),
        "output: {output}"
    );
    assert!(
        select_page["inputSchema"]["properties"]
            .get("pageId")
            .is_some(),
        "output: {output}"
    );
}

#[test]
fn multiple_sessions_can_bind_at_the_same_time() {
    let mut env = TestEnv::new("multibind");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();

    let mut first_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    let mut second_stream = env.connect();
    bind_stream(&mut second_stream, &second);

    let first_response = tool_call(
        &mut first_stream,
        10,
        "list_console_messages",
        serde_json::json!({}),
    );
    let second_response = tool_call(
        &mut second_stream,
        11,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&first_response).contains("ok page="));
    assert!(content_text(&second_response).contains("ok page="));
}

#[test]
fn session_tabs_keep_snapshot_state_independent() {
    let mut env = TestEnv::new("tabstate");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_page = selected_page_id(&tool_call(
        &mut first_stream,
        20,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    ));
    let second_page = selected_page_id(&tool_call(
        &mut second_stream,
        21,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    ));
    assert_ne!(first_page, second_page);

    let first_snapshot = tool_call(
        &mut first_stream,
        22,
        "take_snapshot",
        serde_json::json!({}),
    );
    let second_snapshot = tool_call(
        &mut second_stream,
        23,
        "take_snapshot",
        serde_json::json!({}),
    );
    assert!(content_text(&first_snapshot).contains(&format!("page={first_page}")));
    assert!(content_text(&second_snapshot).contains(&format!("page={second_page}")));
    let first_token = uid_token(&first_snapshot);
    let second_token = uid_token(&second_snapshot);

    let first_click = tool_call(
        &mut first_stream,
        24,
        "click",
        serde_json::json!({"uid": first_token}),
    );
    let second_click = tool_call(
        &mut second_stream,
        25,
        "click",
        serde_json::json!({"uid": second_token}),
    );
    assert_eq!(
        content_text(&first_click),
        format!("clicked page={first_page}")
    );
    assert_eq!(
        content_text(&second_click),
        format!("clicked page={second_page}")
    );
}

#[test]
fn list_pages_marks_the_calling_session_page() {
    let mut env = TestEnv::new("listpages");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_page = selected_page_id(&tool_call(
        &mut first_stream,
        30,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    ));
    let second_page = selected_page_id(&tool_call(
        &mut second_stream,
        31,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    ));

    let first_pages = tool_call(&mut first_stream, 32, "list_pages", serde_json::json!({}));
    let second_pages = tool_call(&mut second_stream, 33, "list_pages", serde_json::json!({}));
    assert_eq!(selected_page_id(&first_pages), first_page);
    assert_eq!(selected_page_id(&second_pages), second_page);
}

#[test]
fn select_page_changes_only_the_calling_session_target() {
    let mut env = TestEnv::new("selectpage");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    tool_call(
        &mut first_stream,
        40,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    );
    let second_page = selected_page_id(&tool_call(
        &mut second_stream,
        41,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    ));
    tool_call(
        &mut first_stream,
        42,
        "select_page",
        serde_json::json!({"pageId": 1}),
    );

    let first_snapshot = tool_call(
        &mut first_stream,
        43,
        "take_snapshot",
        serde_json::json!({}),
    );
    let second_snapshot = tool_call(
        &mut second_stream,
        44,
        "take_snapshot",
        serde_json::json!({}),
    );
    assert!(content_text(&first_snapshot).contains("page=1 "));
    assert!(content_text(&second_snapshot).contains(&format!("page={second_page}")));
}

#[test]
fn session_attach_sets_page_target() {
    let mut env = TestEnv::new("attachpage");
    env.start_daemon();
    let session = env.create_session();

    let mut control = env.connect();
    let attached = control_roundtrip(
        &mut control,
        &format!("session_attach session={session} page=1"),
    );
    assert_eq!(attached, format!("session={session} page=1"));

    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let snapshot = tool_call(&mut stream, 50, "take_snapshot", serde_json::json!({}));
    assert!(content_text(&snapshot).contains("page=1 "));
}

#[test]
fn uid_token_from_another_session_is_rejected_before_mcp_forward() {
    let mut env = TestEnv::new("foreignuid");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    tool_call(
        &mut first_stream,
        60,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    );
    tool_call(
        &mut second_stream,
        61,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    );
    let token = uid_token(&tool_call(
        &mut first_stream,
        62,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let response = tool_call(
        &mut second_stream,
        63,
        "click",
        serde_json::json!({"uid": token}),
    );
    assert_eq!(
        response["error"]["message"],
        "uid token belongs to another session"
    );
}

#[test]
fn stale_uid_token_is_rejected_before_mcp_forward() {
    let mut env = TestEnv::new("staleuid");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    tool_call(
        &mut stream,
        70,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    );
    let old_token = uid_token(&tool_call(
        &mut stream,
        71,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let new_snapshot = tool_call(&mut stream, 72, "take_snapshot", serde_json::json!({}));
    assert_ne!(old_token, uid_token(&new_snapshot));
    let response = tool_call(
        &mut stream,
        73,
        "click",
        serde_json::json!({"uid": old_token}),
    );
    assert_eq!(response["error"]["message"], "stale uid token");
}

#[test]
fn evaluate_script_and_nested_uid_fields_translate_tokens() {
    let mut env = TestEnv::new("uidfields");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let page = selected_page_id(&tool_call(
        &mut stream,
        80,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    ));
    let tokens = uid_tokens(&tool_call(
        &mut stream,
        81,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let token = tokens[0].clone();
    let eval = tool_call(
        &mut stream,
        82,
        "evaluate_script",
        serde_json::json!({"function": "(el) => el.id", "args": [token.clone()]}),
    );
    assert_eq!(
        content_text(&eval),
        format!("evaluated page={page} arg={page}_button")
    );
    let form = tool_call(
        &mut stream,
        83,
        "fill_form",
        serde_json::json!({"elements": [{"uid": token.clone(), "value": "x"}]}),
    );
    assert_eq!(
        content_text(&form),
        format!("filled form page={page} raw={page}_button")
    );
    let drag = tool_call(
        &mut stream,
        84,
        "drag",
        serde_json::json!({"from_uid": token, "to_uid": tokens[1]}),
    );
    assert_eq!(
        content_text(&drag),
        format!("dragged page={page} from={page}_button to={page}_after")
    );
}

#[test]
fn upload_file_error_returns_hint_by_default() {
    let mut env = TestEnv::new("uploaddefault");
    env.start_daemon();
    let session = env.create_session();
    let file = env.home.join("upload.png");
    fs::write(&file, b"png").unwrap();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let token = uid_token(&tool_call(
        &mut stream,
        85,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = tool_call(
        &mut stream,
        86,
        "upload_file",
        serde_json::json!({"uid": token, "filePath": file.to_str().unwrap()}),
    );
    assert_eq!(upload["result"]["isError"], serde_json::json!(true));
    let text = content_text(&upload);
    assert!(
        text.contains("could not accept the file directly")
            && text.contains("clicking it did not trigger a file chooser"),
        "expected original MCP error in response: {upload}"
    );
    assert!(
        text.contains("set_file_input"),
        "expected set_file_input hint in response: {upload}"
    );
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "expected no DOM.setFileInputFiles calls by default: {:?}",
        env.devtools[0].file_input_calls()
    );
    let stderr = fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default();
    assert_one_line(&stderr, "upload_file_start request=86 ");
    assert_one_line(&stderr, "upload_file_end request=86 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=86 session={session} page=2 target=FAKETARGET2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=86 session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
}

#[test]
fn upload_file_error_falls_back_to_cdp() {
    let mut env = TestEnv::new_with_upload_file_fallback("uploadfb");
    env.start_daemon();
    let session = env.create_session();
    let file = env.home.join("upload.png");
    fs::write(&file, b"png").unwrap();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let token = uid_token(&tool_call(
        &mut stream,
        85,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = tool_call(
        &mut stream,
        86,
        "upload_file",
        serde_json::json!({"uid": token, "filePath": file.to_str().unwrap()}),
    );
    assert_eq!(content_text(&upload), "uploaded file via CDP fallback");
    assert_eq!(
        env.devtools[0].file_input_calls(),
        vec![(
            "FAKETARGET2".to_string(),
            vec![file.to_str().unwrap().to_string()]
        )]
    );
    let stderr = fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default();
    assert_one_line(&stderr, "upload_file_start request=86 ");
    assert_one_line(&stderr, "upload_file_end request=86 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=86 session={session} page=2 target=FAKETARGET2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_fallback request=86 session={session} page=2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=86 session={session} outcome=fallback_ok"
        )),
        "stderr: {stderr}"
    );
}

#[test]
fn two_sessions_upload_file_default_returns_error_with_hint() {
    let mut env = TestEnv::new("upload2def");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let file_a = env.home.join("first.png");
    let file_b = env.home.join("second.png");
    fs::write(&file_a, b"a").unwrap();
    fs::write(&file_b, b"b").unwrap();

    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_token = uid_token(&tool_call(
        &mut first_stream,
        401,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let second_token = uid_token(&tool_call(
        &mut second_stream,
        402,
        "take_snapshot",
        serde_json::json!({}),
    ));

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let path_a = file_a.to_str().unwrap().to_string();
    let path_b = file_b.to_str().unwrap().to_string();

    let h1 = thread::spawn(move || {
        b1.wait();
        tool_call(
            &mut first_stream,
            403,
            "upload_file",
            serde_json::json!({"uid": first_token, "filePath": path_a}),
        )
    });
    let h2 = thread::spawn(move || {
        b2.wait();
        tool_call(
            &mut second_stream,
            404,
            "upload_file",
            serde_json::json!({"uid": second_token, "filePath": path_b}),
        )
    });

    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();
    for response in [&r1, &r2] {
        assert_eq!(response["result"]["isError"], serde_json::json!(true));
        let text = content_text(response);
        assert!(
            text.contains("could not accept the file directly") && text.contains("set_file_input"),
            "response: {response}"
        );
    }
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "expected no DOM.setFileInputFiles calls: {:?}",
        env.devtools[0].file_input_calls()
    );
}

#[test]
fn two_sessions_upload_file_fallback_enabled_targets_own_page() {
    let mut env = TestEnv::new_with_upload_file_fallback("upload2fb");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let file_a = env.home.join("first.png");
    let file_b = env.home.join("second.png");
    fs::write(&file_a, b"a").unwrap();
    fs::write(&file_b, b"b").unwrap();

    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_token = uid_token(&tool_call(
        &mut first_stream,
        411,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let second_token = uid_token(&tool_call(
        &mut second_stream,
        412,
        "take_snapshot",
        serde_json::json!({}),
    ));

    let first_target = env.wait_session(&first, |state| state["TargetId"].is_string())["TargetId"]
        .as_str()
        .unwrap()
        .to_string();
    let second_target =
        env.wait_session(&second, |state| state["TargetId"].is_string())["TargetId"]
            .as_str()
            .unwrap()
            .to_string();
    assert_ne!(first_target, second_target);

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let path_a = file_a.to_str().unwrap().to_string();
    let path_b = file_b.to_str().unwrap().to_string();
    let path_a_expected = path_a.clone();
    let path_b_expected = path_b.clone();

    let h1 = thread::spawn(move || {
        b1.wait();
        tool_call(
            &mut first_stream,
            413,
            "upload_file",
            serde_json::json!({"uid": first_token, "filePath": path_a}),
        )
    });
    let h2 = thread::spawn(move || {
        b2.wait();
        tool_call(
            &mut second_stream,
            414,
            "upload_file",
            serde_json::json!({"uid": second_token, "filePath": path_b}),
        )
    });

    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();
    assert_eq!(content_text(&r1), "uploaded file via CDP fallback");
    assert_eq!(content_text(&r2), "uploaded file via CDP fallback");

    let calls = env.devtools[0].file_input_calls();
    assert_eq!(calls.len(), 2, "calls: {calls:?}");
    assert!(
        calls.contains(&(first_target.clone(), vec![path_a_expected])),
        "missing first session call on {first_target}: {calls:?}"
    );
    assert!(
        calls.contains(&(second_target.clone(), vec![path_b_expected])),
        "missing second session call on {second_target}: {calls:?}"
    );
}

#[test]
fn upload_file_fallback_enabled_unknown_target_fails_without_cdp_call() {
    let mut env = TestEnv::new_with_upload_file_fallback("uploadunk");
    env.start_daemon();
    let session = env.create_session();
    let file = env.home.join("upload.png");
    fs::write(&file, b"png").unwrap();

    env.devtools[0].remove_target("FAKETARGET1");
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    tool_call(
        &mut stream,
        420,
        "select_page",
        serde_json::json!({"pageId": 1}),
    );
    let session_state = env.wait_session(&session, |state| state["Page"] == 1);
    assert!(
        session_state["TargetId"].is_null(),
        "expected unresolved target for session: {session_state}"
    );

    // A second session keeps its own page open, so a live target the fallback could wrongly use
    // exists while the first session's target is unknown.
    let other = env.create_session();
    let mut other_stream = env.connect();
    bind_stream(&mut other_stream, &other);
    tool_call(
        &mut other_stream,
        430,
        "take_snapshot",
        serde_json::json!({}),
    );
    let other_target = env.wait_session(&other, |state| state["TargetId"].is_string())["TargetId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        env.devtools[0].target_ids().contains(&other_target),
        "expected the other session's target to stay live: {:?}",
        env.devtools[0].target_ids()
    );

    let token = uid_token(&tool_call(
        &mut stream,
        421,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = tool_call(
        &mut stream,
        422,
        "upload_file",
        serde_json::json!({"uid": token, "filePath": file.to_str().unwrap()}),
    );
    let calls = env.devtools[0].file_input_calls();
    assert!(
        !calls.iter().any(|(target, _)| target == &other_target),
        "expected no DOM.setFileInputFiles call on the other session's target {other_target}: {calls:?}"
    );
    assert!(
        calls.is_empty(),
        "expected no DOM.setFileInputFiles calls when target is unknown: {calls:?}"
    );
    assert_eq!(upload["result"]["isError"], serde_json::json!(true));
    let stderr = fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default();
    assert_one_line(&stderr, "upload_file_start request=422 ");
    assert_one_line(&stderr, "upload_file_end request=422 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=422 session={session} page=1 target=none"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_fallback_failed request=422 session={session} page=1"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=422 session={session} outcome=fallback_failed"
        )),
        "stderr: {stderr}"
    );
}

fn daemon_stderr(env: &TestEnv) -> String {
    fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default()
}

fn assert_one_line(stderr: &str, prefix: &str) {
    let count = stderr
        .lines()
        .filter(|line| line.starts_with(prefix))
        .count();
    assert_eq!(
        count, 1,
        "expected one line starting with {prefix:?}: {stderr}"
    );
}

fn raw_tool_call(
    stream: &mut UnixStream,
    id: serde_json::Value,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    json_roundtrip(
        stream,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }),
    )
}

#[test]
fn page_scoped_call_with_non_object_arguments_is_refused() {
    let mut env = TestEnv::new("pageargs");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    for (index, arguments) in [
        serde_json::json!("not an object"),
        serde_json::json!(["pageId", 1]),
        serde_json::json!(null),
        serde_json::json!(7),
    ]
    .into_iter()
    .enumerate()
    {
        let id = 440 + index as u64;
        let response = raw_tool_call(
            &mut stream,
            serde_json::json!(id),
            "list_console_messages",
            arguments.clone(),
        );
        assert_eq!(
            response["id"],
            serde_json::json!(id),
            "response: {response}"
        );
        assert!(
            response["error"]["message"].is_string(),
            "expected a JSON-RPC error for arguments {arguments}: {response}"
        );
        assert!(
            response.get("result").is_none(),
            "page-scoped call with arguments {arguments} reached MCP: {response}"
        );
    }
    let fine = tool_call(
        &mut stream,
        449,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert_eq!(content_text(&fine), "ok page=2");

    let upload = raw_tool_call(
        &mut stream,
        serde_json::json!(450),
        "upload_file",
        serde_json::json!("/tmp/upload.png"),
    );
    assert!(upload["error"]["message"].is_string(), "response: {upload}");
    let stderr = daemon_stderr(&env);
    assert_one_line(&stderr, "upload_file_start request=450 ");
    assert_one_line(&stderr, "upload_file_end request=450 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=450 session={session} page=none target=none"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=450 session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
}

#[test]
fn upload_file_without_bound_session_logs_start_and_end() {
    let mut env = TestEnv::new("uploadunbound");
    env.start_daemon();
    let mut stream = env.connect();
    let upload = tool_call(
        &mut stream,
        460,
        "upload_file",
        serde_json::json!({"uid": "u:x", "filePath": "/tmp/upload.png"}),
    );
    assert!(upload["error"]["message"].is_string(), "response: {upload}");
    let stderr = daemon_stderr(&env);
    assert_one_line(&stderr, "upload_file_start request=460 ");
    assert_one_line(&stderr, "upload_file_end request=460 ");
    assert!(
        stderr.contains("upload_file_start request=460 session=none page=none target=none"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("upload_file_end request=460 session=none outcome=error"),
        "stderr: {stderr}"
    );
}

#[test]
fn upload_file_logs_start_and_end_when_session_page_fails() {
    let mut env = TestEnv::new_with_transient_mcp_timeout("uploadnopage", 1, 5, "new_page", 2);
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let upload = tool_call(
        &mut stream,
        470,
        "upload_file",
        serde_json::json!({"uid": "u:x", "filePath": "/tmp/upload.png"}),
    );
    assert!(upload["error"]["message"].is_string(), "response: {upload}");
    let stderr = daemon_stderr(&env);
    assert_one_line(&stderr, "upload_file_start request=470 ");
    assert_one_line(&stderr, "upload_file_end request=470 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=470 session={session} page=none target=none"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=470 session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "calls: {:?}",
        env.devtools[0].file_input_calls()
    );
}

#[test]
fn upload_file_request_id_stays_on_one_log_line() {
    let mut env = TestEnv::new("uploadlogid");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let forged = "upload_file_end request=1 session=forged outcome=ok";
    let id = format!("r1\n{forged}\r\u{2028}{forged}");
    let token = uid_token(&tool_call(
        &mut stream,
        480,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = raw_tool_call(
        &mut stream,
        serde_json::json!(id),
        "upload_file",
        serde_json::json!({"uid": token, "filePath": "/tmp/upload.png"}),
    );
    assert_eq!(upload["id"], serde_json::json!(id), "response: {upload}");
    let stderr = daemon_stderr(&env);
    let escaped_id = format!("\"r1\\n{forged}\\r\\u{{2028}}{forged}\"");
    assert_one_line(&stderr, &format!("upload_file_start request={escaped_id} "));
    assert_one_line(&stderr, &format!("upload_file_end request={escaped_id} "));
    assert!(
        stderr.contains(&format!(
            "upload_file_start request={escaped_id} session={session} page=2 target=FAKETARGET2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request={escaped_id} session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
    for line in stderr.split(['\n', '\r', '\u{2028}']) {
        assert!(
            !line.starts_with(forged),
            "a request value started a log line: {stderr:?}"
        );
    }
}

#[test]
fn native_tools_run_via_cdp_without_mcp() {
    let mut env = TestEnv::new("nativetools");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let navigated = tool_call(
        &mut stream,
        198,
        "goto",
        serde_json::json!({
            "url": "https://navigated.test/",
            "waitExpression": "window.__ready",
            "interval": 50
        }),
    );
    assert!(
        content_text(&navigated).contains("navigated to https://navigated.test/"),
        "response: {navigated}"
    );
    let session_state = env.wait_session(&session, |state| state["Page"] == 2);
    assert!(
        session_state["PageCreatedByDaemon"] == true,
        "fresh native call did not allocate a session page: {session_state}"
    );
    assert!(
        session_state["PageUrl"] == "https://navigated.test/",
        "native navigation URL was not recorded: {session_state}"
    );

    let screenshot_path = env.home.join("quiet.png");
    let screenshot = tool_call(
        &mut stream,
        199,
        "screenshot_quiet",
        serde_json::json!({"filePath": screenshot_path.to_str().unwrap()}),
    );
    assert!(
        content_text(&screenshot).contains("saved screenshot"),
        "response: {screenshot}"
    );
    assert_eq!(fs::read(&screenshot_path).unwrap(), b"FAKETARGET2");

    let ready = tool_call(
        &mut stream,
        200,
        "wait_for_js",
        serde_json::json!({"expression": "window.__ready", "interval": 50}),
    );
    assert!(
        content_text(&ready).contains("condition became truthy"),
        "response: {ready}"
    );

    let timeout = tool_call(
        &mut stream,
        201,
        "wait_for_js",
        serde_json::json!({"expression": "window.__never", "timeout": 300, "interval": 50}),
    );
    assert_eq!(timeout["result"]["isError"], serde_json::json!(true));
    assert!(
        content_text(&timeout).contains("timed out"),
        "response: {timeout}"
    );

    let clicked = tool_call(
        &mut stream,
        202,
        "click_selector",
        serde_json::json!({"selector": "#btn"}),
    );
    assert!(
        content_text(&clicked).contains("clicked #btn at (100, 200)"),
        "response: {clicked}"
    );

    let clicked_at = tool_call(
        &mut stream,
        203,
        "click_at",
        serde_json::json!({"x": 10, "y": 20}),
    );
    assert!(
        content_text(&clicked_at).contains("clicked at (10, 20)"),
        "response: {clicked_at}"
    );

    let key = tool_call(
        &mut stream,
        204,
        "dispatch_key",
        serde_json::json!({"key": "Escape"}),
    );
    assert!(
        content_text(&key).contains("dispatched key Escape"),
        "response: {key}"
    );
}

fn screenshot_target(env: &TestEnv, stream: &mut UnixStream, id: u64, name: &str) -> String {
    let path = env.home.join(format!("{name}.png"));
    let response = tool_call(
        stream,
        id,
        "screenshot_quiet",
        serde_json::json!({"filePath": path.to_str().unwrap()}),
    );
    assert!(
        content_text(&response).contains("saved screenshot"),
        "response: {response}"
    );
    String::from_utf8(fs::read(&path).unwrap()).unwrap()
}

#[test]
fn two_sessions_with_the_same_url_keep_their_own_tab() {
    let mut env = TestEnv::new("sameurl");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    tool_call(
        &mut first_stream,
        300,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );
    tool_call(
        &mut second_stream,
        301,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );

    assert_eq!(
        screenshot_target(&env, &mut first_stream, 302, "first"),
        "FAKETARGET2"
    );
    assert_eq!(
        screenshot_target(&env, &mut second_stream, 303, "second"),
        "FAKETARGET3"
    );
    let key = tool_call(
        &mut first_stream,
        304,
        "dispatch_key",
        serde_json::json!({"key": "Escape"}),
    );
    assert!(
        content_text(&key).contains("dispatched key Escape"),
        "response: {key}"
    );
}

#[test]
fn select_page_pins_the_tab_among_tabs_with_the_same_url() {
    let mut env = TestEnv::new("selectsameurl");
    env.start_daemon();
    let owner = env.create_session();
    let other = env.create_session();
    let mut owner_stream = env.connect();
    let mut other_stream = env.connect();
    bind_stream(&mut owner_stream, &owner);
    bind_stream(&mut other_stream, &other);

    tool_call(
        &mut owner_stream,
        310,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );
    tool_call(
        &mut owner_stream,
        311,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );

    for (id, page_id, expected) in [(312, 2, "FAKETARGET2"), (314, 3, "FAKETARGET3")] {
        tool_call(
            &mut other_stream,
            id,
            "select_page",
            serde_json::json!({"pageId": page_id}),
        );
        assert_eq!(
            screenshot_target(&env, &mut other_stream, id + 1, "selected"),
            expected
        );
    }
}

#[test]
fn session_keeps_its_tab_after_the_url_changes() {
    let mut env = TestEnv::new("urlchange");
    env.start_daemon();
    let owner = env.create_session();
    let other = env.create_session();
    let mut owner_stream = env.connect();
    let mut other_stream = env.connect();
    bind_stream(&mut owner_stream, &owner);
    bind_stream(&mut other_stream, &other);

    tool_call(
        &mut owner_stream,
        320,
        "new_page",
        serde_json::json!({"url": "https://before.test/"}),
    );
    env.devtools[0].navigate("FAKETARGET2", "https://after.test/#/redirected");

    assert_eq!(
        screenshot_target(&env, &mut owner_stream, 321, "owner"),
        "FAKETARGET2"
    );

    tool_call(
        &mut other_stream,
        322,
        "select_page",
        serde_json::json!({"pageId": 2}),
    );
    assert_eq!(
        screenshot_target(&env, &mut other_stream, 323, "other"),
        "FAKETARGET2"
    );

    let navigated = tool_call(
        &mut owner_stream,
        324,
        "goto",
        serde_json::json!({"url": "https://third.test/", "waitExpression": "window.__ready", "interval": 50}),
    );
    assert!(
        content_text(&navigated).contains("navigated to https://third.test/"),
        "response: {navigated}"
    );
    assert_eq!(
        screenshot_target(&env, &mut owner_stream, 325, "owner-after-goto"),
        "FAKETARGET2"
    );
}

struct RealChrome {
    child: Child,
    port: u16,
    profile_dir: PathBuf,
}

impl RealChrome {
    fn find_binary() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("CHROME_DEVTOOLS_TEST_CHROME") {
            return Some(PathBuf::from(path));
        }
        let path_var = std::env::var_os("PATH")?;
        [
            "google-chrome-stable",
            "google-chrome",
            "chromium",
            "chromium-browser",
        ]
        .iter()
        .flat_map(|name| std::env::split_paths(&path_var).map(move |dir| dir.join(name)))
        .find(|candidate| candidate.is_file())
    }

    fn launch(binary: &Path, tag: &str) -> Self {
        let profile_dir = std::env::temp_dir().join(format!(
            "cdt-chrome-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEST_ENV_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&profile_dir);
        fs::create_dir_all(&profile_dir).unwrap();
        let child = Command::new(binary)
            .args([
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--no-first-run",
                "--site-per-process",
                "--host-resolver-rules=MAP crossorigin.test 127.0.0.1",
                "--remote-debugging-port=0",
            ])
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(profile_dir.join("chrome.stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut chrome = Self {
            child,
            port: 0,
            profile_dir,
        };
        let active_port = chrome.profile_dir.join("DevToolsActivePort");
        let started = Instant::now();
        chrome.port = loop {
            if let Some(port) = fs::read_to_string(&active_port).ok().and_then(|text| {
                text.lines()
                    .next()
                    .and_then(|line| line.parse::<u16>().ok())
            }) {
                break port;
            }
            chrome.assert_alive("publishing DevToolsActivePort");
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "Chrome did not publish DevToolsActivePort: {}",
                chrome.diagnostics()
            );
            thread::sleep(Duration::from_millis(100));
        };
        while !(http_get_body(chrome.port, "/json/version").contains("200 OK")
            && http_get_body(chrome.port, "/json").contains("\"type\": \"page\""))
        {
            chrome.assert_alive("serving DevTools HTTP");
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "Chrome DevTools HTTP did not become ready: {}",
                chrome.diagnostics()
            );
            thread::sleep(Duration::from_millis(100));
        }
        chrome
    }

    fn assert_alive(&mut self, phase: &str) {
        if let Ok(Some(status)) = self.child.try_wait() {
            panic!(
                "Chrome exited with {status} while {phase}: {}",
                self.diagnostics()
            );
        }
    }

    fn diagnostics(&self) -> String {
        let stderr = fs::read_to_string(self.profile_dir.join("chrome.stderr")).unwrap_or_default();
        let version = http_get_body(self.port, "/json/version");
        format!(
            "port={} /json/version={version:?} stderr={stderr}",
            self.port
        )
    }
}

fn http_get_body(port: u16, path: &str) -> String {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return String::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return String::new();
    }
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(bytes) = stream.read(&mut chunk) {
        if bytes == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..bytes]);
    }
    String::from_utf8_lossy(&response).to_string()
}

impl Drop for RealChrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.profile_dir);
    }
}

struct FrameFixtureServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FrameFixtureServer {
    fn start(label: &'static str, cross_origin_url: String, log: Arc<Mutex<Vec<String>>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_for_thread.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let log = Arc::clone(&log);
                let cross_origin_url = cross_origin_url.clone();
                thread::spawn(move || serve_frame_fixture(stream, label, &cross_origin_url, &log));
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FrameFixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

const FRAME_CHILD_HTML: &str = r#"<!doctype html><body>
<input id="name" oninput="fetch('/report?name=' + encodeURIComponent(this.value))">
<input id="hidden" style="display:none">
<input type="file" id="file" onchange="fetch('/report?file=' + encodeURIComponent(this.files[0].name))">
<button id="go" onclick="fetch('/report?click=go')">go</button>
<iframe id="nested" src="/nested.html" width="300" height="80"></iframe>
</body>"#;

const FRAME_NESTED_HTML: &str = r#"<!doctype html><body>
<input id="deep" oninput="fetch('/report?deep=' + encodeURIComponent(this.value))">
</body>"#;

fn serve_frame_fixture(
    mut stream: TcpStream,
    label: &str,
    cross_origin_url: &str,
    log: &Mutex<Vec<String>>,
) {
    let mut buffer = [0u8; 4096];
    let bytes = stream.read(&mut buffer).unwrap_or(0);
    let request = String::from_utf8_lossy(&buffer[..bytes]).to_string();
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let body = if let Some(entry) = path.strip_prefix("/report?") {
        log.lock().unwrap().push(format!("{label}:{entry}"));
        String::new()
    } else if path == "/nested.html" {
        FRAME_NESTED_HTML.to_string()
    } else if path == "/child.html" {
        FRAME_CHILD_HTML.to_string()
    } else {
        format!(
            r#"<!doctype html><body><h1>parent</h1>
<input id="top" oninput="fetch('/report?top=' + encodeURIComponent(this.value))">
<iframe id="same" src="/child.html" style="position:absolute;left:60px;top:300px;width:400px;height:200px;border:3px solid red;padding:5px"></iframe>
<iframe id="cross" src="{cross_origin_url}/child.html" style="position:absolute;left:60px;top:800px;width:400px;height:200px"></iframe>
</body>"#
        )
    };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

fn tool_error_text(response: &serde_json::Value) -> String {
    assert_eq!(
        response["result"]["isError"],
        serde_json::json!(true),
        "expected a tool error: {response}"
    );
    content_text(response).to_string()
}

fn wait_for_log(log: &Mutex<Vec<String>>, expected: &str) {
    let started = Instant::now();
    loop {
        if log.lock().unwrap().iter().any(|entry| entry == expected) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "log never contained {expected}: {:?}",
            log.lock().unwrap()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn retry_tool(
    stream: &mut UnixStream,
    first_id: u64,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let started = Instant::now();
    let mut id = first_id;
    loop {
        let response = tool_call(stream, id, name, arguments.clone());
        if response["result"]["isError"] != serde_json::json!(true) {
            return response;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{name} kept failing: {response}"
        );
        id += 1;
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn iframe_elements_are_reachable_with_the_frame_separator() {
    let Some(binary) = RealChrome::find_binary() else {
        eprintln!("skipping: no Chrome binary (set CHROME_DEVTOOLS_TEST_CHROME)");
        return;
    };
    let chrome = RealChrome::launch(&binary, "frames");
    let log = Arc::new(Mutex::new(Vec::new()));
    let cross_server = FrameFixtureServer::start("cross", String::new(), Arc::clone(&log));
    let cross_origin_url = format!("http://crossorigin.test:{}", cross_server.port);
    let parent_server = FrameFixtureServer::start("same", cross_origin_url, Arc::clone(&log));

    let mut env = TestEnv::new("frames");
    env.use_devtools_port(chrome.port);
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let parent_url = format!("http://127.0.0.1:{}/", parent_server.port);
    let navigated = tool_call(
        &mut stream,
        400,
        "goto",
        serde_json::json!({"url": parent_url, "waitSelector": "iframe#cross"}),
    );
    assert!(
        content_text(&navigated).contains("navigated to"),
        "response: {navigated}"
    );

    retry_tool(
        &mut stream,
        410,
        "type_into",
        serde_json::json!({"selector": "iframe#same >>> #name", "text": "same-origin"}),
    );
    wait_for_log(&log, "same:name=same-origin");

    retry_tool(
        &mut stream,
        430,
        "type_into",
        serde_json::json!({"selector": "iframe#cross >>> #name", "text": "cross-origin"}),
    );
    wait_for_log(&log, "cross:name=cross-origin");

    retry_tool(
        &mut stream,
        450,
        "type_into",
        serde_json::json!({"selector": "iframe#cross >>> iframe#nested >>> #deep", "text": "nested"}),
    );
    wait_for_log(&log, "cross:deep=nested");

    let upload = env.home.join("upload.txt");
    fs::write(&upload, "attachment").unwrap();
    for (id, selector, label) in [
        (470, "iframe#same >>> #file", "same"),
        (471, "iframe#cross >>> #file", "cross"),
    ] {
        let response = tool_call(
            &mut stream,
            id,
            "set_file_input",
            serde_json::json!({"selector": selector, "filePaths": [upload.to_str().unwrap()]}),
        );
        assert!(
            content_text(&response).contains("attached 1 file(s)"),
            "response: {response}"
        );
        wait_for_log(&log, &format!("{label}:file=upload.txt"));
    }

    for (id, selector, label) in [
        (480, "iframe#same >>> #go", "same"),
        (481, "iframe#cross >>> #go", "cross"),
    ] {
        let response = tool_call(
            &mut stream,
            id,
            "click_selector",
            serde_json::json!({"selector": selector}),
        );
        assert!(
            content_text(&response).contains("clicked"),
            "response: {response}"
        );
        wait_for_log(&log, &format!("{label}:click=go"));
    }

    let missing_frame = tool_error_text(&tool_call(
        &mut stream,
        490,
        "type_into",
        serde_json::json!({"selector": "iframe#nosuch >>> #name", "text": "x"}),
    ));
    assert!(
        missing_frame.contains("no iframe matches selector: iframe#nosuch")
            && missing_frame.contains("top frame")
            && missing_frame.contains("iframes here: iframe#same, iframe#cross"),
        "message: {missing_frame}"
    );

    let missing_element = tool_error_text(&tool_call(
        &mut stream,
        491,
        "click_selector",
        serde_json::json!({"selector": "iframe#same >>> #nosuch"}),
    ));
    assert!(
        missing_element.contains("no element matches selector: #nosuch")
            && missing_element.contains("frame iframe#same")
            && missing_element.contains(&format!(
                "http://127.0.0.1:{}/child.html",
                parent_server.port
            )),
        "message: {missing_element}"
    );

    let hidden = tool_error_text(&tool_call(
        &mut stream,
        492,
        "type_into",
        serde_json::json!({"selector": "iframe#cross >>> #hidden", "text": "x"}),
    ));
    assert!(
        hidden.contains("could not focus selector")
            && hidden.contains("matched <input>, hidden")
            && hidden.contains("frame iframe#cross"),
        "message: {hidden}"
    );

    let not_iframe = tool_error_text(&tool_call(
        &mut stream,
        493,
        "type_into",
        serde_json::json!({"selector": "h1 >>> #name", "text": "x"}),
    ));
    assert!(
        not_iframe.contains("matches <h1>, not an iframe"),
        "message: {not_iframe}"
    );

    let top = tool_call(
        &mut stream,
        494,
        "type_into",
        serde_json::json!({"selector": "#top", "text": "top-level"}),
    );
    assert!(
        content_text(&top).contains("typed 9 char(s)"),
        "response: {top}"
    );
    wait_for_log(&log, "same:top=top-level");
}

#[test]
fn tools_list_includes_native_tools() {
    let mut env = TestEnv::new("nativelist");
    env.start_daemon();
    let mut stream = env.connect();
    let response = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 210, "method": "tools/list", "params": {}}),
    );
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for native in [
        "goto",
        "screenshot_quiet",
        "wait_for_js",
        "click_at",
        "click_selector",
        "dispatch_key",
    ] {
        assert!(names.contains(&native), "missing {native} in {names:?}");
    }
}

#[test]
fn include_snapshot_response_rewrites_returned_uids() {
    let mut env = TestEnv::new("includesnapshot");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let page = selected_page_id(&tool_call(
        &mut stream,
        90,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    ));
    let token = uid_token(&tool_call(
        &mut stream,
        91,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let click = tool_call(
        &mut stream,
        92,
        "click",
        serde_json::json!({"uid": token, "includeSnapshot": true}),
    );
    let text = content_text(&click);
    assert!(text.contains(&format!("clicked page={page} raw={page}_button")));
    assert!(text.contains(&format!("snapshot page={page} uid=u:")));
}

#[test]
fn session_close_closes_daemon_created_page() {
    let mut env = TestEnv::new("closeowned");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let page = selected_page_id(&tool_call(
        &mut stream,
        100,
        "new_page",
        serde_json::json!({"url": "https://owned.test/"}),
    ));
    drop(stream);

    env.close_session(&session);

    let probe = env.create_session();
    let mut probe_stream = env.connect();
    bind_stream(&mut probe_stream, &probe);
    let pages = tool_call(&mut probe_stream, 101, "list_pages", serde_json::json!({}));
    assert!(!page_ids(&pages).contains(&page), "pages: {pages}");
}

#[test]
fn list_sessions_and_daemon_status_cover_every_profile_without_profile() {
    let mut env = TestEnv::new("allprofiles");
    env.start_daemon();
    let session = env.create_session();

    let (ok, value, output) = env.run_json(&["session", "list-sessions"]);
    assert!(ok, "session list-sessions failed: {output}");
    let sessions = value["Sessions"].as_array().unwrap();
    assert!(
        sessions
            .iter()
            .any(|state| state["SessionId"] == session.as_str() && state["Profile"] == "default"),
        "sessions: {value}"
    );

    let (ok, value, output) = env.run_json(&["session", "list-sessions", "--profile", "default"]);
    assert!(ok, "session list-sessions failed: {output}");
    assert_eq!(value["Sessions"][0]["Profile"], "default", "{value}");

    let (ok, value, output) = env.run_json(&["daemon", "get-daemon-status"]);
    assert!(ok, "daemon get-daemon-status failed: {output}");
    let daemons = value["Daemons"].as_array().unwrap();
    assert_eq!(daemons.len(), 1, "{value}");
    assert_eq!(daemons[0]["Profile"], "default", "{value}");
    assert_eq!(daemons[0]["Daemon"], "ready", "{value}");

    let (ok, value, output) =
        env.run_json(&["daemon", "get-daemon-status", "--profile", "default"]);
    assert!(ok, "daemon get-daemon-status failed: {output}");
    assert_eq!(value["Daemon"], "ready", "{value}");

    let (ok, output) = env.run_cli(&["session", "create-session"]);
    assert!(!ok && output.contains("--profile"), "{output}");
}

#[test]
fn session_close_answers_while_another_session_holds_the_mcp_process() {
    let mut env = TestEnv::new_with_options(
        "closebusy",
        None,
        None,
        Some(30),
        None,
        Some("take_snapshot".to_string()),
        Some(4),
    );
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let page = selected_page_id(&tool_call(
        &mut stream,
        120,
        "new_page",
        serde_json::json!({"url": "https://closebusy.test/"}),
    ));
    drop(stream);

    let busy = env.create_session();
    let mut busy_stream = env.connect();
    bind_stream(&mut busy_stream, &busy);
    let snapshot = thread::spawn(move || {
        tool_call(
            &mut busy_stream,
            121,
            "take_snapshot",
            serde_json::json!({}),
        )
    });
    thread::sleep(Duration::from_millis(500));

    let started = Instant::now();
    let output = env
        .cli()
        .env("CHROME_DEVTOOLS_CONTROL_TIMEOUT_SECS", "2")
        .args([
            "session",
            "close-session",
            "--profile",
            "default",
            "--session-id",
            &session,
        ])
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "close-session failed after {elapsed:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(elapsed < Duration::from_secs(2), "elapsed: {elapsed:?}");

    snapshot.join().unwrap();
    let probe = env.create_session();
    let mut probe_stream = env.connect();
    bind_stream(&mut probe_stream, &probe);
    let pages = tool_call(&mut probe_stream, 122, "list_pages", serde_json::json!({}));
    assert!(!page_ids(&pages).contains(&page), "pages: {pages}");
}

#[test]
fn session_close_keeps_attached_page() {
    let mut env = TestEnv::new("closeattached");
    env.start_daemon();
    let session = env.create_session();
    let mut control = env.connect();
    let attached = control_roundtrip(
        &mut control,
        &format!("session_attach session={session} page=1"),
    );
    assert_eq!(attached, format!("session={session} page=1"));

    env.close_session(&session);

    let probe = env.create_session();
    let mut probe_stream = env.connect();
    bind_stream(&mut probe_stream, &probe);
    let pages = tool_call(&mut probe_stream, 110, "list_pages", serde_json::json!({}));
    assert!(page_ids(&pages).contains(&1), "pages: {pages}");
}

#[test]
fn session_expiry_closes_daemon_created_page() {
    let mut env = TestEnv::new_with_reaper("expireowned", Some(1), Some(50));
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let page = selected_page_id(&tool_call(
        &mut stream,
        120,
        "new_page",
        serde_json::json!({"url": "https://expire.test/"}),
    ));
    drop(stream);

    let started = Instant::now();
    loop {
        let sessions = env.session_ids();
        if !sessions.contains(&session) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "session did not expire: {sessions:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }

    let probe = env.create_session();
    let mut probe_stream = env.connect();
    bind_stream(&mut probe_stream, &probe);
    let pages = tool_call(&mut probe_stream, 121, "list_pages", serde_json::json!({}));
    assert!(!page_ids(&pages).contains(&page), "pages: {pages}");
}

#[test]
fn last_tab_is_kept_when_daemon_created_page_is_closed() {
    let mut env = TestEnv::new("lasttab");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    tool_call(&mut stream, 130, "take_snapshot", serde_json::json!({}));
    drop(stream);

    env.close_session(&session);

    let probe = env.create_session();
    let mut probe_stream = env.connect();
    bind_stream(&mut probe_stream, &probe);
    let pages = tool_call(&mut probe_stream, 131, "list_pages", serde_json::json!({}));
    assert_eq!(page_ids(&pages), vec![1]);
}

#[test]
fn daemon_status_reports_pages_and_queue() {
    let mut env = TestEnv::new("statuspages");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let page = selected_page_id(&tool_call(
        &mut stream,
        140,
        "new_page",
        serde_json::json!({"url": "https://status.test/"}),
    ));

    let status = env.daemon_status();
    assert_eq!(status["ActiveSessions"], 1, "status: {status}");
    assert_eq!(
        status["Pages"],
        serde_json::json!([page]),
        "status: {status}"
    );
    assert_eq!(status["McpRequestsInFlight"], 0, "status: {status}");
    assert!(status["MaxControlLatencyMs"].is_u64(), "status: {status}");
    assert!(status["MaxForwardLatencyMs"].is_u64(), "status: {status}");
    assert!(status["DiagnosticWindowSecs"].is_u64(), "status: {status}");
}

#[test]
fn a_slow_tool_does_not_hold_up_other_sessions() {
    let mut env = TestEnv::new("concurrent");
    env.extra_env.push((
        "FAKE_MCP_SLOW_TOOL".to_string(),
        "list_network_requests".to_string(),
    ));
    env.extra_env
        .push(("FAKE_MCP_SLOW_SECS".to_string(), "10".to_string()));
    env.start_daemon();
    let slow_session = env.create_session();
    let fast_session = env.create_session();
    let mut slow_stream = env.connect();
    bind_stream(&mut slow_stream, &slow_session);
    let mut fast_stream = env.connect();
    bind_stream(&mut fast_stream, &fast_session);
    // Give both sessions their pages before timing anything.
    tool_call(
        &mut slow_stream,
        1,
        "list_console_messages",
        serde_json::json!({}),
    );
    tool_call(
        &mut fast_stream,
        2,
        "list_console_messages",
        serde_json::json!({}),
    );

    let started = Instant::now();
    let slow = thread::spawn(move || {
        let response = tool_call(
            &mut slow_stream,
            3,
            "list_network_requests",
            serde_json::json!({}),
        );
        (response, started.elapsed())
    });
    thread::sleep(Duration::from_millis(300));
    let fast = tool_call(
        &mut fast_stream,
        4,
        "list_console_messages",
        serde_json::json!({}),
    );
    let fast_elapsed = started.elapsed();
    assert!(content_text(&fast).contains("ok page="), "fast: {fast}");
    assert!(
        fast_elapsed < Duration::from_secs(8),
        "the fast call waited for the slow one: {fast_elapsed:?}"
    );
    let (slow, slow_elapsed) = slow.join().unwrap();
    assert!(
        content_text(&slow).contains("slow done page="),
        "slow: {slow}"
    );
    assert!(
        slow_elapsed >= Duration::from_secs(10),
        "slow: {slow_elapsed:?}"
    );
}

fn session_target_id(env: &TestEnv, session: &str) -> String {
    let (ok, value, output) = env.run_json(&["session", "list-sessions", "--profile", "default"]);
    assert!(ok, "session list-sessions failed: {output}");
    value["Sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["SessionId"] == session)
        .and_then(|entry| entry["TargetId"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_new_session_tab_does_not_wait_for_whole_browser_tools() {
    let mut env = TestEnv::new("nativetab");
    env.extra_env
        .push(("FAKE_MCP_PAGE_LOOKUP".to_string(), "1".to_string()));
    env.extra_env
        .push(("FAKE_MCP_SLOW_TOOL".to_string(), "list_pages".to_string()));
    env.extra_env
        .push(("FAKE_MCP_SLOW_SECS".to_string(), "10".to_string()));
    env.start_daemon();
    let busy_session = env.create_session();
    let new_session = env.create_session();
    let mut busy_stream = env.connect();
    bind_stream(&mut busy_stream, &busy_session);
    let mut new_stream = env.connect();
    bind_stream(&mut new_stream, &new_session);

    // list_pages is a whole-browser tool and takes the tab turn, like new_page.
    let started = Instant::now();
    let busy =
        thread::spawn(move || tool_call(&mut busy_stream, 1, "list_pages", serde_json::json!({})));
    thread::sleep(Duration::from_millis(300));
    let response = tool_call(
        &mut new_stream,
        2,
        "dispatch_key",
        serde_json::json!({"key": "Enter"}),
    );
    let elapsed = started.elapsed();
    assert!(
        content_text(&response).contains("dispatched key Enter"),
        "response: {response}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "the new session waited for list_pages: {elapsed:?}"
    );
    assert!(
        session_target_id(&env, &new_session).starts_with("FAKENATIVE"),
        "the session tab was not opened over CDP"
    );
    busy.join().unwrap();

    let tools = json_roundtrip(
        &mut env.connect(),
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}),
    );
    assert!(
        !tools.to_string().contains("page_id_for_target"),
        "the internal tool is listed: {tools}"
    );
    let refused = tool_call(
        &mut new_stream,
        4,
        "page_id_for_target",
        serde_json::json!({"targetId": "FAKETARGET1"}),
    );
    assert_eq!(refused["result"]["isError"], true, "refused: {refused}");
    assert!(
        content_text(&refused).contains("used by the daemon itself"),
        "refused: {refused}"
    );
}

#[test]
fn a_session_tab_comes_from_new_page_without_the_lookup_tool() {
    let mut env = TestEnv::new("newpagetab");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let response = tool_call(
        &mut stream,
        1,
        "dispatch_key",
        serde_json::json!({"key": "Enter"}),
    );
    assert!(
        content_text(&response).contains("dispatched key Enter"),
        "response: {response}"
    );
    assert_eq!(session_target_id(&env, &session), "FAKETARGET2");
}

#[test]
fn a_tool_with_a_page_id_argument_runs_on_the_session_page() {
    let mut env = TestEnv::new("pagescope");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    let mut second_stream = env.connect();
    bind_stream(&mut second_stream, &second);
    // Each session opens its tab; the second one leaves MCP's selected page on its own tab.
    tool_call(&mut first_stream, 1, "take_snapshot", serde_json::json!({}));
    tool_call(
        &mut second_stream,
        2,
        "take_snapshot",
        serde_json::json!({}),
    );
    // mock_network is in no list of the daemon: the pageId in its tools/list schema is enough.
    let response = tool_call(&mut first_stream, 3, "mock_network", serde_json::json!({}));
    assert_eq!(content_text(&response), "ok page=2", "response: {response}");
}

#[test]
fn mcp_request_timeout_keeps_session_when_probe_succeeds() {
    let mut env = TestEnv::new_with_transient_mcp_timeout("mcpsurv", 1, 5, "take_snapshot", 2);
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let response = tool_call(&mut stream, 145, "take_snapshot", serde_json::json!({}));
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MCP request timed out"),
        "response: {response}"
    );

    let sessions = env.session_ids();
    assert!(sessions.contains(&session), "sessions: {sessions:?}");

    let eval = tool_call(
        &mut stream,
        146,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&eval).contains("ok page="));

    let status = env.wait_status_field_at_least("MaxForwardLatencyMs", 1000);
    assert_eq!(status["Respawns"], 0, "status: {status}");
}

#[test]
fn mcp_request_timeout_respawns_when_probe_fails() {
    let mut env = TestEnv::new_with_mcp_timeout("mcptimeout", 1, "take_snapshot");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let response = tool_call(&mut stream, 150, "take_snapshot", serde_json::json!({}));
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MCP request timed out"),
        "response: {response}"
    );

    let started = Instant::now();
    loop {
        let sessions = env.session_ids();
        if !sessions.contains(&session) {
            break;
        }
        if started.elapsed() > Duration::from_secs(20) {
            panic!("session stayed alive after respawn: {sessions:?}");
        }
        thread::sleep(Duration::from_millis(100));
    }

    let next_session = env.create_session();
    let mut next_stream = env.connect();
    bind_stream(&mut next_stream, &next_session);
    let eval = tool_call(
        &mut next_stream,
        151,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(
        eval.to_string().contains("ok page="),
        "response: {eval}\nstderr: {}",
        daemon_stderr(&env)
    );

    let status = env.daemon_status();
    assert_eq!(status["Respawns"], 1, "status: {status}");
}

#[test]
fn devtools_port_change_respawns_mcp_and_drops_sessions() {
    let mut env = TestEnv::new("devresp");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let new_port = env.replace_devtools();

    let response = tool_call(
        &mut stream,
        160,
        "list_console_messages",
        serde_json::json!({}),
    );
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!("unknown session: {session} (removed ")),
        "{message}"
    );
    assert!(message.contains("MCP respawn"), "{message}");

    let next_session = env.create_session();
    let mut next_stream = env.connect();
    bind_stream(&mut next_stream, &next_session);
    let eval = tool_call(
        &mut next_stream,
        161,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&eval).contains("ok page="));

    let status = env.daemon_status();
    assert_eq!(status["ChromePort"], new_port, "status: {status}");
    assert_eq!(status["Respawns"], 1, "status: {status}");
}

#[cfg(target_os = "linux")]
fn recycles(env: &TestEnv) -> usize {
    fs::read_to_string(
        env.home
            .join(".cache/chrome-devtools/daemons/default.health"),
    )
    .unwrap_or_default()
    .lines()
    .filter(|line| line.contains(" event=recycle "))
    .count()
}

#[cfg(target_os = "linux")]
fn wait_for_recycles(env: &TestEnv, expected: usize) {
    let started = Instant::now();
    while recycles(env) < expected {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "expected {expected} recycles, got {}; stderr: {}",
            recycles(env),
            daemon_stderr(env)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn grown_mcp_is_recycled_only_while_no_session_owns_a_tab() {
    let mut env = TestEnv::new_with_reaper("recycle", None, Some(50));
    env.extra_env.push((
        "CHROME_DEVTOOLS_MCP_RECYCLE_MB".to_string(),
        "1".to_string(),
    ));
    env.start_daemon();
    let session = env.create_session();
    wait_for_recycles(&env, recycles(&env) + 2);
    assert!(env.session_ids().contains(&session));

    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let pages = tool_call(&mut stream, 167, "list_pages", serde_json::json!({}));
    let listed = page_ids(&pages)[0];
    wait_for_recycles(&env, recycles(&env) + 2);
    for tool in ["select_page", "close_page"] {
        let refused = tool_call(
            &mut stream,
            168,
            tool,
            serde_json::json!({"pageId": listed}),
        );
        assert_eq!(refused["result"]["isError"], true, "{tool}: {refused}");
        assert!(
            content_text(&refused).contains("run list_pages"),
            "{tool}: {refused}"
        );
    }
    let first = tool_call(
        &mut stream,
        170,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&first).contains("ok page="), "{first}");
    let with_tab = recycles(&env);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(recycles(&env), with_tab, "recycled under a session's tab");
    let second = tool_call(
        &mut stream,
        171,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert_eq!(content_text(&second), content_text(&first));

    drop(stream);
    env.wait_session(&session, |state| state["Owned"] == false);
    env.close_session(&session);
    wait_for_recycles(&env, with_tab + 1);
    let status = env.daemon_status();
    assert_eq!(status["Respawns"], 0, "status: {status}");
}

#[test]
#[cfg(target_os = "linux")]
fn listed_page_ids_work_again_after_a_recycle_once_listed_anew() {
    // One sweep recycles MCP; the next is far enough away for the calls after it.
    let mut env = TestEnv::new_with_reaper("relist", None, Some(3000));
    env.extra_env.push((
        "CHROME_DEVTOOLS_MCP_RECYCLE_MB".to_string(),
        "1".to_string(),
    ));
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    wait_for_recycles(&env, 1);
    let select = |stream: &mut UnixStream, id| {
        tool_call(stream, id, "select_page", serde_json::json!({"pageId": 1}))
    };
    let refused = select(&mut stream, 180);
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    tool_call(&mut stream, 181, "list_pages", serde_json::json!({}));
    let selected = select(&mut stream, 182);
    assert_ne!(selected["result"]["isError"], true, "{selected}");
    assert_eq!(selected_page_id(&selected), 1, "{selected}");
}

#[test]
#[cfg(target_os = "linux")]
fn mcp_recycling_can_be_turned_off_and_keeps_a_small_mcp() {
    for (tag, limit) in [("norecycle", "0"), ("smallmcp", "100000")] {
        let mut env = TestEnv::new_with_reaper(tag, None, Some(50));
        env.extra_env.push((
            "CHROME_DEVTOOLS_MCP_RECYCLE_MB".to_string(),
            limit.to_string(),
        ));
        env.start_daemon();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(recycles(&env), 0, "limit {limit}: {}", daemon_stderr(&env));
    }
}

#[test]
fn respawn_closes_daemon_created_pages() {
    let mut env = TestEnv::new_with_persistent_mcp("orphan");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let created = selected_page_id(&tool_call(
        &mut stream,
        165,
        "new_page",
        serde_json::json!({"url": "https://orphan.test/"}),
    ));
    assert_eq!(created, 2);
    env.replace_devtools();

    let response = tool_call(
        &mut stream,
        166,
        "list_console_messages",
        serde_json::json!({}),
    );
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!("unknown session: {session} (removed ")),
        "{message}"
    );
    assert!(message.contains("MCP respawn"), "{message}");

    let next_session = env.create_session();
    let mut next_stream = env.connect();
    bind_stream(&mut next_stream, &next_session);
    let pages = tool_call(&mut next_stream, 167, "list_pages", serde_json::json!({}));
    assert_eq!(page_ids(&pages), vec![1]);
}

#[test]
#[cfg(target_os = "linux")]
fn a_started_daemon_runs_in_the_daemon_directory() {
    let env = TestEnv::new("daemoncwd");
    let caller_dir = env.home.join("caller");
    fs::create_dir_all(&caller_dir).unwrap();
    let output = env
        .cli()
        .args(["daemon", "start-daemon", "--profile", "default"])
        .current_dir(&caller_dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "start-daemon failed: {text}");
    let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    let pid = value["Pid"].as_u64().expect("Pid");
    let cwd = fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
    assert_eq!(
        cwd,
        env.home
            .join(".cache/chrome-devtools/daemons")
            .canonicalize()
            .unwrap()
    );
}

#[test]
fn stop_refused_while_sessions_active() {
    let mut env = TestEnv::new("stopguard");
    env.start_daemon();
    let session = env.create_session();

    let (ok, output) = env.run_cli(&["daemon", "stop-daemon", "--profile", "default"]);
    assert!(!ok, "stop should be refused: {output}");
    assert!(output.contains("active session(s)"), "output: {output}");

    let (ok, output) = env.run_cli(&["profile", "stop-profile", "--profile", "default"]);
    assert!(!ok, "profile stop should be refused: {output}");
    assert!(output.contains("is running"), "output: {output}");

    env.close_session(&session);
    let (ok, output) = env.run_cli(&["daemon", "stop-daemon", "--profile", "default"]);
    assert!(ok, "stop after close failed: {output}");
}

#[test]
fn status_reports_version_sessions_and_health() {
    let mut env = TestEnv::new("status");
    env.start_daemon();
    env.create_session();

    let status = env.daemon_status();
    assert_eq!(
        status["Version"],
        env!("CARGO_PKG_VERSION"),
        "status: {status}"
    );
    assert_eq!(status["Sessions"], 1, "status: {status}");
    assert_eq!(status["Chrome"], "ready", "status: {status}");

    let (ok, output) = env.run_cli(&["daemon", "stop-daemon", "--profile", "default", "--force"]);
    assert!(ok, "forced stop failed: {output}");
    let started = Instant::now();
    while env.socket_path().exists() && started.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(100));
    }

    let status = env.daemon_status();
    assert_eq!(status["Daemon"], "stopped", "status: {status}");
    assert!(
        status["LastEvent"].as_str().unwrap().contains("exit=ok"),
        "status: {status}"
    );
}

fn fake_chrome_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-chrome.sh")
}

fn write_wl_profile(env: &TestEnv, wayland_display: Option<&Path>) {
    let mut config =
        "[[profiles]]\nname = \"default\"\n\n[[profiles]]\nname = \"wl\"\n".to_string();
    if let Some(path) = wayland_display {
        config.push_str(&format!("wayland_display = \"{}\"\n", path.display()));
    }
    fs::write(env.home.join(".config/chrome-devtools/config.toml"), config).unwrap();
}

fn spawned_chrome_environ(env: &TestEnv) -> (Vec<String>, Vec<String>) {
    let dump = env.home.join("chrome.env");
    let mut child = env
        .cli()
        .args(["mcp", "forward-direct-requests", "--profile", "wl"])
        .env("CHROME", fake_chrome_path())
        .env("FAKE_CHROME_DUMP", &dump)
        .env("DISPLAY", ":0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !dump.exists() {
        if started.elapsed() >= Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("fake Chrome did not dump its environment within 10s");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let environ = fs::read_to_string(&dump)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let args = fs::read_to_string(env.home.join("chrome.env.args"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    (environ, args)
}

#[cfg(target_os = "linux")]
#[test]
fn chrome_runs_on_the_profile_wayland_display_without_x11_display() {
    let env = TestEnv::new("wayland-env");
    let socket = env.home.join("wayland-test");
    fs::write(&socket, "").unwrap();
    write_wl_profile(&env, Some(&socket));

    let (environ, args) = spawned_chrome_environ(&env);

    assert!(
        environ.contains(&format!("WAYLAND_DISPLAY={}", socket.display())),
        "environ: {environ:?}"
    );
    assert!(
        !environ.iter().any(|line| line.starts_with("DISPLAY=")),
        "environ: {environ:?}"
    );
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        assert!(
            environ.contains(&format!(
                "XDG_RUNTIME_DIR={}",
                runtime_dir.to_string_lossy()
            )),
            "environ: {environ:?}"
        );
    }
    assert!(
        args.contains(&"--ozone-platform=wayland".to_string()),
        "args: {args:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn chrome_keeps_the_caller_display_without_wayland_display() {
    let env = TestEnv::new("x11-env");
    write_wl_profile(&env, None);

    let (environ, args) = spawned_chrome_environ(&env);

    assert!(
        environ.contains(&"DISPLAY=:0".to_string()),
        "environ: {environ:?}"
    );
    assert!(
        !args.iter().any(|arg| arg.starts_with("--ozone-platform")),
        "args: {args:?}"
    );
}

#[test]
fn start_daemon_fails_before_spawning_when_wayland_display_is_missing() {
    let env = TestEnv::new("wayland-missing");
    let socket = env.home.join("missing/wayland-1");
    write_wl_profile(&env, Some(&socket));

    let (ok, output) = env.run_cli(&["daemon", "start-daemon", "--profile", "wl"]);

    assert!(!ok, "output: {output}");
    assert!(
        output.contains(&format!(
            "wayland_display {} of profile wl does not exist",
            socket.display()
        )),
        "output: {output}"
    );
    assert!(
        output.contains("sellaite-chrome-desktop"),
        "output: {output}"
    );
    assert!(
        !env.home
            .join(".cache/chrome-devtools/daemons/wl.sock")
            .exists()
    );
}

fn fake_chrome_server_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-chrome-server.sh")
}

fn fake_sellaite_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-sellaite.sh")
}

/// Serves fake DevTools on the port of every fake Chrome launch, until the test closes it.
struct ChromeLaunches {
    dump: PathBuf,
    stop: Arc<AtomicBool>,
    served: Arc<Mutex<HashMap<u16, (String, FakeDevTools)>>>,
    handle: Option<JoinHandle<()>>,
}

impl ChromeLaunches {
    fn watch(dump: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let served: Arc<Mutex<HashMap<u16, (String, FakeDevTools)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stop_for_thread = Arc::clone(&stop);
        let served_for_thread = Arc::clone(&served);
        let args_path = PathBuf::from(format!("{}.args", dump.display()));
        let pid_path = PathBuf::from(format!("{}.pid", dump.display()));
        let handle = thread::spawn(move || {
            let mut seen = Vec::new();
            while !stop_for_thread.load(Ordering::SeqCst) {
                let port = fs::read_to_string(&args_path).ok().and_then(|args| {
                    args.lines().find_map(|line| {
                        line.strip_prefix("--remote-debugging-port=")?
                            .parse::<u16>()
                            .ok()
                    })
                });
                // Like Chrome, a fake Chrome's DevTools port closes when it exits.
                served_for_thread.lock().unwrap().retain(|_, (pid, _)| {
                    Path::new(&format!("/proc/{pid}/cmdline")).exists()
                        && fs::read(format!("/proc/{pid}/cmdline"))
                            .is_ok_and(|cmdline| !cmdline.is_empty())
                });
                if let Some(port) = port.filter(|port| !seen.contains(port)) {
                    let pid = fs::read_to_string(&pid_path)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let started = Instant::now();
                    loop {
                        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
                            served_for_thread
                                .lock()
                                .unwrap()
                                .insert(port, (pid, spawn_fake_devtools_on(listener)));
                            break;
                        }
                        if started.elapsed() >= Duration::from_secs(5) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    seen.push(port);
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            dump,
            stop,
            served,
            handle: Some(handle),
        }
    }

    fn launches(&self) -> usize {
        fs::read_to_string(format!("{}.launches", self.dump.display()))
            .map(|content| content.lines().count())
            .unwrap_or(0)
    }

    fn environ(&self) -> Vec<String> {
        fs::read_to_string(&self.dump)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn args(&self) -> Vec<String> {
        fs::read_to_string(format!("{}.args", self.dump.display()))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Simulates the user closing the Chrome window: Chrome exits and its port stops answering.
    fn close_latest(&self) {
        let pid = fs::read_to_string(format!("{}.pid", self.dump.display())).unwrap();
        let _ = Command::new("kill").arg(pid.trim()).status();
        let started = Instant::now();
        while self
            .served
            .lock()
            .unwrap()
            .values()
            .any(|(served, _)| served == pid.trim())
        {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "fake Chrome {pid} kept running"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ChromeLaunches {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.served.lock().unwrap().clear();
    }
}

/// A test environment with no Chrome running, the mock Chrome and the mock sellaite.
fn sellaite_env(tag: &str) -> (TestEnv, ChromeLaunches, PathBuf) {
    let mut env = TestEnv::new(tag);
    env.devtools.clear();
    let _ = fs::remove_file(env.home.join(".cache/chrome-devtools/daemons/default.port"));
    let dump = env.home.join("chrome.env");
    let root = env.home.join("sellaite");
    env.extra_env = vec![
        (
            "CHROME".to_string(),
            fake_chrome_server_path().display().to_string(),
        ),
        ("FAKE_CHROME_DUMP".to_string(), dump.display().to_string()),
        (
            "CHROME_DEVTOOLS_SELLAITE_COMMAND".to_string(),
            fake_sellaite_path().display().to_string(),
        ),
        ("FAKE_SELLAITE_ROOT".to_string(), root.display().to_string()),
        (
            "CHROME_DEVTOOLS_CHROME_EXTRA_ARGS".to_string(),
            "--fake-extra-flag".to_string(),
        ),
        ("DISPLAY".to_string(), ":0".to_string()),
    ];
    let launches = ChromeLaunches::watch(dump);
    (env, launches, root)
}

fn profile_status(env: &TestEnv) -> serde_json::Value {
    let (ok, value, output) =
        env.run_json(&["profile", "get-profile-status", "--profile", "default"]);
    assert!(ok, "get-profile-status failed: {output}");
    value
}

fn sellaite_runtime_file(env: &TestEnv) -> PathBuf {
    env.home
        .join(".cache/chrome-devtools/daemons/default.sellaite.json")
}

fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn assert_runs_in_sellaite(launches: &ChromeLaunches, root: &Path) -> String {
    let desktop_id = read_lines(&root.join("started")).last().cloned().unwrap();
    let socket = root.join(format!("sel.{desktop_id}/wayland-1"));
    let environ = launches.environ();
    assert!(
        environ.contains(&format!("WAYLAND_DISPLAY={}", socket.display())),
        "environ: {environ:?}"
    );
    assert!(
        !environ.iter().any(|line| line.starts_with("DISPLAY=")),
        "environ: {environ:?}"
    );
    let args = launches.args();
    let extra = args.iter().position(|arg| arg == "--fake-extra-flag");
    let ozone = args
        .iter()
        .position(|arg| arg == "--ozone-platform=wayland");
    assert!(
        extra.is_some() && ozone.is_some() && extra < ozone,
        "args: {args:?}"
    );
    desktop_id
}

fn wait_path_gone(path: &Path) {
    let started = Instant::now();
    while path.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{} still exists",
            path.display()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn chrome_runs_in_an_on_demand_sellaite_desktop_by_default() {
    let (mut env, launches, root) = sellaite_env("sel-default");
    env.start_daemon();

    let desktop_id = assert_runs_in_sellaite(&launches, &root);
    let args = read_lines(&root.join("args"));
    assert_eq!(args, vec!["mcp serve-mcp".to_string()]);
    let requests = fs::read_to_string(root.join("requests")).unwrap();
    assert!(
        requests.contains(r#""arguments":{"width":1920,"height":1080,"xwayland":false}"#),
        "requests: {requests}"
    );
    assert!(sellaite_runtime_file(&env).exists());

    let status = profile_status(&env);
    assert_eq!(status["Status"], "ready", "status: {status}");
    assert_eq!(status["Display"], "sellaite", "status: {status}");
    assert_eq!(status["SellaiteDesktopId"], desktop_id, "status: {status}");
    assert_eq!(
        status["WaylandDisplay"],
        root.join(format!("sel.{desktop_id}/wayland-1"))
            .display()
            .to_string(),
        "status: {status}"
    );

    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let eval = tool_call(
        &mut stream,
        900,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&eval).contains("ok page="), "{eval}");
    drop(stream);

    let (ok, output) = env.run_cli(&["profile", "stop-profile", "--profile", "default", "--force"]);
    assert!(ok, "stop-profile failed: {output}");
    wait_path_gone(&root.join(format!("sel.{desktop_id}")));
    wait_path_gone(&sellaite_runtime_file(&env));
    assert_eq!(read_lines(&root.join("torn-down")), vec![desktop_id]);
    let status = profile_status(&env);
    assert_eq!(
        status["Display"],
        serde_json::Value::Null,
        "status: {status}"
    );
    assert_eq!(status["SellaiteDesktopId"], serde_json::Value::Null);
}

#[cfg(target_os = "linux")]
#[test]
fn host_display_chrome_is_reused_and_sellaite_comes_back_after_it_closes() {
    let (mut env, launches, root) = sellaite_env("sel-host");
    let (ok, value, output) = env.run_json(&[
        "profile",
        "start-profile",
        "--profile",
        "default",
        "--display",
        "host",
    ]);
    assert!(ok, "start-profile failed: {output}");
    assert_eq!(value["Display"], "host", "{value}");
    assert_eq!(value["Started"], true, "{value}");
    assert_eq!(value["SellaiteDesktopId"], serde_json::Value::Null);
    let environ = launches.environ();
    assert!(environ.contains(&"DISPLAY=:0".to_string()), "{environ:?}");
    assert!(
        !environ
            .iter()
            .any(|line| line.starts_with("WAYLAND_DISPLAY=")
                && line.contains(&root.display().to_string())),
        "{environ:?}"
    );
    assert!(
        !launches
            .args()
            .iter()
            .any(|arg| arg.starts_with("--ozone-platform")),
        "{:?}",
        launches.args()
    );
    assert!(!root.join("args").exists(), "sellaite must not run");

    // The same request reuses the host Chrome.
    let (ok, value, output) = env.run_json(&[
        "profile",
        "start-profile",
        "--profile",
        "default",
        "--display",
        "host",
    ]);
    assert!(ok, "start-profile failed: {output}");
    assert_eq!(value["Reused"], true, "{value}");

    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let eval = tool_call(
        &mut stream,
        910,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&eval).contains("ok page="), "{eval}");
    drop(stream);
    env.close_session(&session);
    assert_eq!(launches.launches(), 1);
    assert_eq!(profile_status(&env)["Display"], "host");

    // The user closes the host window; the next command brings Chrome back in sellaite.
    launches.close_latest();
    let session = env.create_session();
    assert_eq!(launches.launches(), 2);
    assert_runs_in_sellaite(&launches, &root);
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let eval = tool_call(
        &mut stream,
        911,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&eval).contains("ok page="), "{eval}");
    drop(stream);
    assert_eq!(profile_status(&env)["Display"], "sellaite");

    // Once more through new-tab, which also heals a daemon whose Chrome is gone.
    env.close_session(&session);
    launches.close_latest();
    let (ok, output) = env.run_cli(&["profile", "new-tab", "--profile", "default"]);
    assert!(ok, "new-tab failed: {output}");
    assert_eq!(launches.launches(), 3);
    assert_eq!(profile_status(&env)["Display"], "sellaite");
}

#[cfg(target_os = "linux")]
#[test]
fn start_profile_switches_an_idle_sellaite_chrome_to_the_host_display() {
    let (env, launches, root) = sellaite_env("sel-switch-idle");
    let (ok, value, output) = env.run_json(&["profile", "start-profile", "--profile", "default"]);
    assert!(ok, "start-profile failed: {output}");
    assert_eq!(value["Display"], "sellaite", "{value}");
    let desktop_id = assert_runs_in_sellaite(&launches, &root);

    let (ok, value, output) = env.run_json(&[
        "profile",
        "start-profile",
        "--profile",
        "default",
        "--display",
        "host",
    ]);
    assert!(ok, "switch failed: {output}");
    assert_eq!(value["Display"], "host", "{value}");
    assert_eq!(value["Switched"], true, "{value}");
    assert_eq!(value["SwitchedFrom"], "sellaite", "{value}");
    assert_eq!(value["DaemonRestarted"], false, "{value}");
    assert_eq!(
        read_lines(&root.join("torn-down")),
        vec![desktop_id.clone()]
    );
    assert!(!root.join(format!("sel.{desktop_id}")).exists());
    assert!(!sellaite_runtime_file(&env).exists());
    assert_eq!(launches.launches(), 2);

    let (ok, output) = env.run_cli(&["profile", "stop-profile", "--profile", "default"]);
    assert!(ok, "stop-profile failed: {output}");
}

#[cfg(target_os = "linux")]
#[test]
fn start_profile_refuses_to_switch_under_sessions_without_force() {
    let (mut env, launches, root) = sellaite_env("sel-switch-busy");
    env.start_daemon();
    let desktop_id = assert_runs_in_sellaite(&launches, &root);
    let session = env.create_session();

    let (ok, output) = env.run_cli(&[
        "profile",
        "start-profile",
        "--profile",
        "default",
        "--display",
        "host",
    ]);
    assert!(!ok, "switch should be refused: {output}");
    assert!(output.contains("active session(s)"), "{output}");
    assert!(output.contains("runs on the sellaite display"), "{output}");
    assert_eq!(profile_status(&env)["Display"], "sellaite");
    assert_eq!(env.session_ids(), vec![session]);

    let (ok, value, output) = env.run_json(&[
        "profile",
        "start-profile",
        "--profile",
        "default",
        "--display",
        "host",
        "--force",
    ]);
    assert!(ok, "forced switch failed: {output}");
    assert_eq!(value["Display"], "host", "{value}");
    assert_eq!(value["DaemonRestarted"], true, "{value}");
    assert_eq!(read_lines(&root.join("torn-down")), vec![desktop_id]);
    assert!(env.session_ids().is_empty());
    let status = env.daemon_status();
    assert_eq!(status["Chrome"], "ready", "{status}");
    let next = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &next);
    let eval = tool_call(
        &mut stream,
        920,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(content_text(&eval).contains("ok page="), "{eval}");
    assert_eq!(launches.launches(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn failing_sellaite_desktop_fails_fast_without_the_host_display() {
    let (mut env, launches, root) = sellaite_env("sel-fail");
    env.extra_env
        .push(("FAKE_SELLAITE_FAIL".to_string(), "1".to_string()));

    let started = Instant::now();
    let (ok, output) = env.run_cli(&["profile", "start-profile", "--profile", "default"]);
    assert!(!ok, "start-profile should fail: {output}");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "took {:?}",
        started.elapsed()
    );
    assert!(output.contains("fake sway failed to start"), "{output}");
    assert!(
        output.contains("sellaite Chrome supervisor exited"),
        "{output}"
    );
    assert_eq!(launches.launches(), 0, "Chrome must not start");
    assert!(read_lines(&root.join("torn-down")).len() == 1);
    assert!(!sellaite_runtime_file(&env).exists());

    // Display sellaite never falls back to the host display when sellaite is missing.
    env.extra_env
        .retain(|(key, _)| key != "CHROME_DEVTOOLS_SELLAITE_COMMAND");
    env.extra_env.push((
        "CHROME_DEVTOOLS_SELLAITE_COMMAND".to_string(),
        String::new(),
    ));
    let (ok, output) = env.run_cli(&[
        "profile",
        "start-profile",
        "--profile",
        "default",
        "--display",
        "sellaite",
    ]);
    assert!(!ok, "start-profile should fail: {output}");
    assert!(output.contains("needs the sellaite command"), "{output}");
    assert_eq!(launches.launches(), 0, "Chrome must not start");
}

#[cfg(target_os = "linux")]
#[test]
fn failing_sellaite_desktop_fails_session_create_fast() {
    let (mut env, launches, _root) = sellaite_env("sel-fail-daemon");
    env.extra_env
        .push(("FAKE_SELLAITE_FAIL".to_string(), "1".to_string()));

    let started = Instant::now();
    let (ok, output) = env.run_cli(&["session", "create-session", "--profile", "default"]);
    assert!(!ok, "create-session should fail: {output}");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "took {:?}",
        started.elapsed()
    );
    assert!(output.contains("the daemon exited"), "{output}");
    assert!(output.contains("fake sway failed to start"), "{output}");
    assert_eq!(launches.launches(), 0, "Chrome must not start");
}

#[cfg(target_os = "linux")]
#[test]
fn configured_wayland_display_wins_over_on_demand_sellaite() {
    let (mut env, launches, root) = sellaite_env("sel-configured");
    // CHROME_DEVTOOLS_DISPLAY does not move a profile off its configured socket.
    env.extra_env
        .push(("CHROME_DEVTOOLS_DISPLAY".to_string(), "host".to_string()));
    let socket = env.home.join("wayland-static");
    fs::write(&socket, "").unwrap();
    fs::write(
        env.home.join(".config/chrome-devtools/config.toml"),
        format!(
            "[[profiles]]\nname = \"default\"\nwayland_display = \"{}\"\n",
            socket.display()
        ),
    )
    .unwrap();
    env.start_daemon();

    let environ = launches.environ();
    assert!(
        environ.contains(&format!("WAYLAND_DISPLAY={}", socket.display())),
        "{environ:?}"
    );
    assert!(!environ.iter().any(|line| line.starts_with("DISPLAY=")));
    assert!(
        launches
            .args()
            .contains(&"--ozone-platform=wayland".to_string())
    );
    assert!(!root.join("args").exists(), "sellaite must not run");
    let status = profile_status(&env);
    assert_eq!(status["Display"], "sellaite", "{status}");
    assert_eq!(status["SellaiteDesktopId"], serde_json::Value::Null);
    assert_eq!(status["WaylandDisplay"], socket.display().to_string());
    let (ok, output) = env.run_cli(&["profile", "stop-profile", "--profile", "default", "--force"]);
    assert!(ok, "{output}");
}

fn write_disabled_tools_config(env: &TestEnv, disabled_tools: &str) {
    fs::write(
        env.home.join(".config/chrome-devtools/config.toml"),
        format!("[[profiles]]\nname = \"default\"\ndisabled_tools = {disabled_tools:?}\n"),
    )
    .unwrap();
}

fn listed_tool_names(response: &serde_json::Value) -> Vec<String> {
    response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect()
}

fn daemon_status_json(env: &TestEnv) -> serde_json::Value {
    let (ok, value, output) =
        env.run_json(&["daemon", "get-daemon-status", "--profile", "default"]);
    assert!(ok, "get-daemon-status failed: {output}");
    value
}

#[test]
fn take_screenshot_is_disabled_by_default_and_points_to_screenshot_quiet() {
    let mut env = TestEnv::new("disabled-default");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let response = tool_call(&mut stream, 7, "take_screenshot", serde_json::json!({}));
    assert_eq!(response["id"], 7);
    assert_eq!(response["result"]["isError"], true, "response: {response}");
    let text = content_text(&response);
    assert!(text.contains("tool take_screenshot is disabled"), "{text}");
    assert!(text.contains("from default"), "{text}");
    assert!(text.contains("Use screenshot_quiet {filePath"), "{text}");

    // The fake MCP has no take_screenshot, so the default entry matches nothing it lists.
    let list = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 8, "method": "tools/list", "params": {}}),
    );
    let names = listed_tool_names(&list);
    assert!(names.contains(&"screenshot_quiet".to_string()), "{names:?}");
    assert!(!names.contains(&"take_screenshot".to_string()), "{names:?}");
    let stderr = daemon_stderr(&env);
    assert!(
        stderr.contains("disabled_tool_call tool=take_screenshot"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "warning: disabled_tools entries match no tool: take_screenshot,lighthouse_audit,take_heapsnapshot,performance_*,screencast_*,wait_for,resize_page,open_devtools,reveal_in_devtools"
        ),
        "{stderr}"
    );

    let status = daemon_status_json(&env);
    assert_eq!(
        status["DisabledTools"],
        serde_json::json!([
            "take_screenshot",
            "lighthouse_audit",
            "take_heapsnapshot",
            "performance_*",
            "screencast_*",
            "wait_for",
            "resize_page",
            "open_devtools",
            "reveal_in_devtools"
        ])
    );
    assert_eq!(status["DisabledToolsSource"], "default");
}

#[test]
fn configured_disabled_tools_hide_mcp_and_native_tools_by_name_and_prefix() {
    let mut env = TestEnv::new("disabled-config");
    write_disabled_tools_config(&env, "take_snap*, goto fill_form,no_such_tool");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let list = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    );
    let names = listed_tool_names(&list);
    for hidden in ["take_snapshot", "goto", "fill_form"] {
        assert!(
            !names.contains(&hidden.to_string()),
            "{hidden} in {names:?}"
        );
    }
    for kept in [
        "click",
        "evaluate_script",
        "screenshot_quiet",
        "wait_for_js",
    ] {
        assert!(
            names.contains(&kept.to_string()),
            "{kept} missing from {names:?}"
        );
    }

    for (id, tool) in [(2, "take_snapshot"), (3, "goto"), (4, "fill_form")] {
        let response = tool_call(
            &mut stream,
            id,
            tool,
            serde_json::json!({"url": "about:blank"}),
        );
        assert_eq!(response["result"]["isError"], true, "response: {response}");
        assert!(
            content_text(&response).contains(&format!("tool {tool} is disabled")),
            "response: {response}"
        );
        assert!(content_text(&response).contains("from config"));
    }
    // goto is disabled, so navigate_page names no replacement; it is not disabled itself.
    let fine = tool_call(
        &mut stream,
        5,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert!(
        content_text(&fine).starts_with("ok page="),
        "response: {fine}"
    );

    let stderr = daemon_stderr(&env);
    assert!(
        stderr.contains("warning: disabled_tools entries match no tool: no_such_tool"),
        "{stderr}"
    );
    let status = daemon_status_json(&env);
    assert_eq!(
        status["DisabledTools"],
        serde_json::json!(["take_snap*", "goto", "fill_form", "no_such_tool"])
    );
    assert_eq!(status["DisabledToolsSource"], "config");
}

#[test]
fn disabling_the_tools_the_daemon_uses_itself_keeps_session_pages_working() {
    let mut env = TestEnv::new("disabled-internal");
    write_disabled_tools_config(&env, "new_page,evaluate_script,close_page,select_page");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    // A page-scoped call makes the daemon open the session page with its own new_page.
    let snapshot = tool_call(&mut stream, 1, "take_snapshot", serde_json::json!({}));
    assert!(
        content_text(&snapshot).contains("snapshot page="),
        "response: {snapshot}"
    );
    let refused = tool_call(
        &mut stream,
        2,
        "new_page",
        serde_json::json!({"url": "about:blank"}),
    );
    assert_eq!(refused["result"]["isError"], true, "response: {refused}");
    drop(stream);

    let (ok, output) = env.run_cli(&[
        "session",
        "close-session",
        "--profile",
        "default",
        "--session-id",
        &session,
    ]);
    assert!(ok, "close-session failed: {output}");
}

#[test]
fn star_disables_every_tool_and_empty_env_disables_none() {
    let mut env = TestEnv::new("disabled-star");
    write_disabled_tools_config(&env, "*");
    env.start_daemon();
    let mut stream = env.connect();
    let list = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    );
    assert_eq!(listed_tool_names(&list), Vec::<String>::new());
    // A disabled tool is refused before the session bind check.
    let response = tool_call(&mut stream, 2, "click", serde_json::json!({}));
    assert!(
        content_text(&response).contains("tool click is disabled"),
        "response: {response}"
    );
    drop(stream);
    drop(env);

    let mut env = TestEnv::new("disabled-empty-env");
    write_disabled_tools_config(&env, "*");
    env.extra_env = vec![("CHROME_DEVTOOLS_DISABLED_TOOLS".to_string(), String::new())];
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let response = tool_call(&mut stream, 3, "take_screenshot", serde_json::json!({}));
    assert!(
        content_text(&response).starts_with("ok page="),
        "response: {response}"
    );
    let status = daemon_status_json(&env);
    assert_eq!(status["DisabledTools"], serde_json::json!([]));
    assert_eq!(status["DisabledToolsSource"], "env");
}

#[test]
fn run_batch_reports_a_disabled_tool_as_a_step_error() {
    let mut env = TestEnv::new("disabled-batch");
    env.start_daemon();
    let session = env.create_session();
    let output = env
        .cli()
        .args([
            "mcp",
            "run-batch",
            "--profile",
            "default",
            "--session-id",
            &session,
            "--fail-fast",
            "--steps",
            r#"[{"Type":"tool","Name":"take_screenshot","Args":{"filePath":"/tmp/x.png"}},{"Type":"tool","Name":"take_snapshot"}]"#,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(254));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    let steps = parsed["Steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1, "{stdout}");
    assert_eq!(steps[0]["Result"]["isError"], true);
    assert!(
        steps[0]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Use screenshot_quiet"),
        "{stdout}"
    );
}

#[test]
fn invalid_disabled_tools_config_is_rejected() {
    let env = TestEnv::new("disabled-invalid");
    write_disabled_tools_config(&env, "take_*shot");
    let (ok, output) = env.run_cli(&["profile", "list-profiles"]);
    assert!(!ok, "list-profiles accepted the config: {output}");
    assert!(output.contains("invalid disabled_tools entry"), "{output}");
}

#[test]
fn evaluate_script_runs_on_the_daemon_and_uid_args_still_reach_mcp() {
    let mut env = TestEnv::new("nativeeval");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    // The fake CDP answers the page-side JSON.stringify wrapper with the string "false"; the fake
    // MCP would answer "evaluated page=...".
    let eval = tool_call(
        &mut stream,
        700,
        "evaluate_script",
        serde_json::json!({"function": "() => false", "waitForStableDom": false}),
    );
    assert_eq!(
        content_text(&eval),
        "Script ran on page and returned:\n```json\nfalse\n```",
        "{eval}"
    );

    let missing = tool_error_text(&tool_call(
        &mut stream,
        701,
        "evaluate_script",
        serde_json::json!({}),
    ));
    assert!(
        missing.contains("Specify exactly one of function or sourcePath."),
        "{missing}"
    );

    let reload = tool_error_text(&tool_call(
        &mut stream,
        702,
        "navigate_page",
        serde_json::json!({"type": "reload", "handleBeforeUnload": "dismiss"}),
    ));
    assert!(reload.contains("handleBeforeUnload"), "{reload}");

    let list = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 703, "method": "tools/list", "params": {}}),
    );
    let tools = list["result"]["tools"].as_array().unwrap();
    let evaluate: Vec<_> = tools
        .iter()
        .filter(|tool| tool["name"] == "evaluate_script")
        .collect();
    assert_eq!(evaluate.len(), 1, "{list}");
    assert!(
        evaluate[0]["description"]
            .as_str()
            .unwrap()
            .starts_with("Daemon-native"),
        "{list}"
    );
    assert!(!daemon_stderr(&env).contains("evaluated page="));
}

#[test]
fn upload_file_fallback_rejects_paths_outside_allowed_roots_and_socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mut env = TestEnv::new_with_upload_file_fallback("uploadsec");
    env.start_daemon();

    let daemon_dir_mode = fs::symlink_metadata(env.home.join(".cache/chrome-devtools/daemons"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(daemon_dir_mode, 0o700);
    let socket_mode = fs::symlink_metadata(env.socket_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(socket_mode, 0o600);

    let session = env.create_session();
    let outside_link = env.home.join("hosts-link.txt");
    std::os::unix::fs::symlink("/etc/hosts", &outside_link).unwrap();
    let subdir = env.home.join("upload-dir");
    fs::create_dir_all(&subdir).unwrap();

    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let token = uid_token(&tool_call(
        &mut stream,
        90,
        "take_snapshot",
        serde_json::json!({}),
    ));

    for (id, bad_path) in [
        (91, "/etc/hosts".to_string()),
        (92, "relative/file.png".to_string()),
        (93, subdir.to_str().unwrap().to_string()),
        (94, outside_link.to_str().unwrap().to_string()),
    ] {
        let upload = tool_call(
            &mut stream,
            id,
            "upload_file",
            serde_json::json!({"uid": token, "filePath": bad_path}),
        );
        assert_eq!(
            upload["result"]["isError"],
            serde_json::json!(true),
            "expected error for {bad_path}: {upload}"
        );
    }
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "DOM.setFileInputFiles must not be invoked for disallowed paths: {:?}",
        env.devtools[0].file_input_calls()
    );
}

#[test]
fn hung_page_tool_with_live_probe_recovers_without_deadlocking_other_sessions() {
    let mut env = TestEnv::new("asyncdeadlock");
    env.mcp_request_timeout_secs = Some(1);
    env.mcp_probe_timeout_secs = Some(1);
    env.extra_env
        .push(("FAKE_MCP_ASYNC_HANG_TOOL".to_string(), "click".to_string()));
    env.extra_env.push((
        "CHROME_DEVTOOLS_MCP_ABANDONED_TIMEOUT_SECS".to_string(),
        "1".to_string(),
    ));
    env.extra_env.push((
        "CHROME_DEVTOOLS_MCP_GATE_TIMEOUT_SECS".to_string(),
        "2".to_string(),
    ));
    env.start_daemon();

    let s1 = env.create_session();
    let s2 = env.create_session();
    let s3 = env.create_session();

    let mut stream1 = env.connect();
    bind_stream(&mut stream1, &s1);
    let token = uid_token(&tool_call(
        &mut stream1,
        1,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let timed_out = tool_call(&mut stream1, 2, "click", serde_json::json!({"uid": token}));
    assert!(
        timed_out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MCP request timed out"),
        "expected timeout: {timed_out}"
    );

    let mut stream2 = env.connect();
    bind_stream(&mut stream2, &s2);
    let mut stream3 = env.connect();
    bind_stream(&mut stream3, &s3);

    let started = Instant::now();
    let ctx_thread =
        thread::spawn(move || tool_call(&mut stream2, 10, "list_pages", serde_json::json!({})));
    let page_thread =
        thread::spawn(move || tool_call(&mut stream3, 11, "take_snapshot", serde_json::json!({})));

    let _ctx_res = ctx_thread.join().unwrap();
    let _page_res = page_thread.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "queued calls took too long: {:?}",
        started.elapsed()
    );

    env.wait_status_field_at_least("Respawns", 1);

    let recovered = env.create_session();
    let mut recovered_stream = env.connect();
    bind_stream(&mut recovered_stream, &recovered);
    let pages = tool_call(
        &mut recovered_stream,
        20,
        "list_pages",
        serde_json::json!({}),
    );
    assert!(
        pages.get("result").is_some(),
        "recovered list_pages: {pages}"
    );
}

#[test]
fn non_snapshot_tool_with_uid_query_preserves_snapshot_epoch_and_url() {
    let mut env = TestEnv::new("uidquery");
    env.extra_env.push((
        "FAKE_MCP_SNAPSHOT_EXTRA".to_string(),
        "url=\"https://example.test/?uid=2_button&tab=1\"".to_string(),
    ));
    env.extra_env.push((
        "FAKE_MCP_NETWORK_BODY".to_string(),
        "GET https://example.test/api?uid=999&uid=2_button 200\nuid=2_button logged".to_string(),
    ));
    env.start_daemon();

    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let snap = tool_call(&mut stream, 1, "take_snapshot", serde_json::json!({}));
    let snap_text = content_text(&snap);
    assert!(
        snap_text.contains("url=\"https://example.test/?uid=2_button&tab=1\""),
        "snapshot URL must not be rewritten: {snap_text}"
    );
    let token = uid_token(&snap);

    let net = tool_call(
        &mut stream,
        2,
        "list_network_requests",
        serde_json::json!({}),
    );
    assert_eq!(
        content_text(&net),
        "GET https://example.test/api?uid=999&uid=2_button 200\nuid=2_button logged"
    );

    let click = tool_call(&mut stream, 3, "click", serde_json::json!({"uid": token}));
    assert!(
        content_text(&click).contains("clicked page=2"),
        "expected original snapshot token to stay valid: {click}"
    );
}

#[test]
fn select_page_is_error_does_not_rebind_session() {
    let mut env = TestEnv::new("selecterr");
    env.start_daemon();

    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let snap = tool_call(&mut stream, 1, "take_snapshot", serde_json::json!({}));
    let token = uid_token(&snap);
    let before = env.wait_session(&session, |state| state["Page"] == 2);
    assert_eq!(before["Page"], 2);
    assert_eq!(before["TargetId"], "FAKETARGET2");

    let failed_select = tool_call(
        &mut stream,
        2,
        "select_page",
        serde_json::json!({"pageId": 999}),
    );
    assert_eq!(failed_select["result"]["isError"], serde_json::json!(true));

    let after = env.wait_session(&session, |state| state["Page"] == 2);
    assert_eq!(after["Page"], 2);
    assert_eq!(after["TargetId"], "FAKETARGET2");

    let click = tool_call(&mut stream, 3, "click", serde_json::json!({"uid": token}));
    assert!(
        content_text(&click).contains("clicked page=2"),
        "click after failed select_page: {click}"
    );
}

#[test]
fn fake_devtools_exercises_dialog_watcher_and_six_native_tools_without_chrome() {
    let mut env = TestEnv::new("native6_dialog");
    env.start_daemon();
    let session = env.create_session();

    // 1. navigate_page (url + initScript, second url, back, forward, reload).
    let (ok, batch, out) = env.run_json(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        &session,
        "--steps",
        r#"[{"Type":"tool","Name":"navigate_page","Label":"nav1","Args":{"url":"https://one.test/","initScript":"window.__boot = 1;"}},{"Type":"tool","Name":"navigate_page","Label":"nav2","Args":{"url":"https://two.test/"}},{"Type":"tool","Name":"navigate_page","Label":"back","Args":{"type":"back"}},{"Type":"tool","Name":"navigate_page","Label":"fwd","Args":{"type":"forward"}},{"Type":"tool","Name":"navigate_page","Label":"reload","Args":{"type":"reload","ignoreCache":true}}]"#,
    ]);
    assert!(ok, "navigate_page batch failed: {out}");
    let steps = batch["Steps"].as_array().unwrap();
    assert!(
        steps[0]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully navigated to https://one.test/."),
        "{steps:?}"
    );
    assert!(
        steps[2]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully navigated back to https://one.test/."),
        "{steps:?}"
    );
    assert!(
        steps[3]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully navigated forward to https://two.test/."),
        "{steps:?}"
    );
    assert!(
        steps[4]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully reloaded the page."),
        "{steps:?}"
    );
    {
        let st = env.devtools[0].state.lock().unwrap();
        assert_eq!(st.init_scripts, vec!["window.__boot = 1;".to_string()]);
        assert_eq!(st.removed_init_scripts, vec!["fake-init-1".to_string()]);
        assert_eq!(st.reloads, vec![true]);
    }

    // Read the session's pinned target_id from list-sessions.
    let (ok, listed, out) = env.run_json(&["session", "list-sessions", "--profile", "default"]);
    assert!(ok, "list-sessions failed: {out}");
    let target_id = listed["Sessions"][0]["TargetId"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. DialogWatcher automatically accepts alert/beforeunload and dismisses confirm/prompt.
    let deadline = Instant::now() + Duration::from_secs(3);
    while env.devtools[0].dialog_watcher_count() == 0 {
        assert!(
            Instant::now() < deadline,
            "DialogWatcher never subscribed on target {target_id}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    for kind in ["alert", "confirm", "prompt", "beforeunload"] {
        env.devtools[0].queue_dialog(&target_id, kind);
    }

    let wait_handled = Instant::now() + Duration::from_secs(3);
    while env.devtools[0].handled_dialogs().len() < 4 {
        assert!(
            Instant::now() < wait_handled,
            "DialogWatcher handled only {:?}",
            env.devtools[0].handled_dialogs()
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        env.devtools[0].handled_dialogs(),
        vec![
            (target_id.clone(), true),
            (target_id.clone(), false),
            (target_id.clone(), false),
            (target_id.clone(), true),
        ]
    );

    // 3. list_clickables, click_text, print_pdf_quiet, and evaluate_script (format=script, sourcePath, filePath).
    let script_source_path = env.home.join("eval-input.js");
    fs::write(&script_source_path, "({ scriptMode: true, answer: 42 })").unwrap();
    let script_out_stem = env.home.join("eval-output.txt");
    let expected_script_json = env.home.join("eval-output.json");
    let pdf_path = env.home.join("page.pdf");

    let tool_steps = serde_json::json!([
        {
            "Type": "tool",
            "Name": "list_clickables",
            "Label": "list",
            "Args": { "filter": "order" }
        },
        {
            "Type": "tool",
            "Name": "click_text",
            "Label": "click",
            "Args": { "text": "Place Order", "exact": true }
        },
        {
            "Type": "tool",
            "Name": "print_pdf_quiet",
            "Label": "pdf",
            "Args": { "filePath": pdf_path, "landscape": true, "scale": 1.2 }
        },
        {
            "Type": "tool",
            "Name": "evaluate_script",
            "Label": "eval",
            "Args": {
                "sourcePath": script_source_path,
                "format": "script",
                "filePath": script_out_stem,
                "waitForStableDom": false
            }
        },
        {
            "Type": "tool",
            "Name": "close_page_quiet",
            "Label": "close",
            "Args": {}
        }
    ]);
    let (ok, batch2, out2) = env.run_json(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        &session,
        "--steps",
        &tool_steps.to_string(),
    ]);
    assert!(ok, "native tools batch failed: {out2}");
    let s2 = batch2["Steps"].as_array().unwrap();
    assert!(
        s2[0]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("1. [button] \"Place Order\""),
        "{s2:?}"
    );
    assert!(
        s2[1]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("clicked \"Place Order\" at (42, 84)"),
        "{s2:?}"
    );
    assert_eq!(fs::read(&pdf_path).unwrap(), b"%PDF-1.4 fake-pdf\n");
    assert_eq!(
        fs::read_to_string(&expected_script_json).unwrap(),
        "{\"scriptMode\":true,\"answer\":42}"
    );
    assert!(
        s2[4]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("closed page target {target_id}")),
        "{s2:?}"
    );
    assert!(
        !env.devtools[0].target_ids().contains(&target_id),
        "close_page_quiet should remove target from FakeDevTools"
    );
}
