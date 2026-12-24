//! The display Chrome is launched on.

use crate::client::*;
use crate::fake_devtools::*;
use crate::harness::*;
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

pub(crate) fn fake_chrome_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-chrome.sh")
}

pub(crate) fn write_wl_profile(env: &TestEnv, wayland_display: Option<&Path>) {
    let mut config =
        "[[profiles]]\nname = \"default\"\n\n[[profiles]]\nname = \"wl\"\n".to_string();
    if let Some(path) = wayland_display {
        config.push_str(&format!("wayland_display = \"{}\"\n", path.display()));
    }
    fs::write(env.home.join(".config/chrome-devtools/config.toml"), config).unwrap();
}

pub(crate) fn spawned_chrome_environ(env: &TestEnv) -> (Vec<String>, Vec<String>) {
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
    wait_until(
        Duration::from_secs(10),
        || "fake Chrome did not dump its environment".to_string(),
        || dump.exists(),
    );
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
        output.contains("Wayland compositor that owns the socket"),
        "output: {output}"
    );
    assert!(
        !env.home
            .join(".cache/chrome-devtools/daemons/wl.sock")
            .exists()
    );
}

pub(crate) fn fake_chrome_server_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-chrome-server.sh")
}

pub(crate) fn fake_sellaite_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-sellaite.sh")
}

/// Serves fake DevTools on the port of every fake Chrome launch, until the test closes it.
pub(crate) struct ChromeLaunches {
    pub(crate) dump: PathBuf,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) served: Arc<Mutex<HashMap<u16, (String, FakeDevTools)>>>,
    pub(crate) handle: Option<JoinHandle<()>>,
}

impl ChromeLaunches {
    pub(crate) fn watch(dump: PathBuf) -> Self {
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
                        thread::sleep(POLL_INTERVAL);
                    }
                    seen.push(port);
                }
                thread::sleep(POLL_INTERVAL);
            }
        });
        Self {
            dump,
            stop,
            served,
            handle: Some(handle),
        }
    }

    pub(crate) fn launches(&self) -> usize {
        fs::read_to_string(format!("{}.launches", self.dump.display()))
            .map(|content| content.lines().count())
            .unwrap_or(0)
    }

    pub(crate) fn environ(&self) -> Vec<String> {
        fs::read_to_string(&self.dump)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub(crate) fn args(&self) -> Vec<String> {
        fs::read_to_string(format!("{}.args", self.dump.display()))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Simulates the user closing the Chrome window: Chrome exits and its port stops answering.
    pub(crate) fn close_latest(&self) {
        let pid = fs::read_to_string(format!("{}.pid", self.dump.display())).unwrap();
        let _ = Command::new("kill").arg(pid.trim()).status();
        wait_until(
            Duration::from_secs(5),
            || format!("fake Chrome {pid} kept running"),
            || {
                !self
                    .served
                    .lock()
                    .unwrap()
                    .values()
                    .any(|(served, _)| served == pid.trim())
            },
        );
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
pub(crate) fn sellaite_env(tag: &str) -> (TestEnv, ChromeLaunches, PathBuf) {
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

pub(crate) fn profile_status(env: &TestEnv) -> serde_json::Value {
    let (ok, value, output) =
        env.run_json(&["profile", "get-profile-status", "--profile", "default"]);
    assert!(ok, "get-profile-status failed: {output}");
    value
}

pub(crate) fn sellaite_runtime_file(env: &TestEnv) -> PathBuf {
    env.home
        .join(".cache/chrome-devtools/daemons/default.sellaite.json")
}

pub(crate) fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

pub(crate) fn assert_runs_in_sellaite(launches: &ChromeLaunches, root: &Path) -> String {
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

pub(crate) fn wait_path_gone(path: &Path) {
    wait_until(
        Duration::from_secs(10),
        || format!("{} still exists", path.display()),
        || !path.exists(),
    );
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
