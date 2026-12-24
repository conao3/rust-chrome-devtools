//! Snapshot uid tokens.

use crate::client::*;
use crate::harness::*;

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
