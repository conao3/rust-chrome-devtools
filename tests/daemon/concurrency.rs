//! Sessions that work while another one waits.

use crate::client::*;
use crate::harness::*;
use std::thread;
use std::time::Duration;
use std::time::Instant;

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
    env.wait_mcp_holds_call();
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

pub(crate) fn session_target_id(env: &TestEnv, session: &str) -> String {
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
    env.wait_mcp_holds_call();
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
