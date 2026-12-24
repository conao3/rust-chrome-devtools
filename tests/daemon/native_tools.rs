//! Daemon-native tools over CDP.

use crate::client::*;
use crate::harness::*;
use crate::real_chrome::*;
use std::fs;
use std::time::Duration;

#[test]
fn goto_and_wait_failures_report_the_page_state() {
    let mut env = TestEnv::new("waitdiag");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let goto = tool_error_text(&tool_call(
        &mut stream,
        500,
        "goto",
        serde_json::json!({"url": "https://slow.test/", "waitExpression": "window.__never", "timeout": 300, "interval": 50}),
    ));
    assert!(
        goto.contains("goto timed out after 300ms while waiting for window.__never")
            && goto.contains("current url: https://slow.test/")
            && goto.contains("title: \"Fake Title\"")
            && goto.contains("condition evaluated to: false"),
        "message: {goto}"
    );

    let wait = tool_error_text(&tool_call(
        &mut stream,
        501,
        "wait_for_js",
        serde_json::json!({"expression": "window.__never", "timeout": 300, "interval": 50}),
    ));
    assert!(
        wait.contains("wait_for_js timed out after 300ms")
            && wait.contains("current url: https://slow.test/"),
        "message: {wait}"
    );
}

#[test]
fn native_tools_run_via_cdp_without_mcp() {
    let mut env = TestEnv::new("nativetools");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let navigated = tool_call(
        &mut stream,
        198,
        "goto",
        serde_json::json!({
            "url": "https://navigated.test/",
            "waitExpression": "window.__ready",
            "interval": 50
        }),
    );
    assert!(
        content_text(&navigated).contains("navigated to https://navigated.test/"),
        "response: {navigated}"
    );
    let session_state = env.wait_session(&session, |state| state["Page"] == 2);
    assert!(
        session_state["PageCreatedByDaemon"] == true,
        "fresh native call did not allocate a session page: {session_state}"
    );
    assert!(
        session_state["PageUrl"] == "https://navigated.test/",
        "native navigation URL was not recorded: {session_state}"
    );

    let screenshot_path = env.home.join("quiet.png");
    let screenshot = tool_call(
        &mut stream,
        199,
        "screenshot_quiet",
        serde_json::json!({"filePath": screenshot_path.to_str().unwrap()}),
    );
    assert!(
        content_text(&screenshot).contains("saved screenshot"),
        "response: {screenshot}"
    );
    assert_eq!(fs::read(&screenshot_path).unwrap(), b"FAKETARGET2");

    let ready = tool_call(
        &mut stream,
        200,
        "wait_for_js",
        serde_json::json!({"expression": "window.__ready", "interval": 50}),
    );
    assert!(
        content_text(&ready).contains("condition became truthy"),
        "response: {ready}"
    );

    let timeout = tool_call(
        &mut stream,
        201,
        "wait_for_js",
        serde_json::json!({"expression": "window.__never", "timeout": 300, "interval": 50}),
    );
    assert_eq!(timeout["result"]["isError"], serde_json::json!(true));
    assert!(
        content_text(&timeout).contains("timed out"),
        "response: {timeout}"
    );

    let clicked = tool_call(
        &mut stream,
        202,
        "click_selector",
        serde_json::json!({"selector": "#btn"}),
    );
    assert!(
        content_text(&clicked).contains("clicked #btn at (100, 200)"),
        "response: {clicked}"
    );

    let clicked_at = tool_call(
        &mut stream,
        203,
        "click_at",
        serde_json::json!({"x": 10, "y": 20}),
    );
    assert!(
        content_text(&clicked_at).contains("clicked at (10, 20)"),
        "response: {clicked_at}"
    );

    let key = tool_call(
        &mut stream,
        204,
        "dispatch_key",
        serde_json::json!({"key": "Escape"}),
    );
    assert!(
        content_text(&key).contains("dispatched key Escape"),
        "response: {key}"
    );
}

#[test]
fn tools_list_includes_native_tools() {
    let mut env = TestEnv::new("nativelist");
    env.start_daemon();
    let mut stream = env.connect();
    let response = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 210, "method": "tools/list", "params": {}}),
    );
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for native in [
        "goto",
        "screenshot_quiet",
        "wait_for_js",
        "click_at",
        "click_selector",
        "dispatch_key",
    ] {
        assert!(names.contains(&native), "missing {native} in {names:?}");
    }
}

#[test]
fn evaluate_script_runs_on_the_daemon_and_uid_args_still_reach_mcp() {
    let mut env = TestEnv::new("nativeeval");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    // The fake CDP answers the page-side JSON.stringify wrapper with the string "false"; the fake
    // MCP would answer "evaluated page=...".
    let eval = tool_call(
        &mut stream,
        700,
        "evaluate_script",
        serde_json::json!({"function": "() => false", "waitForStableDom": false}),
    );
    assert_eq!(
        content_text(&eval),
        "Script ran on page and returned:\n```json\nfalse\n```",
        "{eval}"
    );

    let missing = tool_error_text(&tool_call(
        &mut stream,
        701,
        "evaluate_script",
        serde_json::json!({}),
    ));
    assert!(
        missing.contains("Specify exactly one of function or sourcePath."),
        "{missing}"
    );

    let reload = tool_error_text(&tool_call(
        &mut stream,
        702,
        "navigate_page",
        serde_json::json!({"type": "reload", "handleBeforeUnload": "dismiss"}),
    ));
    assert!(reload.contains("handleBeforeUnload"), "{reload}");

    let list = json_roundtrip(
        &mut stream,
        serde_json::json!({"jsonrpc": "2.0", "id": 703, "method": "tools/list", "params": {}}),
    );
    let tools = list["result"]["tools"].as_array().unwrap();
    let evaluate: Vec<_> = tools
        .iter()
        .filter(|tool| tool["name"] == "evaluate_script")
        .collect();
    assert_eq!(evaluate.len(), 1, "{list}");
    assert!(
        evaluate[0]["description"]
            .as_str()
            .unwrap()
            .starts_with("Daemon-native"),
        "{list}"
    );
    assert!(!daemon_stderr(&env).contains("evaluated page="));
}

