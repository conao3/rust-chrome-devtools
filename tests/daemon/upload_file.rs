//! `upload_file` errors, logs and the CDP fallback.

use crate::client::*;
use crate::harness::*;
use std::fs;
use std::sync::Arc;
use std::thread;

#[test]
fn upload_file_error_returns_hint_by_default() {
    let mut env = TestEnv::new("uploaddefault");
    env.start_daemon();
    let session = env.create_session();
    let file = env.home.join("upload.png");
    fs::write(&file, b"png").unwrap();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let token = uid_token(&tool_call(
        &mut stream,
        85,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = tool_call(
        &mut stream,
        86,
        "upload_file",
        serde_json::json!({"uid": token, "filePath": file.to_str().unwrap()}),
    );
    assert_eq!(upload["result"]["isError"], serde_json::json!(true));
    let text = content_text(&upload);
    assert!(
        text.contains("could not accept the file directly")
            && text.contains("clicking it did not trigger a file chooser"),
        "expected original MCP error in response: {upload}"
    );
    assert!(
        text.contains("set_file_input"),
        "expected set_file_input hint in response: {upload}"
    );
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "expected no DOM.setFileInputFiles calls by default: {:?}",
        env.devtools[0].file_input_calls()
    );
    let stderr = fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default();
    assert_one_line(&stderr, "upload_file_start request=86 ");
    assert_one_line(&stderr, "upload_file_end request=86 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=86 session={session} page=2 target=FAKETARGET2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=86 session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
}

#[test]
fn upload_file_error_falls_back_to_cdp() {
    let mut env = TestEnv::new_with_upload_file_fallback("uploadfb");
    env.start_daemon();
    let session = env.create_session();
    let file = env.home.join("upload.png");
    fs::write(&file, b"png").unwrap();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let token = uid_token(&tool_call(
        &mut stream,
        85,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = tool_call(
        &mut stream,
        86,
        "upload_file",
        serde_json::json!({"uid": token, "filePath": file.to_str().unwrap()}),
    );
    assert_eq!(content_text(&upload), "uploaded file via CDP fallback");
    assert_eq!(
        env.devtools[0].file_input_calls(),
        vec![(
            "FAKETARGET2".to_string(),
            vec![file.to_str().unwrap().to_string()]
        )]
    );
    let stderr = fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default();
    assert_one_line(&stderr, "upload_file_start request=86 ");
    assert_one_line(&stderr, "upload_file_end request=86 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=86 session={session} page=2 target=FAKETARGET2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_fallback request=86 session={session} page=2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=86 session={session} outcome=fallback_ok"
        )),
        "stderr: {stderr}"
    );
}

#[test]
fn two_sessions_upload_file_default_returns_error_with_hint() {
    let mut env = TestEnv::new("upload2def");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let file_a = env.home.join("first.png");
    let file_b = env.home.join("second.png");
    fs::write(&file_a, b"a").unwrap();
    fs::write(&file_b, b"b").unwrap();

    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_token = uid_token(&tool_call(
        &mut first_stream,
        401,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let second_token = uid_token(&tool_call(
        &mut second_stream,
        402,
        "take_snapshot",
        serde_json::json!({}),
    ));

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let path_a = file_a.to_str().unwrap().to_string();
    let path_b = file_b.to_str().unwrap().to_string();

    let h1 = thread::spawn(move || {
        b1.wait();
        tool_call(
            &mut first_stream,
            403,
            "upload_file",
            serde_json::json!({"uid": first_token, "filePath": path_a}),
        )
    });
    let h2 = thread::spawn(move || {
        b2.wait();
        tool_call(
            &mut second_stream,
            404,
            "upload_file",
            serde_json::json!({"uid": second_token, "filePath": path_b}),
        )
    });

    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();
    for response in [&r1, &r2] {
        assert_eq!(response["result"]["isError"], serde_json::json!(true));
        let text = content_text(response);
        assert!(
            text.contains("could not accept the file directly") && text.contains("set_file_input"),
            "response: {response}"
        );
    }
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "expected no DOM.setFileInputFiles calls: {:?}",
        env.devtools[0].file_input_calls()
    );
}

#[test]
fn two_sessions_upload_file_fallback_enabled_targets_own_page() {
    let mut env = TestEnv::new_with_upload_file_fallback("upload2fb");
    env.start_daemon();
    let first = env.create_session();
    let second = env.create_session();
    let file_a = env.home.join("first.png");
    let file_b = env.home.join("second.png");
    fs::write(&file_a, b"a").unwrap();
    fs::write(&file_b, b"b").unwrap();

    let mut first_stream = env.connect();
    let mut second_stream = env.connect();
    bind_stream(&mut first_stream, &first);
    bind_stream(&mut second_stream, &second);

    let first_token = uid_token(&tool_call(
        &mut first_stream,
        411,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let second_token = uid_token(&tool_call(
        &mut second_stream,
        412,
        "take_snapshot",
        serde_json::json!({}),
    ));

    let first_target = env.wait_session(&first, |state| state["TargetId"].is_string())["TargetId"]
        .as_str()
        .unwrap()
        .to_string();
    let second_target =
        env.wait_session(&second, |state| state["TargetId"].is_string())["TargetId"]
            .as_str()
            .unwrap()
            .to_string();
    assert_ne!(first_target, second_target);

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b1 = Arc::clone(&barrier);
    let b2 = Arc::clone(&barrier);
    let path_a = file_a.to_str().unwrap().to_string();
    let path_b = file_b.to_str().unwrap().to_string();
    let path_a_expected = path_a.clone();
    let path_b_expected = path_b.clone();

    let h1 = thread::spawn(move || {
        b1.wait();
        tool_call(
            &mut first_stream,
            413,
            "upload_file",
            serde_json::json!({"uid": first_token, "filePath": path_a}),
        )
    });
    let h2 = thread::spawn(move || {
        b2.wait();
        tool_call(
            &mut second_stream,
            414,
            "upload_file",
            serde_json::json!({"uid": second_token, "filePath": path_b}),
        )
    });

    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();
    assert_eq!(content_text(&r1), "uploaded file via CDP fallback");
    assert_eq!(content_text(&r2), "uploaded file via CDP fallback");

    let calls = env.devtools[0].file_input_calls();
    assert_eq!(calls.len(), 2, "calls: {calls:?}");
    assert!(
        calls.contains(&(first_target.clone(), vec![path_a_expected])),
        "missing first session call on {first_target}: {calls:?}"
    );
    assert!(
        calls.contains(&(second_target.clone(), vec![path_b_expected])),
        "missing second session call on {second_target}: {calls:?}"
    );
}

#[test]
fn upload_file_fallback_enabled_unknown_target_fails_without_cdp_call() {
    let mut env = TestEnv::new_with_upload_file_fallback("uploadunk");
    env.start_daemon();
    let session = env.create_session();
    let file = env.home.join("upload.png");
    fs::write(&file, b"png").unwrap();

    env.devtools[0].remove_target("FAKETARGET1");
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    tool_call(
        &mut stream,
        420,
        "select_page",
        serde_json::json!({"pageId": 1}),
    );
    let session_state = env.wait_session(&session, |state| state["Page"] == 1);
    assert!(
        session_state["TargetId"].is_null(),
        "expected unresolved target for session: {session_state}"
    );

    // A second session keeps its own page open, so a live target the fallback could wrongly use
    // exists while the first session's target is unknown.
    let other = env.create_session();
    let mut other_stream = env.connect();
    bind_stream(&mut other_stream, &other);
    tool_call(
        &mut other_stream,
        430,
        "take_snapshot",
        serde_json::json!({}),
    );
    let other_target = env.wait_session(&other, |state| state["TargetId"].is_string())["TargetId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        env.devtools[0].target_ids().contains(&other_target),
        "expected the other session's target to stay live: {:?}",
        env.devtools[0].target_ids()
    );

    let token = uid_token(&tool_call(
        &mut stream,
        421,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = tool_call(
        &mut stream,
        422,
        "upload_file",
        serde_json::json!({"uid": token, "filePath": file.to_str().unwrap()}),
    );
    let calls = env.devtools[0].file_input_calls();
    assert!(
        !calls.iter().any(|(target, _)| target == &other_target),
        "expected no DOM.setFileInputFiles call on the other session's target {other_target}: {calls:?}"
    );
    assert!(
        calls.is_empty(),
        "expected no DOM.setFileInputFiles calls when target is unknown: {calls:?}"
    );
    assert_eq!(upload["result"]["isError"], serde_json::json!(true));
    let stderr = fs::read_to_string(env.home.join("daemon.stderr")).unwrap_or_default();
    assert_one_line(&stderr, "upload_file_start request=422 ");
    assert_one_line(&stderr, "upload_file_end request=422 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=422 session={session} page=1 target=none"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_fallback_failed request=422 session={session} page=1"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=422 session={session} outcome=fallback_failed"
        )),
        "stderr: {stderr}"
    );
}

#[test]
fn upload_file_without_bound_session_logs_start_and_end() {
    let mut env = TestEnv::new("uploadunbound");
    env.start_daemon();
    let mut stream = env.connect();
    let upload = tool_call(
        &mut stream,
        460,
        "upload_file",
        serde_json::json!({"uid": "u:x", "filePath": "/tmp/upload.png"}),
    );
    assert!(upload["error"]["message"].is_string(), "response: {upload}");
    let stderr = daemon_stderr(&env);
    assert_one_line(&stderr, "upload_file_start request=460 ");
    assert_one_line(&stderr, "upload_file_end request=460 ");
    assert!(
        stderr.contains("upload_file_start request=460 session=none page=none target=none"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("upload_file_end request=460 session=none outcome=error"),
        "stderr: {stderr}"
    );
}

#[test]
fn upload_file_logs_start_and_end_when_session_page_fails() {
    let mut env = TestEnv::new_with_transient_mcp_timeout("uploadnopage", 1, 5, "new_page", 2);
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let upload = tool_call(
        &mut stream,
        470,
        "upload_file",
        serde_json::json!({"uid": "u:x", "filePath": "/tmp/upload.png"}),
    );
    assert!(upload["error"]["message"].is_string(), "response: {upload}");
    let stderr = daemon_stderr(&env);
    assert_one_line(&stderr, "upload_file_start request=470 ");
    assert_one_line(&stderr, "upload_file_end request=470 ");
    assert!(
        stderr.contains(&format!(
            "upload_file_start request=470 session={session} page=none target=none"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request=470 session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "calls: {:?}",
        env.devtools[0].file_input_calls()
    );
}

#[test]
fn upload_file_request_id_stays_on_one_log_line() {
    let mut env = TestEnv::new("uploadlogid");
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let forged = "upload_file_end request=1 session=forged outcome=ok";
    let id = format!("r1\n{forged}\r\u{2028}{forged}");
    let token = uid_token(&tool_call(
        &mut stream,
        480,
        "take_snapshot",
        serde_json::json!({}),
    ));
    let upload = raw_tool_call(
        &mut stream,
        serde_json::json!(id),
        "upload_file",
        serde_json::json!({"uid": token, "filePath": "/tmp/upload.png"}),
    );
    assert_eq!(upload["id"], serde_json::json!(id), "response: {upload}");
    let stderr = daemon_stderr(&env);
    let escaped_id = format!("\"r1\\n{forged}\\r\\u{{2028}}{forged}\"");
    assert_one_line(&stderr, &format!("upload_file_start request={escaped_id} "));
    assert_one_line(&stderr, &format!("upload_file_end request={escaped_id} "));
    assert!(
        stderr.contains(&format!(
            "upload_file_start request={escaped_id} session={session} page=2 target=FAKETARGET2"
        )),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "upload_file_end request={escaped_id} session={session} outcome=error"
        )),
        "stderr: {stderr}"
    );
    for line in stderr.split(['\n', '\r', '\u{2028}']) {
        assert!(
            !line.starts_with(forged),
            "a request value started a log line: {stderr:?}"
        );
    }
}

#[test]
fn upload_file_fallback_rejects_paths_outside_allowed_roots_and_socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mut env = TestEnv::new_with_upload_file_fallback("uploadsec");
    env.start_daemon();

    let daemon_dir_mode = fs::symlink_metadata(env.home.join(".cache/chrome-devtools/daemons"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(daemon_dir_mode, 0o700);
    let socket_mode = fs::symlink_metadata(env.socket_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(socket_mode, 0o600);

    let session = env.create_session();
    let outside_link = env.home.join("hosts-link.txt");
    std::os::unix::fs::symlink("/etc/hosts", &outside_link).unwrap();
    let subdir = env.home.join("upload-dir");
    fs::create_dir_all(&subdir).unwrap();

    let mut stream = env.connect();
    bind_stream(&mut stream, &session);
    let token = uid_token(&tool_call(
        &mut stream,
        90,
        "take_snapshot",
        serde_json::json!({}),
    ));

    for (id, bad_path) in [
        (91, "/etc/hosts".to_string()),
        (92, "relative/file.png".to_string()),
        (93, subdir.to_str().unwrap().to_string()),
        (94, outside_link.to_str().unwrap().to_string()),
    ] {
        let upload = tool_call(
            &mut stream,
            id,
            "upload_file",
            serde_json::json!({"uid": token, "filePath": bad_path}),
        );
        assert_eq!(
            upload["result"]["isError"],
            serde_json::json!(true),
            "expected error for {bad_path}: {upload}"
        );
    }
    assert!(
        env.devtools[0].file_input_calls().is_empty(),
        "DOM.setFileInputFiles must not be invoked for disallowed paths: {:?}",
        env.devtools[0].file_input_calls()
    );
}
