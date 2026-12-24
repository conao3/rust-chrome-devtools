//! MCP timeouts, respawns and recycling.

use crate::client::*;
use crate::harness::*;
use std::fs;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;
use std::time::Instant;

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

    wait_until(
        Duration::from_secs(20),
        || format!("session {session} stayed alive after the respawn"),
        || !env.session_ids().contains(&session),
    );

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
pub(crate) fn recycles(env: &TestEnv) -> usize {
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
pub(crate) fn wait_for_recycles(env: &TestEnv, expected: usize) {
    wait_until(
        Duration::from_secs(20),
        || {
            format!(
                "expected {expected} recycles, got {}; stderr: {}",
                recycles(env),
                daemon_stderr(env)
            )
        },
        || recycles(env) >= expected,
    );
}

#[test]
#[cfg(target_os = "linux")]
pub(crate) fn grown_mcp_is_recycled_only_while_no_session_owns_a_tab() {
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
    assert_stays(
        Duration::from_millis(500),
        || "recycled under a session's tab".to_string(),
        || recycles(&env) == with_tab,
    );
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
pub(crate) fn listed_page_ids_work_again_after_a_recycle_once_listed_anew() {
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
pub(crate) fn mcp_recycling_can_be_turned_off_and_keeps_a_small_mcp() {
    for (tag, limit) in [("norecycle", "0"), ("smallmcp", "100000")] {
        let mut env = TestEnv::new_with_reaper(tag, None, Some(50));
        env.extra_env.push((
            "CHROME_DEVTOOLS_MCP_RECYCLE_MB".to_string(),
            limit.to_string(),
        ));
        env.start_daemon();
        assert_stays(
            Duration::from_millis(500),
            || format!("limit {limit}: {}", daemon_stderr(&env)),
            || recycles(&env) == 0,
        );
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
