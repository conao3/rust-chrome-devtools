//! JSON-RPC lines, control lines and uid rewriting.

use crate::router::*;
use std::time::SystemTime;

#[test]
fn heavy_mcp_tools_get_longer_timeout() {
    assert!(is_heavy_mcp_tool("take_snapshot"));
    assert!(is_heavy_mcp_tool("take_screenshot"));
    assert!(!is_heavy_mcp_tool("click"));
    let heavy = request_timeout_for_line(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"take_snapshot","arguments":{}}}"#,
    );
    let normal = request_timeout_for_line(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"click","arguments":{}}}"#,
    );
    assert!(heavy >= MCP_HEAVY_REQUEST_TIMEOUT);
    assert_eq!(normal, mcp_request_timeout());
}

#[test]
fn json_method_starts_with_matches_notifications() {
    assert!(json_method_starts_with(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#,
        "notifications/"
    ));
    assert!(!json_method_starts_with(
        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
        "notifications/"
    ));
}

#[test]
fn extract_jsonrpc_id_ignores_nested_id() {
    assert_eq!(
        extract_jsonrpc_id(
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"id":5}}"#
        ),
        None
    );
    assert_eq!(
        extract_jsonrpc_id(
            r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"text":"\"id\":9"}]}}"#
        ),
        Some(3)
    );
}

#[test]
fn json_has_method_ignores_method_in_string_values() {
    assert!(!json_has_method(
        r#"{"jsonrpc":"2.0","id":1,"result":{"text":"\"method\":\"roots/list\""}}"#,
        "roots/list"
    ));
}