#[test]
fn fake_devtools_exercises_dialog_watcher_and_six_native_tools_without_chrome() {
    let mut env = TestEnv::new("native6_dialog");
    env.start_daemon();
    let session = env.create_session();

    // 1. navigate_page (url + initScript, second url, back, forward, reload).
    let (ok, batch, out) = env.run_json(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        &session,
        "--steps",
        r#"[{"Type":"tool","Name":"navigate_page","Label":"nav1","Args":{"url":"https://one.test/","initScript":"window.__boot = 1;"}},{"Type":"tool","Name":"navigate_page","Label":"nav2","Args":{"url":"https://two.test/"}},{"Type":"tool","Name":"navigate_page","Label":"back","Args":{"type":"back"}},{"Type":"tool","Name":"navigate_page","Label":"fwd","Args":{"type":"forward"}},{"Type":"tool","Name":"navigate_page","Label":"reload","Args":{"type":"reload","ignoreCache":true}}]"#,
    ]);
    assert!(ok, "navigate_page batch failed: {out}");
    let steps = batch["Steps"].as_array().unwrap();
    assert!(
        steps[0]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully navigated to https://one.test/."),
        "{steps:?}"
    );
    assert!(
        steps[2]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully navigated back to https://one.test/."),
        "{steps:?}"
    );
    assert!(
        steps[3]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully navigated forward to https://two.test/."),
        "{steps:?}"
    );
    assert!(
        steps[4]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Successfully reloaded the page."),
        "{steps:?}"
    );
    {
        let st = env.devtools[0].state.lock().unwrap();
        assert_eq!(st.init_scripts, vec!["window.__boot = 1;".to_string()]);
        assert_eq!(st.removed_init_scripts, vec!["fake-init-1".to_string()]);
        assert_eq!(st.reloads, vec![true]);
    }

    // Read the session's pinned target_id from list-sessions.
    let (ok, listed, out) = env.run_json(&["session", "list-sessions", "--profile", "default"]);
    assert!(ok, "list-sessions failed: {out}");
    let target_id = listed["Sessions"][0]["TargetId"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. DialogWatcher automatically accepts alert/beforeunload and dismisses confirm/prompt.
    wait_until(
        Duration::from_secs(3),
        || format!("DialogWatcher never subscribed on target {target_id}"),
        || env.devtools[0].dialog_watcher_count() > 0,
    );
    for kind in ["alert", "confirm", "prompt", "beforeunload"] {
        env.devtools[0].queue_dialog(&target_id, kind);
    }

    wait_until(
        Duration::from_secs(3),
        || {
            format!(
                "DialogWatcher handled only {:?}",
                env.devtools[0].handled_dialogs()
            )
        },
        || env.devtools[0].handled_dialogs().len() >= 4,
    );
    assert_eq!(
        env.devtools[0].handled_dialogs(),
        vec![
            (target_id.clone(), true),
            (target_id.clone(), false),
            (target_id.clone(), false),
            (target_id.clone(), true),
        ]
    );

    // 3. list_clickables, click_text, print_pdf_quiet, and evaluate_script (format=script, sourcePath, filePath).
    let script_source_path = env.home.join("eval-input.js");
    fs::write(&script_source_path, "({ scriptMode: true, answer: 42 })").unwrap();
    let script_out_stem = env.home.join("eval-output.txt");
    let expected_script_json = env.home.join("eval-output.json");
    let pdf_path = env.home.join("page.pdf");

    let tool_steps = serde_json::json!([
        {
            "Type": "tool",
            "Name": "list_clickables",
            "Label": "list",
            "Args": { "filter": "order" }
        },
        {
            "Type": "tool",
            "Name": "click_text",
            "Label": "click",
            "Args": { "text": "Place Order", "exact": true }
        },
        {
            "Type": "tool",
            "Name": "print_pdf_quiet",
            "Label": "pdf",
            "Args": { "filePath": pdf_path, "landscape": true, "scale": 1.2 }
        },
        {
            "Type": "tool",
            "Name": "evaluate_script",
            "Label": "eval",
            "Args": {
                "sourcePath": script_source_path,
                "format": "script",
                "filePath": script_out_stem,
                "waitForStableDom": false
            }
        },
        {
            "Type": "tool",
            "Name": "close_page_quiet",
            "Label": "close",
            "Args": {}
        }
    ]);
    let (ok, batch2, out2) = env.run_json(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        &session,
        "--steps",
        &tool_steps.to_string(),
    ]);
    assert!(ok, "native tools batch failed: {out2}");
    let s2 = batch2["Steps"].as_array().unwrap();
    assert!(
        s2[0]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("1. [button] \"Place Order\""),
        "{s2:?}"
    );
    assert!(
        s2[1]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("clicked \"Place Order\" at (42, 84)"),
        "{s2:?}"
    );
    assert_eq!(fs::read(&pdf_path).unwrap(), b"%PDF-1.4 fake-pdf\n");
    assert_eq!(
        fs::read_to_string(&expected_script_json).unwrap(),
        "{\"scriptMode\":true,\"answer\":42}"
    );
    assert!(
        s2[4]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("closed page target {target_id}")),
        "{s2:?}"
    );
    assert!(
        !env.devtools[0].target_ids().contains(&target_id),
        "close_page_quiet should remove target from FakeDevTools"
    );
}
