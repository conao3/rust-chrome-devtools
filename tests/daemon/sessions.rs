//! Session binding, listing, closing and expiry.

use crate::batch::*;
use crate::client::*;
use crate::harness::*;
use std::thread;
use std::time::Duration;
use std::time::Instant;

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
    env.wait_mcp_holds_call();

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

    wait_until(
        Duration::from_secs(5),
        || format!("session {session} did not expire"),
        || !env.session_ids().contains(&session),
    );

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
