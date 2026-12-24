//! An isolated home directory with a daemon and its cleanup.

use crate::fake_devtools::*;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(crate) struct TestEnv {
    pub(crate) home: PathBuf,
    pub(crate) daemon: Option<Child>,
    pub(crate) session_ttl_secs: Option<u64>,
    pub(crate) reaper_interval_ms: Option<u64>,
    pub(crate) mcp_request_timeout_secs: Option<u64>,
    pub(crate) mcp_probe_timeout_secs: Option<u64>,
    pub(crate) fake_mcp_hang_tool: Option<String>,
    pub(crate) fake_mcp_hang_secs: Option<u64>,
    pub(crate) fake_mcp_persist_pages: bool,
    pub(crate) upload_file_cdp_fallback: bool,
    pub(crate) devtools: Vec<FakeDevTools>,
    pub(crate) extra_env: Vec<(String, String)>,
}

pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Polls `probe` until it returns a value; panics with `failure` after `timeout`.
pub(crate) fn wait_for<T>(
    timeout: Duration,
    failure: impl Fn() -> String,
    mut probe: impl FnMut() -> Option<T>,
) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(
            started.elapsed() < timeout,
            "gave up after {timeout:?}: {}",
            failure()
        );
        thread::sleep(POLL_INTERVAL);
    }
}

/// Polls `condition` until it holds; panics with `failure` after `timeout`.
pub(crate) fn wait_until(
    timeout: Duration,
    failure: impl Fn() -> String,
    mut condition: impl FnMut() -> bool,
) {
    wait_for(timeout, failure, || condition().then_some(()));
}

/// Checks that `condition` holds for the whole `window`. Use it for something that must not
/// happen, which no event announces.
pub(crate) fn assert_stays(
    window: Duration,
    failure: impl Fn() -> String,
    mut condition: impl FnMut() -> bool,
) {
    let started = Instant::now();
    while started.elapsed() < window {
        assert!(condition(), "{}", failure());
        thread::sleep(POLL_INTERVAL);
    }
}

pub(crate) static NEXT_TEST_ENV_ID: AtomicU64 = AtomicU64::new(1);

impl TestEnv {
    pub(crate) fn new(tag: &str) -> Self {
        Self::new_with_options(tag, None, None, None, None, None, None)
    }

    pub(crate) fn new_with_reaper(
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

    pub(crate) fn new_with_mcp_timeout(tag: &str, timeout_secs: u64, hang_tool: &str) -> Self {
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

    pub(crate) fn new_with_transient_mcp_timeout(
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

    pub(crate) fn new_with_persistent_mcp(tag: &str) -> Self {
        let mut env = Self::new(tag);
        env.fake_mcp_persist_pages = true;
        env
    }

    pub(crate) fn new_with_upload_file_fallback(tag: &str) -> Self {
        let mut env = Self::new(tag);
        env.upload_file_cdp_fallback = true;
        env
    }

    pub(crate) fn new_with_options(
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

    pub(crate) fn cli(&self) -> Command {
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

    pub(crate) fn use_devtools_port(&self, port: u16) {
        fs::write(
            self.home
                .join(".cache/chrome-devtools/daemons/default.port"),
            port.to_string(),
        )
        .unwrap();
    }

    pub(crate) fn replace_devtools(&mut self) -> u16 {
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

    pub(crate) fn start_daemon(&mut self) {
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
        wait_until(
            Duration::from_secs(10),
            || {
                format!(
                    "daemon socket {} did not appear; stderr={}",
                    socket.display(),
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                )
            },
            || socket.exists(),
        );
    }

    pub(crate) fn socket_path(&self) -> PathBuf {
        self.home
            .join(".cache/chrome-devtools/daemons/default.sock")
    }

    pub(crate) fn connect(&self) -> UnixStream {
        UnixStream::connect(self.socket_path()).unwrap()
    }

    pub(crate) fn run_cli(&self, args: &[&str]) -> (bool, String) {
        let output = self.cli().args(args).output().unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), combined)
    }

    pub(crate) fn run_json(&self, args: &[&str]) -> (bool, serde_json::Value, String) {
        let output = self.cli().args(args).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let combined = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
        let value = serde_json::from_str(&stdout).unwrap_or(serde_json::Value::Null);
        (output.status.success(), value, combined)
    }

    pub(crate) fn daemon_status(&self) -> serde_json::Value {
        let (ok, value, output) =
            self.run_json(&["daemon", "get-daemon-status", "--profile", "default"]);
        assert!(ok, "status failed: {output}");
        value
    }

    pub(crate) fn session_ids(&self) -> Vec<String> {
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

    pub(crate) fn wait_status_field_at_least(&self, key: &str, expected: u64) -> serde_json::Value {
        wait_for(
            Duration::from_secs(5),
            || format!("{key} did not reach {expected}: {}", self.daemon_status()),
            || {
                let status = self.daemon_status();
                status[key]
                    .as_u64()
                    .is_some_and(|value| value >= expected)
                    .then_some(status)
            },
        )
    }

    /// Waits until the fake MCP holds a call of the tool named by `FAKE_MCP_HANG_TOOL` or
    /// `FAKE_MCP_SLOW_TOOL`.
    pub(crate) fn wait_mcp_holds_call(&self) {
        let waiting = self.home.join("fake-mcp-waiting");
        wait_until(
            Duration::from_secs(10),
            || "the fake MCP never received the slow call".to_string(),
            || waiting.exists(),
        );
    }

    pub(crate) fn wait_session(
        &self,
        session: &str,
        check: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let sessions = || {
            let (ok, value, output) =
                self.run_json(&["session", "list-sessions", "--profile", "default"]);
            assert!(ok, "session list-sessions failed: {output}");
            value["Sessions"].as_array().unwrap().clone()
        };
        wait_for(
            Duration::from_secs(5),
            || {
                format!(
                    "session {session} did not reach the expected state: {:?}",
                    sessions()
                )
            },
            || {
                sessions()
                    .into_iter()
                    .find(|state| state["SessionId"] == session && check(state))
            },
        )
    }

    pub(crate) fn create_session(&self) -> String {
        let (ok, value, output) =
            self.run_json(&["session", "create-session", "--profile", "default"]);
        assert!(ok, "session create-session failed: {output}");
        value["SessionId"]
            .as_str()
            .expect("session id in output")
            .to_string()
    }

    pub(crate) fn close_session(&self, session: &str) {
        // A client that just disconnected may still hold the session until the daemon notices.
        let close = || {
            self.run_cli(&[
                "session",
                "close-session",
                "--profile",
                "default",
                "--session-id",
                session,
            ])
        };
        wait_until(
            Duration::from_secs(5),
            || format!("session {session} is still in use"),
            || {
                let (ok, output) = close();
                assert!(
                    ok || output.contains("session in use"),
                    "session close-session failed: {output}"
                );
                ok
            },
        );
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

pub(crate) fn fake_mcp_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-mcp.sh")
}