#[test]
fn extract_jsonrpc_id_reads_numeric_id() {
    assert_eq!(
        extract_jsonrpc_id(r#"{"jsonrpc":"2.0","id":42,"result":{}}"#),
        Some(42)
    );
    assert_eq!(extract_jsonrpc_id(r#"{ "id" : 7 }"#), Some(7));
}

#[test]
fn extract_jsonrpc_id_value_reads_string_id() {
    assert_eq!(
        extract_jsonrpc_id_value(r#"{"jsonrpc":"2.0","id":"abc","result":{}}"#),
        Some(serde_json::json!("abc"))
    );
}

#[test]
fn rewrite_jsonrpc_id_replaces_id_value() {
    let output = rewrite_jsonrpc_id(
        r#"{"jsonrpc":"2.0","id":"abc","result":{}}"#,
        serde_json::json!(9),
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(value["id"], 9);
}

#[test]
fn extract_jsonrpc_id_returns_none_when_missing() {
    assert_eq!(extract_jsonrpc_id(r#"{"result":{}}"#), None);
}

#[test]
fn json_has_method_detects_method() {
    assert!(json_has_method(
        r#"{"jsonrpc":"2.0","method":"initialize","params":{}}"#,
        "initialize"
    ));
    assert!(!json_has_method(
        r#"{"jsonrpc":"2.0","method":"tools/list"}"#,
        "initialize"
    ));
}

#[test]
fn parse_session_arg_accepts_session_assignment() {
    assert_eq!(parse_session_arg("session=abc").unwrap(), "abc");
    assert_eq!(parse_session_arg("session=foo other=bar").unwrap(), "foo");
}

#[test]
fn parse_session_arg_rejects_missing_session() {
    assert!(parse_session_arg("").is_err());
    assert!(parse_session_arg("other=bar").is_err());
    assert!(parse_session_arg("session=").is_err());
}

#[test]
fn format_session_line_renders_all_fields() {
    let now = SystemTime::now();
    let state = SessionState {
        id: "sess-test".to_string(),
        created_at: now,
        last_used_at: now,
        owned: true,
        owner_pid: Some(4242),
        owned_since: Some(now),
        page_id: Some(7),
        page_created_by_daemon: true,
        page_url: Some("about:blank".to_string()),
        target_id: Some("TARGET1".to_string()),
        dialog_watcher: None,
        snapshot_epoch: 0,
        uid_bindings: std::collections::HashMap::new(),
        page_ids_stale: false,
    };
    let line = format_session_line(&state);
    assert!(line.starts_with("session=sess-test "));
    assert!(line.contains(" owned=true"));
    assert!(line.contains(" owner_pid=4242"));
    assert!(line.contains(" created="));
    assert!(line.contains(" last_used="));
    assert!(line.contains(" target_id=TARGET1"));
}

#[test]
fn daemon_initialize_response_includes_id() {
    let response = daemon_initialize_response(7);
    assert!(response.contains("\"id\":7"));
    assert!(response.contains("\"protocolVersion\""));
}

#[test]
fn sanitize_outgoing_request_strips_isolated_context_from_new_page() {
    let input = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"new_page","arguments":{"url":"https://example.com","isolatedContext":"foo"}}}"#;
    let output = sanitize_outgoing_request(input);
    let value: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert!(
        value["params"]["arguments"]
            .get("isolatedContext")
            .is_none()
    );
    assert_eq!(value["params"]["arguments"]["url"], "https://example.com");
}

#[test]
fn sanitize_outgoing_request_keeps_other_tools_untouched() {
    let input = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"navigate_page","arguments":{"isolatedContext":"foo"}}}"#;
    let output = sanitize_outgoing_request(input);
    assert_eq!(output, input);
}

#[test]
fn sanitize_outgoing_request_passes_through_non_tools_call() {
    let input = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
    let output = sanitize_outgoing_request(input);
    assert_eq!(output, input);
}

#[test]
fn sanitize_outgoing_request_passes_through_invalid_json() {
    let input = "not json";
    assert_eq!(sanitize_outgoing_request(input), input);
}

#[test]
fn roots_list_response_exposes_home_and_tmp_roots() {
    let response = roots_list_response(3);
    assert!(response.contains("\"id\":3"));
    let value: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(value["result"]["roots"][0]["name"], "home");
    assert!(
        value["result"]["roots"][0]["uri"]
            .as_str()
            .unwrap()
            .starts_with("file://")
    );
    assert_eq!(value["result"]["roots"][1]["name"], "tmp");
    assert_eq!(value["result"]["roots"][1]["uri"], "file:///tmp");
}

#[test]
fn upload_file_log_line_formats() {
    assert_eq!(upload_file_request_id(&serde_json::json!({"id": 42})), "42");
    assert_eq!(
        upload_file_request_id(&serde_json::json!({"id": "req-7"})),
        "\"req-7\""
    );
    assert_eq!(
        upload_file_request_id(&serde_json::json!({
            "id": "x\nupload_file_end request=1 session=s outcome=ok"
        })),
        "\"x\\nupload_file_end request=1 session=s outcome=ok\""
    );
    assert_eq!(
        upload_file_request_id(&serde_json::json!({"id": "a\u{2028}b"})),
        "\"a\\u{2028}b\""
    );
    assert_eq!(upload_file_request_id(&serde_json::json!({})), "none");
    assert_eq!(
        upload_file_start_log("42", "sess-abc", Some(2), Some("TARGET2")),
        "upload_file_start request=42 session=sess-abc page=2 target=TARGET2"
    );
    assert_eq!(
        upload_file_start_log("42", "sess-abc", Some(2), None),
        "upload_file_start request=42 session=sess-abc page=2 target=none"
    );
    assert_eq!(
        upload_file_start_log("42", "none", None, None),
        "upload_file_start request=42 session=none page=none target=none"
    );
    assert_eq!(
        upload_file_end_log("42", "sess-abc", UploadFileOutcome::Ok),
        "upload_file_end request=42 session=sess-abc outcome=ok"
    );
    assert_eq!(
        upload_file_end_log("42", "sess-abc", UploadFileOutcome::Error),
        "upload_file_end request=42 session=sess-abc outcome=error"
    );
    assert_eq!(
        upload_file_end_log("42", "sess-abc", UploadFileOutcome::FallbackOk),
        "upload_file_end request=42 session=sess-abc outcome=fallback_ok"
    );
    assert_eq!(
        upload_file_end_log("42", "sess-abc", UploadFileOutcome::FallbackFailed),
        "upload_file_end request=42 session=sess-abc outcome=fallback_failed"
    );
    assert_eq!(
        upload_file_fallback_log("42", "sess-abc", 2),
        "upload_file_fallback request=42 session=sess-abc page=2"
    );
    assert_eq!(
        upload_file_fallback_failed_log("42", "sess-abc", 2, "session page target is not resolved"),
        "warning: upload_file_fallback_failed request=42 session=sess-abc page=2 error=session page target is not resolved"
    );
    assert_eq!(
        upload_file_fallback_failed_log("42", "sess-abc", 2, "no such file: /tmp/a\nb\rc"),
        "warning: upload_file_fallback_failed request=42 session=sess-abc page=2 error=no such file: /tmp/a\\nb\\rc"
    );
    let mcp_error = r#"{"jsonrpc":"2.0","id":42,"result":{"content":[{"type":"text","text":"could not accept the file directly, and clicking it did not trigger a file chooser"}],"isError":true}}"#;
    let hinted = upload_file_error_with_hint(mcp_error);
    let parsed: serde_json::Value = serde_json::from_str(&hinted).unwrap();
    assert_eq!(parsed["result"]["isError"], serde_json::json!(true));
    assert_eq!(
        parsed["result"]["content"][0]["text"],
        "could not accept the file directly, and clicking it did not trigger a file chooser\nHint: use set_file_input with a CSS selector."
    );
}

#[test]
fn log_escape_keeps_values_on_one_line() {
    assert_eq!(log_escape("plain value"), "plain value");
    assert_eq!(log_escape("a\nb\r\tc\u{1b}d"), "a\\nb\\r\\tc\\u{1b}d");
    assert_eq!(
        log_escape("a\u{85}b\u{2028}c\u{2029}d"),
        "a\\u{85}b\\u{2028}c\\u{2029}d"
    );
    assert!(!log_escape("x\ny").contains('\n'));
}

#[test]
fn page_scoped_arguments_must_be_an_object() {
    let call = |arguments: Option<serde_json::Value>| {
        let mut params = serde_json::json!({"name": "upload_file"});
        if let Some(arguments) = arguments {
            params["arguments"] = arguments;
        }
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})
    };
    assert_eq!(page_scoped_arguments_error(&call(None)), None);
    assert_eq!(
        page_scoped_arguments_error(&call(Some(serde_json::json!({"uid": "x"})))),
        None
    );
    for arguments in [
        serde_json::json!(null),
        serde_json::json!("uid"),
        serde_json::json!(["uid"]),
        serde_json::json!(3),
        serde_json::json!(true),
    ] {
        assert!(
            page_scoped_arguments_error(&call(Some(arguments.clone()))).is_some(),
            "arguments {arguments} must be refused"
        );
    }
}

#[test]
fn snapshot_uid_scanner_ignores_urls_quotes_and_non_snapshot_tokens() {
    use crate::router::{
        RawUids, collect_text_uids, is_snapshot_raw_uid, replace_text_uids,
        should_rewrite_uid_response,
    };

    assert!(is_snapshot_raw_uid("1_0"));
    assert!(is_snapshot_raw_uid("12_button_3"));
    assert!(!is_snapshot_raw_uid("admin"));
    assert!(!is_snapshot_raw_uid("999"));
    assert!(!is_snapshot_raw_uid("_0"));
    assert!(!is_snapshot_raw_uid("1_"));

    assert!(should_rewrite_uid_response("take_snapshot", None));
    assert!(should_rewrite_uid_response(
        "click",
        Some(&serde_json::json!({"uid": "u:a:1:1_0", "includeSnapshot": true}))
    ));
    assert!(!should_rewrite_uid_response(
        "click",
        Some(&serde_json::json!({"uid": "u:a:1:1_0", "includeSnapshot": false}))
    ));
    assert!(!should_rewrite_uid_response("list_network_requests", None));

    let sample = concat!(
        "uid=1_0 RootWebArea \"Home uid=1_0\" url=\"https://example.test/?uid=999&uid=1_0\"\n",
        "  uid=1_1 link \"Profile uid=admin\" url=\"https://example.test/u?uid=1_1\"\n",
        "snapshot page=2 uid=2_button uid=2_after\n",
        "console: user_uid=1_0 query?uid=2_button&ok=1 uid=admin"
    );
    let mut collected = RawUids::default();
    collect_text_uids(sample, &mut collected);
    assert_eq!(collected.ordered, vec!["1_0", "1_1", "2_button", "2_after"]);
    collect_text_uids("uid=3_0 uid=1_1 uid=3_0", &mut collected);
    assert_eq!(
        collected.ordered,
        vec!["1_0", "1_1", "2_button", "2_after", "3_0"]
    );

    let mut replacements = std::collections::HashMap::new();
    replacements.insert("1_0".to_string(), "u:s:1:1_0".to_string());
    replacements.insert("1_1".to_string(), "u:s:1:1_1".to_string());
    replacements.insert("2_button".to_string(), "u:s:1:2_button".to_string());
    replacements.insert("2_after".to_string(), "u:s:1:2_after".to_string());

    let rewritten = replace_text_uids(sample, &replacements);
    assert!(
        rewritten.contains(
            "uid=u:s:1:1_0 RootWebArea \"Home uid=1_0\" url=\"https://example.test/?uid=999&uid=1_0\""
        ),
        "{rewritten}"
    );
    assert!(
        rewritten.contains(
            "  uid=u:s:1:1_1 link \"Profile uid=admin\" url=\"https://example.test/u?uid=1_1\""
        ),
        "{rewritten}"
    );
    assert!(
        rewritten.contains("snapshot page=2 uid=u:s:1:2_button uid=u:s:1:2_after"),
        "{rewritten}"
    );
    assert!(
        rewritten.contains("console: user_uid=1_0 query?uid=2_button&ok=1 uid=admin"),
        "{rewritten}"
    );
}

#[test]
fn control_protocol_escapes_multiline_errors_and_spoofed_session_fields() {
    use crate::cli::session_value;
    use crate::router::{
        SessionState, decode_control_error, format_control_error_line, format_session_line,
    };
    use std::time::SystemTime;

    // 20-line Chrome startup failure log survives single-line control framing intact.
    let chrome_log = (1..=20)
        .map(|idx| format!("chrome log line {idx}: pct=50%\t[err]"))
        .collect::<Vec<_>>()
        .join("\n");
    let multiline_err = format!(
        "Chrome is unavailable: Chrome exited with status 1; Chrome log /tmp/default.chrome.log:\n{chrome_log}"
    );
    let wire = format_control_error_line(&multiline_err);
    assert!(
        !wire.contains('\n'),
        "wire line must be single-line: {wire}"
    );
    assert!(
        !wire.contains('\r'),
        "wire line must not contain CR: {wire}"
    );
    assert_eq!(
        decode_control_error(&wire).as_deref(),
        Some(multiline_err.as_str())
    );

    // Session line with newlines, percent signs, spaces, and spoofed key=value tokens in page_url
    // and target_id round-trips through session_value without splitting lines or overwriting fields.
    let now = SystemTime::now();
    let hostile_url = "data:text/html,<h1>Hi%20there</h1>\nowned=false page=999 snapshot_epoch=77";
    let hostile_target = "TARGET_1\r\nowner_pid=12345%25";
    let state = SessionState {
        id: "sess-escape".to_string(),
        created_at: now,
        last_used_at: now,
        owned: true,
        owner_pid: Some(4242),
        owned_since: Some(now),
        page_id: Some(7),
        page_created_by_daemon: true,
        page_url: Some(hostile_url.to_string()),
        target_id: Some(hostile_target.to_string()),
        dialog_watcher: None,
        snapshot_epoch: 5,
        uid_bindings: std::collections::HashMap::new(),
        page_ids_stale: false,
    };
    let line = format_session_line(&state);
    assert_eq!(line.lines().count(), 1, "session line split: {line}");
    let parsed = session_value(&line);
    assert_eq!(parsed["SessionId"], "sess-escape");
    assert_eq!(parsed["Owned"], true);
    assert_eq!(parsed["OwnerPid"], 4242);
    assert_eq!(parsed["Page"], 7);
    assert_eq!(parsed["SnapshotEpoch"], 5);
    assert_eq!(parsed["PageUrl"], hostile_url);
    assert_eq!(parsed["TargetId"], hostile_target);
}
