//! The daemon runtime.

use crate::daemon::*;
use crate::router::*;
use std::env;
use std::time::Duration;

#[test]
fn timeout_from_env_parses_override_and_falls_back() {
    assert_eq!(timeout_from_value(None, 42), Duration::from_secs(42));
    assert_eq!(timeout_from_value(Some("7"), 42), Duration::from_secs(7));
    assert_eq!(timeout_from_value(Some("0"), 42), Duration::from_secs(0));
    assert_eq!(timeout_from_value(Some("abc"), 42), Duration::from_secs(42));
    assert_eq!(timeout_from_value(Some(""), 42), Duration::from_secs(42));
}

#[test]
fn parse_status_field_extracts_named_fields() {
    let response = "daemon=ready version=0.3.1 sessions=2 mcp_port=46071";
    assert_eq!(parse_status_field(response, "version="), Some("0.3.1"));
    assert_eq!(parse_status_field(response, "sessions="), Some("2"));
    assert_eq!(parse_status_field(response, "mcp_port="), Some("46071"));
    assert_eq!(parse_status_field("daemon=ready", "version="), None);
}

#[test]
fn session_id_and_mcp_env_validators_reject_injection_payloads() {
    assert!(validate_session_id("sess-0123abcdef").is_ok());
    for invalid in [
        "",
        "sess\n__chrome_devtools_daemon__:stop force",
        "sess id",
        "sess_1",
        "../sess",
    ] {
        assert!(
            validate_session_id(invalid).is_err(),
            "accepted {invalid:?}"
        );
    }
    assert!(parse_session_arg("session=sess-1\nstop").is_err());
    assert!(parse_session_arg("session=sess_bad").is_err());

    assert_eq!(validate_mcp_max_old_space_mb(None).unwrap(), 2048);
    assert_eq!(validate_mcp_max_old_space_mb(Some("4096")).unwrap(), 4096);
    for invalid in ["", "0", "-1", "2048 --inspect=0.0.0.0:9229", "abc"] {
        assert!(
            validate_mcp_max_old_space_mb(Some(invalid)).is_err(),
            "accepted {invalid:?}"
        );
    }

    assert_eq!(validate_mcp_version(None).unwrap(), DEFAULT_MCP_VERSION);
    assert_eq!(
        validate_mcp_version(Some("1.17.0-rc.1")).unwrap(),
        "1.17.0-rc.1"
    );
    for invalid in ["", "1.17.0; rm -rf /", "1.17.0 --evil", "1/2"] {
        assert!(
            validate_mcp_version(Some(invalid)).is_err(),
            "accepted {invalid:?}"
        );
    }
}

#[test]
fn unix_stream_disconnect_and_peer_uid_checks_behave_accurately() {
    use std::os::unix::net::UnixStream;
    let (left, right) = UnixStream::pair().unwrap();
    assert!(!client_disconnected(&left).unwrap());
    let uid = peer_uid_from_stream(&left).unwrap();
    assert_eq!(uid, current_euid());
    assert!(check_peer_uid(uid, current_euid()).is_ok());
    assert!(check_peer_uid(uid.wrapping_add(1), current_euid()).is_err());
    drop(right);
    assert!(client_disconnected(&left).unwrap());
}

