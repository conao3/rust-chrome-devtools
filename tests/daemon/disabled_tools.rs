//! The `disabled_tools` filter.

use crate::client::*;
use crate::harness::*;
use std::fs;

pub(crate) fn write_disabled_tools_config(env: &TestEnv, disabled_tools: &str) {
    fs::write(
        env.home.join(".config/chrome-devtools/config.toml"),
        format!("[[profiles]]\nname = \"default\"\ndisabled_tools = {disabled_tools:?}\n"),
    )
    .unwrap();
}

pub(crate) fn listed_tool_names(response: &serde_json::Value) -> Vec<String> {
    response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect()
}

pub(crate) fn daemon_status_json(env: &TestEnv) -> serde_json::Value {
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
