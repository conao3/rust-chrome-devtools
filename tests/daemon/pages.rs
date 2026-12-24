//! Which tab a session owns and which tab a tool runs on.

use crate::client::*;
use crate::harness::*;
use std::fs;
use std::os::unix::net::UnixStream;

#[test]
fn daemon_starts_mcp_with_page_id_routing_and_hides_page_id_schema() {
    let mut env = TestEnv::new("pageidflag");
    env.start_daemon();
    let args = fs::read_to_string(env.home.join("fake-mcp-args")).unwrap();
    assert!(args.contains("--pageIdRouting"), "args: {args}");

    let (ok, value, output) = env.run_json(&["mcp", "list-tools", "--profile", "default"]);
    assert!(ok, "mcp list-tools failed: {output}");
    let tools = value["Tools"].as_array().unwrap();
    let click = tools.iter().find(|tool| tool["name"] == "click").unwrap();
    let select_page = tools
        .iter()
        .find(|tool| tool["name"] == "select_page")
        .unwrap();
    assert!(
        click["inputSchema"]["properties"].get("pageId").is_none(),
        "output: {output}"
    );
    assert!(
        click["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry.as_str() != Some("pageId")),
        "output: {output}"
    );
    assert!(
        select_page["inputSchema"]["properties"]
            .get("pageId")
            .is_some(),
        "output: {output}"
    );
}

#[test]
fn session_tabs_keep_snapshot_state_independent() {
    let mut env = TestEnv::new("tabstate");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_page = selected_page_id(&tool_call(
        &mut first_stream,
        20,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    ));
    let second_page = selected_page_id(&tool_call(
        &mut second_stream,
        21,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    ));
    assert_ne!(first_page, second_page);

    let first_snapshot = tool_call(
        &mut first_stream,
        22,
        "take_snapshot",
        serde_json::json!({}),
    );
    let second_snapshot = tool_call(
        &mut second_stream,
        23,
        "take_snapshot",
        serde_json::json!({}),
    );
    assert!(content_text(&first_snapshot).contains(&format!("page={first_page}")));
    assert!(content_text(&second_snapshot).contains(&format!("page={second_page}")));
    let first_token = uid_token(&first_snapshot);
    let second_token = uid_token(&second_snapshot);

    let first_click = tool_call(
        &mut first_stream,
        24,
        "click",
        serde_json::json!({"uid": first_token}),
    );
    let second_click = tool_call(
        &mut second_stream,
        25,
        "click",
        serde_json::json!({"uid": second_token}),
    );
    assert_eq!(
        content_text(&first_click),
        format!("clicked page={first_page}")
    );
    assert_eq!(
        content_text(&second_click),
        format!("clicked page={second_page}")
    );
}

#[test]
fn list_pages_marks_the_calling_session_page() {
    let mut env = TestEnv::new("listpages");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_page = selected_page_id(&tool_call(
        &mut first_stream,
        30,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    ));
    let second_page = selected_page_id(&tool_call(
        &mut second_stream,
        31,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    ));

    let first_pages = tool_call(&mut first_stream, 32, "list_pages", serde_json::json!({}));
    let second_pages = tool_call(&mut second_stream, 33, "list_pages", serde_json::json!({}));
    assert_eq!(selected_page_id(&first_pages), first_page);
    assert_eq!(selected_page_id(&second_pages), second_page);
}

#[test]
fn select_page_changes_only_the_calling_session_target() {
    let mut env = TestEnv::new("selectpage");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    tool_call(
        &mut first_stream,
        40,
        "new_page",
        serde_json::json!({"url": "https://a.test/"}),
    );
    let second_page = selected_page_id(&tool_call(
        &mut second_stream,
        41,
        "new_page",
        serde_json::json!({"url": "https://b.test/"}),
    ));
    tool_call(
        &mut first_stream,
        42,
        "select_page",
        serde_json::json!({"pageId": 1}),
    );

    let first_snapshot = tool_call(
        &mut first_stream,
        43,
        "take_snapshot",
        serde_json::json!({}),
    );
    let second_snapshot = tool_call(
        &mut second_stream,
        44,
        "take_snapshot",
        serde_json::json!({}),
    );
    assert!(content_text(&first_snapshot).contains("page=1 "));
    assert!(content_text(&second_snapshot).contains(&format!("page={second_page}")));
}

#[test]
fn session_attach_sets_page_target() {
    let mut env = TestEnv::new("attachpage");
    env.start_daemon();
    let session = env.create_session();

    let mut control = env.connect();
    let attached = control_roundtrip(
        &mut control,
        &format!("session_attach session={session} page=1"),
    );
    assert_eq!(attached, format!("session={session} page=1"));

    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let snapshot = tool_call(&mut stream, 50, "take_snapshot", serde_json::json!({}));
    assert!(content_text(&snapshot).contains("page=1 "));
}

#[test]
fn page_scoped_call_with_non_object_arguments_is_refused() {
    let mut env = TestEnv::new("pageargs");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    for (index, arguments) in [
        serde_json::json!("not an object"),
        serde_json::json!(["pageId", 1]),
        serde_json::json!(null),
        serde_json::json!(7),
    ]
    .into_iter()
    .enumerate()
    {
        let id = 440 + index as u64;
        let response = raw_tool_call(
            &mut stream,
            serde_json::json!(id),
            "list_console_messages",
            arguments.clone(),
        );
        assert_eq!(
            response["id"],
            serde_json::json!(id),
            "response: {response}"
        );
        assert!(
            response["error"]["message"].is_string(),
            "expected a JSON-RPC error for arguments {arguments}: {response}"
        );
        assert!(
            response.get("result").is_none(),
            "page-scoped call with arguments {arguments} reached MCP: {response}"
        );
    }
    let fine = tool_call(
        &mut stream,
        449,
        "list_console_messages",
        serde_json::json!({}),
    );
    assert_eq!(content_text(&fine), "ok page=2");

    let upload = raw_tool_call(
        &mut stream,
        serde_json::json!(450),
        "upload_file",
        serde_json::json!("/tmp/upload.png"),
    );
    assert!(upload["error"]["message"].is_string(), "response: {upload}");
    let stderr = daemon_stderr(&env);
    assert_one_line(&stderr, "upload_file_start request=450 ");
    assert_one_line(&stderr, "upload_file_end request=450 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=450 session={session} page=none target=none"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=450 session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
}

pub(crate) fn screenshot_target(
    env: &TestEnv,
    stream: &mut UnixStream,
    id: u64,
    name: &str,
) -> String {
    let path = env.home.join(format!("{name}.png"));
    let response = tool_call(
        stream,
        id,
        "screenshot_quiet",
        serde_json::json!({"filePath": path.to_str().unwrap()}),
    );
    assert!(
        content_text(&response).contains("saved screenshot"),
        "response: {response}"
    );
    String::from_utf8(fs::read(&path).unwrap()).unwrap()
}

#[test]
fn two_sessions_with_the_same_url_keep_their_own_tab() {
    let mut env = TestEnv::new("sameurl");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    tool_call(
        &mut first_stream,
        300,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );
    tool_call(
        &mut second_stream,
        301,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );

    assert_eq!(
        screenshot_target(&env, &mut first_stream, 302, "first"),
        "FAKETARGET2"
    );
    assert_eq!(
        screenshot_target(&env, &mut second_stream, 303, "second"),
        "FAKETARGET3"
    );
    let key = tool_call(
        &mut first_stream,
        304,
        "dispatch_key",
        serde_json::json!({"key": "Escape"}),
    );
    assert!(
        content_text(&key).contains("dispatched key Escape"),
        "response: {key}"
    );
}

#[test]
fn select_page_pins_the_tab_among_tabs_with_the_same_url() {
    let mut env = TestEnv::new("selectsameurl");
    env.start_daemon();
    let owner = env.create_session();
    let other = env.create_session();
    let mut owner_stream = env.connect();
    let mut other_stream = env.connect();
    bind_stream(&mut owner_stream, &owner);
    bind_stream(&mut other_stream, &other);

    tool_call(
        &mut owner_stream,
        310,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );
    tool_call(
        &mut owner_stream,
        311,
        "new_page",
        serde_json::json!({"url": "https://same.test/"}),
    );

    for (id, page_id, expected) in [(312, 2, "FAKETARGET2"), (314, 3, "FAKETARGET3")] {
        tool_call(
            &mut other_stream,
            id,
            "select_page",
            serde_json::json!({"pageId": page_id}),
        );
        assert_eq!(
            screenshot_target(&env, &mut other_stream, id + 1, "selected"),
            expected
        );
    }
}

#[test]
fn session_keeps_its_tab_after_the_url_changes() {
    let mut env = TestEnv::new("urlchange");
    env.start_daemon();
    let owner = env.create_session();
    let other = env.create_session();
    let mut owner_stream = env.connect();
    let mut other_stream = env.connect();
    bind_stream(&mut owner_stream, &owner);
    bind_stream(&mut other_stream, &other);

    tool_call(
        &mut owner_stream,
        320,
        "new_page",
        serde_json::json!({"url": "https://before.test/"}),
    );
    env.devtools[0].navigate("FAKETARGET2", "https://after.test/#/redirected");

    assert_eq!(
        screenshot_target(&env, &mut owner_stream, 321, "owner"),
        "FAKETARGET2"
    );

    tool_call(
        &mut other_stream,
        322,
        "select_page",
        serde_json::json!({"pageId": 2}),
    );
    assert_eq!(
        screenshot_target(&env, &mut other_stream, 323, "other"),
        "FAKETARGET2"
    );

    let navigated = tool_call(
        &mut owner_stream,
        324,
        "goto",
        serde_json::json!({"url": "https://third.test/", "waitExpression": "window.__ready", "interval": 50}),
    );
    assert!(
        content_text(&navigated).contains("navigated to https://third.test/"),
        "response: {navigated}"
    );
    assert_eq!(
        screenshot_target(&env, &mut owner_stream, 325, "owner-after-goto"),
        "FAKETARGET2"
    );
}

#[test]
fn a_tool_with_a_page_id_argument_runs_on_the_session_page() {
    let mut env = TestEnv::new("pagescope");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let mut first_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    let mut second_stream = env.connect();
    bind_stream(&mut second_stream, &second);
    // Each session opens its tab; the second one leaves MCP's selected page on its own tab.
    tool_call(&mut first_stream, 1, "take_snapshot", serde_json::json!({}));
    tool_call(
        &mut second_stream,
        2,
        "take_snapshot",
        serde_json::json!({}),
    );
    // mock_network is in no list of the daemon: the pageId in its tools/list schema is enough.
    let response = tool_call(&mut first_stream, 3, "mock_network", serde_json::json!({}));
    assert_eq!(content_text(&response), "ok page=2", "response: {response}");
}

#[test]
fn select_page_is_error_does_not_rebind_session() {
    let mut env = TestEnv::new("selecterr");
    env.start_daemon();

    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let snap = tool_call(&mut stream, 1, "take_snapshot", serde_json::json!({}));
    let token = uid_token(&snap);
    let before = env.wait_session(&session, |state| state["Page"] == 2);
    assert_eq!(before["Page"], 2);
    assert_eq!(before["TargetId"], "FAKETARGET2");

    let failed_select = tool_call(
        &mut stream,
        2,
        "select_page",
        serde_json::json!({"pageId": 999}),
    );
    assert_eq!(failed_select["result"]["isError"], serde_json::json!(true));

    let after = env.wait_session(&session, |state| state["Page"] == 2);
    assert_eq!(after["Page"], 2);
    assert_eq!(after["TargetId"], "FAKETARGET2");

    let click = tool_call(&mut stream, 3, "click", serde_json::json!({"uid": token}));
    assert!(
        content_text(&click).contains("clicked page=2"),
        "click after failed select_page: {click}"
    );
}

#[test]
fn close_page_refuses_a_tab_of_another_session() {
    let mut env = TestEnv::new("closeforeign");
    env.start_daemon();
    let owner = env.create_session();
    let other = env.create_session();
    let mut owner_stream = env.connect();
    bind_stream(&mut owner_stream, &owner);
    let page = selected_page_id(&tool_call(
        &mut owner_stream,
        1,
        "new_page",
        serde_json::json!({"url": "https://closeforeign.test/"}),
    ));

    let mut other_stream = env.connect();
    bind_stream(&mut other_stream, &other);
    let refused = tool_call(
        &mut other_stream,
        2,
        "close_page",
        serde_json::json!({"pageId": page}),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(content_text(&refused).contains(&owner), "{refused}");

    // Selecting the tab first does not get around the refusal, with or without a pageId.
    tool_call(
        &mut other_stream,
        3,
        "select_page",
        serde_json::json!({"pageId": page}),
    );
    for arguments in [serde_json::json!({}), serde_json::json!({"pageId": page})] {
        let refused = tool_call(&mut other_stream, 4, "close_page", arguments);
        assert_eq!(refused["result"]["isError"], true, "{refused}");
    }
    let refused = tool_call(
        &mut other_stream,
        8,
        "close_page_quiet",
        serde_json::json!({}),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(content_text(&refused).contains(&owner), "{refused}");
    let pages = tool_call(&mut other_stream, 5, "list_pages", serde_json::json!({}));
    assert!(page_ids(&pages).contains(&page), "{pages}");

    let closed = tool_call(
        &mut owner_stream,
        6,
        "close_page",
        serde_json::json!({"pageId": page}),
    );
    assert_ne!(closed["result"]["isError"], true, "{closed}");
    let pages = tool_call(&mut other_stream, 7, "list_pages", serde_json::json!({}));
    assert!(!page_ids(&pages).contains(&page), "{pages}");
}