#[test]
fn in_flight_guard_decrements_on_panic_and_disconnected_wait_times_out() {
    use crate::router::{DaemonError, ForwardResponse, InFlightGuard, wait_forward_response};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    let counter = Arc::new(AtomicUsize::new(0));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (_guard, observed) = InFlightGuard::enter(&counter);
        assert_eq!(observed, 1);
        panic!("simulated forward panic");
    }));
    assert!(caught.is_err());
    assert_eq!(counter.load(Ordering::SeqCst), 0);

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    drop(client_stream);
    let (_tx, rx) = mpsc::channel();
    let client_gone = Arc::new(AtomicBool::new(false));
    let response = ForwardResponse {
        lines: rx,
        client_gone: Arc::clone(&client_gone),
        disconnect_grace: Duration::from_millis(80),
    };
    let started = std::time::Instant::now();
    let err = wait_forward_response(&server_stream, response).unwrap_err();
    assert!(matches!(err, DaemonError::Client(_)), "{err:?}");
    assert!(client_gone.load(Ordering::SeqCst));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn close_respawned_daemon_pages_uses_target_id_and_continues_after_error() {
    use crate::mcp::McpConnection;
    use crate::router::{PageCleanup, close_respawned_daemon_pages};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let (near, far) = UnixStream::pair().unwrap();
    let near_ctl = near.try_clone().unwrap();
    let mcp = McpConnection::start(
        Box::new(near.try_clone().unwrap()),
        Box::new(BufReader::new(near)),
        2,
    );
    let closed_pages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let closed_for_server = std::sync::Arc::clone(&closed_pages);

    let server = std::thread::spawn(move || {
        let mut reader = BufReader::new(far.try_clone().unwrap());
        let mut writer = far;
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
            let id = msg["id"].clone();
            let method = msg["method"].as_str().unwrap_or("");
            if method == "tools/list" {
                writeln!(
                    writer,
                    "{}",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                {"name": "page_id_for_target", "inputSchema": {"type": "object", "properties": {"targetId": {"type": "string"}}}},
                                {"name": "list_pages", "inputSchema": {"type": "object", "properties": {}}},
                                {"name": "close_page", "inputSchema": {"type": "object", "properties": {"pageId": {"type": "number"}}}}
                            ]
                        }
                    })
                )
                .unwrap();
            } else if method == "tools/call" {
                let name = msg["params"]["name"].as_str().unwrap_or("");
                match name {
                    "list_pages" => {
                        writeln!(
                            writer,
                            "{}",
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{"type": "text", "text": "pages"}],
                                    "structuredContent": {
                                        "pages": [
                                            {"id": 1, "url": "https://user.test/"},
                                            {"id": 2, "url": "https://precious-user-tab.test/"},
                                            {"id": 5, "url": "about:blank"},
                                            {"id": 6, "url": "about:blank"}
                                        ]
                                    }
                                }
                            })
                        )
                        .unwrap();
                    }
                    "page_id_for_target" => {
                        let target = msg["params"]["arguments"]["targetId"].as_str().unwrap();
                        let reply = match target {
                            "T_FIRST" => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"content": [{"type": "text", "text": "Page ID: 5"}]}
                            }),
                            "T_SECOND" => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"content": [{"type": "text", "text": "Page ID: 6"}]}
                            }),
                            _ => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{"type": "text", "text": format!("No page with target ID {target}")}],
                                    "isError": true
                                }
                            }),
                        };
                        writeln!(writer, "{reply}").unwrap();
                    }
                    "close_page" => {
                        let page_id = msg["params"]["arguments"]["pageId"].as_u64().unwrap();
                        closed_for_server.lock().unwrap().push(page_id);
                        if page_id == 5 {
                            writeln!(
                                writer,
                                "{}",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{"type": "text", "text": "transient close failure"}],
                                        "isError": true
                                    }
                                })
                            )
                            .unwrap();
                        } else {
                            writeln!(
                                writer,
                                "{}",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {"content": [{"type": "text", "text": "closed"}]}
                                })
                            )
                            .unwrap();
                        }
                    }
                    other => panic!("unexpected tool call: {other}"),
                }
            }
            line.clear();
        }
    });

    let err = close_respawned_daemon_pages(
        &mcp,
        vec![
            // Unresolved URL + no target_id must never match user page 2 via old page_id.
            PageCleanup {
                page_id: 2,
                page_url: None,
                target_id: None,
            },
            // Target already closed before respawn; must not fall back to user page 2.
            PageCleanup {
                page_id: 2,
                page_url: Some("https://precious-user-tab.test/".to_string()),
                target_id: Some("T_GONE".to_string()),
            },
            // Renumbered 2 -> 5; close fails, cleanup must continue to T_SECOND (3 -> 6).
            PageCleanup {
                page_id: 2,
                page_url: Some("about:blank".to_string()),
                target_id: Some("T_FIRST".to_string()),
            },
            PageCleanup {
                page_id: 3,
                page_url: Some("about:blank".to_string()),
                target_id: Some("T_SECOND".to_string()),
            },
        ],
    )
    .unwrap_err();
    assert!(err.contains("close_page 5 failed"), "{err}");
    assert_eq!(*closed_pages.lock().unwrap(), vec![5, 6]);
    near_ctl.shutdown(std::net::Shutdown::Write).unwrap();
    drop(mcp);
    server.join().unwrap();
}

