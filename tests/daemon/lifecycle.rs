//! Daemon start, stop and status.

use crate::client::*;
use crate::harness::*;
use std::fs;
use std::time::Duration;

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
#[cfg(target_os = "linux")]
pub(crate) fn a_started_daemon_runs_in_the_daemon_directory() {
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
    wait_until(
        Duration::from_secs(5),
        || "the daemon socket stayed after the stop".to_string(),
        || !env.socket_path().exists(),
    );

    let status = env.daemon_status();
    assert_eq!(status["Daemon"], "stopped", "status: {status}");
    assert!(
        status["LastEvent"].as_str().unwrap().contains("exit=ok"),
        "status: {status}"
    );
}