#[test]
fn daemon_bind_order_cleans_up_on_failure_and_mcp_command_returns_err_without_port() {
    use crate::config::Profile;
    use crate::daemon::{bind_daemon_listener_and_record_pid, daemon_mcp_command, mcp_command};

    let dir = std::env::temp_dir().join(format!(
        "cdt-p05-bind-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // Case 1: socket bind fails -> PID file must never be written.
    let bad_socket_dir = dir.join("not-a-socket");
    std::fs::create_dir_all(&bad_socket_dir).unwrap();
    let pid_on_bind_fail = dir.join("should-not-exist.pid");
    let bind_err =
        bind_daemon_listener_and_record_pid(&bad_socket_dir, &pid_on_bind_fail).unwrap_err();
    assert!(bind_err.message().contains("failed to bind"), "{bind_err}");
    assert!(!pid_on_bind_fail.exists());

    // Case 2: PID write fails -> bound socket must be unlinked.
    let socket_on_pid_fail = dir.join("cleanup.sock");
    let bad_pid_dir = dir.join("pid-is-dir");
    std::fs::create_dir_all(&bad_pid_dir).unwrap();
    let pid_err =
        bind_daemon_listener_and_record_pid(&socket_on_pid_fail, &bad_pid_dir).unwrap_err();
    assert!(!pid_err.message().is_empty());
    assert!(!socket_on_pid_fail.exists());

    // Case 3: both succeed.
    let ok_socket = dir.join("ok.sock");
    let ok_pid = dir.join("ok.pid");
    let listener = bind_daemon_listener_and_record_pid(&ok_socket, &ok_pid).unwrap();
    assert!(ok_socket.exists());
    assert_eq!(
        std::fs::read_to_string(&ok_pid).unwrap().trim(),
        std::process::id().to_string()
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);

    // Empty runtime port state returns Err instead of panicking.
    let profile = Profile {
        name: format!("missing-port-{}", std::process::id()),
        user_data_dir: "/tmp/unused".to_string(),
        wayland_display: None,
        disabled_tools: None,
    };
    let mcp_err = mcp_command(&profile).unwrap_err();
    assert!(
        mcp_err.message().contains("missing DevTools runtime port"),
        "{mcp_err}"
    );
    let daemon_mcp_err = daemon_mcp_command(&profile).unwrap_err();
    assert!(
        daemon_mcp_err
            .message()
            .contains("missing DevTools runtime port"),
        "{daemon_mcp_err}"
    );
}

#[test]
fn a_planned_recycle_is_the_last_event_but_not_a_respawn() {
    let health = "ts=1 event=respawn reason=mcp exited\nts=2 event=recycle reason=mcp memory size 1100 MiB reached 1024 MiB\n";
    let (last, abnormal, respawns) = crate::daemon::parse_daemon_health(health).unwrap();
    assert!(last.starts_with("ts=2 event=recycle "), "{last}");
    assert_eq!((abnormal, respawns), (0, 1));
}

#[test]
fn mcp_memory_counts_swapped_pages() {
    let status = "Name:\tnode\nVmHWM:\t 9999999 kB\nVmRSS:\t   74342 kB\nVmSwap:\t  974234 kB\n";
    assert_eq!(crate::router::parse_memory_mb(status), Some(1024));
    let without_swap = "VmRSS:\t 1048576 kB\n";
    assert_eq!(crate::router::parse_memory_mb(without_swap), Some(1024));
    assert_eq!(crate::router::parse_memory_mb("Name:\tkthreadd\n"), None);
}

#[test]
fn fatal_daemon_error_records_abnormal_exit_and_health_tokens_match_exact_fields() {
    use crate::config::Profile;
    use crate::daemon::{
        bind_daemon_listener_and_record_pid, parse_daemon_health, read_daemon_health_from,
        record_daemon_exit_to, serve_daemon_listener,
    };
    use crate::mcp::McpConnection;
    use crate::router::{
        McpRuntime, RouterHandle, SessionRegistry, SharedSessions, daemon_initialize_response,
        mcp_initialize_request,
    };
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex};

    // Verify MCP initialize payloads advertise CARGO_PKG_VERSION rather than 0.1.0.
    let pkg_version = env!("CARGO_PKG_VERSION");
    for client_name in [
        "chrome-devtools",
        "chrome-devtools-daemon",
        "chrome-devtools-batch",
    ] {
        let init_req: serde_json::Value =
            serde_json::from_str(&mcp_initialize_request(client_name)).unwrap();
        assert_eq!(init_req["params"]["clientInfo"]["name"], client_name);
        assert_eq!(init_req["params"]["clientInfo"]["version"], pkg_version);
    }
    let init_resp: serde_json::Value =
        serde_json::from_str(&daemon_initialize_response(1)).unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["version"], pkg_version);

    // Verify exact token parsing in parse_daemon_health.
    let sample_health = concat!(
        "ts=10 exit=ok reason=stop after exit=error and event=respawn mention\n",
        "ts=11 exit=error_partial reason=ignored\n",
        "ts=12 event=respawn_partial reason=ignored\n",
        "ts=13 event=respawn reason=mcp exited\n",
        "ts=14 exit=error reason=session registry poisoned\n"
    );
    let (last, abnormal, respawns) = parse_daemon_health(sample_health).unwrap();
    assert_eq!(abnormal, 1);
    assert_eq!(respawns, 1);
    assert_eq!(last, "ts=14 exit=error reason=session registry poisoned");

    // End-to-end serve_daemon_listener fatal propagation -> AbnormalExits == 1.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cdt-p05-fatal-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("daemon.sock");
    let pid_path = dir.join("daemon.pid");
    let listener = bind_daemon_listener_and_record_pid(&socket_path, &pid_path).unwrap();

    let (near, _far) = UnixStream::pair().unwrap();
    let mcp = McpConnection::start(
        Box::new(near.try_clone().unwrap()),
        Box::new(BufReader::new(near)),
        0,
    );
    let child = Command::new("sh")
        .args(["-c", "sleep 5"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let sessions: SharedSessions =
        Arc::new((Mutex::new(SessionRegistry::default()), Condvar::new()));
    // Poison the session registry mutex so the next control command triggers DaemonError::Fatal.
    let sessions_poison = Arc::clone(&sessions);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let (lock, _) = &*sessions_poison;
        let _guard = lock.lock().unwrap();
        panic!("poison session registry");
    }));

    let profile = Profile {
        name: format!("p05-fatal-{}-{nonce}", std::process::id()),
        user_data_dir: dir.display().to_string(),
        wayland_display: None,
        disabled_tools: None,
    };
    let router = RouterHandle::start(
        profile.clone(),
        McpRuntime::for_test(child, mcp, 0),
        Arc::clone(&sessions),
    );
    let socket_for_client = socket_path.clone();
    let client = std::thread::spawn(move || {
        let mut stream = UnixStream::connect(&socket_for_client).unwrap();
        stream
            .write_all(b"__chrome_devtools_daemon__:status\n")
            .unwrap();
        let _ = stream.flush();
    });

    let daemon_result = serve_daemon_listener(&listener, &router, &sessions, &profile);
    client.join().unwrap();
    let err = daemon_result.as_ref().unwrap_err();
    assert!(err.message().contains("session registry poisoned"), "{err}");

    let health_file = dir.join("daemon.health");
    record_daemon_exit_to(&health_file, &daemon_result);
    let (recorded_last, recorded_abnormal, recorded_respawns) =
        read_daemon_health_from(&health_file).unwrap();
    assert_eq!(recorded_abnormal, 1);
    assert_eq!(recorded_respawns, 0);
    assert!(recorded_last.contains("exit=error"), "{recorded_last}");
    assert!(
        recorded_last.contains("session registry poisoned"),
        "{recorded_last}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_version_pin_stays_synchronized_across_daemon_nix_and_skill_docs() {
    use crate::daemon::DEFAULT_MCP_VERSION;

    let nix_pkg = include_str!("../../nix/chrome-devtools-mcp.nix");
    let expected_nix = format!("  version = \"{DEFAULT_MCP_VERSION}\";");
    assert!(
        nix_pkg.contains(&expected_nix),
        "nix/chrome-devtools-mcp.nix does not contain {expected_nix:?}"
    );

    let skill_doc = include_str!("../../SKILL.md");
    let expected_skill = format!("pinned to {DEFAULT_MCP_VERSION} (the Nix package");
    assert!(
        skill_doc.contains(&expected_skill),
        "SKILL.md does not contain {expected_skill:?}"
    );
}
