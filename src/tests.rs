use crate::batch::*;
use crate::cdp::*;
use crate::cli::*;
use crate::config::*;
use crate::daemon::*;
use crate::display::*;
use crate::lock::*;
use crate::router::*;
use crate::tool_filter::*;
use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

#[test]
fn parse_config_accepts_single_minimal_profile() {
    let config = parse_config("[[profiles]]\nname = \"default\"\n").unwrap();
    assert_eq!(config.profiles.len(), 1);
    let profile = &config.profiles[0];
    assert_eq!(profile.name, "default");
    assert_eq!(
        profile.user_data_dir,
        "~/.config/chrome-devtools/profiles/default"
    );
}

#[test]
fn parse_config_accepts_explicit_user_data_dir() {
    let config =
        parse_config("[[profiles]]\nname = \"work\"\nuser_data_dir = \"/tmp/work\"\n").unwrap();
    assert_eq!(config.profiles[0].user_data_dir, "/tmp/work");
}

#[test]
fn parse_config_reads_wayland_display() {
    let config = parse_config(
        "[[profiles]]\nname = \"wl\"\nwayland_display = \"/run/user/1000/sellaite-chrome/wayland-0\"\n\n[[profiles]]\nname = \"plain\"\n",
    )
    .unwrap();
    assert_eq!(
        config.profiles[0].wayland_display.as_deref(),
        Some("/run/user/1000/sellaite-chrome/wayland-0")
    );
    assert_eq!(config.profiles[1].wayland_display, None);
}

#[test]
fn parse_config_rejects_unquoted_wayland_display() {
    let error = parse_config("[[profiles]]\nname = \"wl\"\nwayland_display = /tmp/wayland-1\n")
        .unwrap_err();
    assert!(error.contains("line 3: expected quoted string"), "{error}");
}

#[test]
fn parse_config_still_rejects_unknown_profile_keys() {
    let error = parse_config("[[profiles]]\nname = \"wl\"\ndisplay = \":1\"\n").unwrap_err();
    assert!(error.contains("unknown profile key: display"), "{error}");
}

#[test]
fn parse_config_ignores_deprecated_port_field() {
    let config = parse_config("[[profiles]]\nname = \"legacy\"\nport = 9222\n").unwrap();
    assert_eq!(config.profiles[0].name, "legacy");
}

#[test]
fn parse_config_accepts_multiple_profiles_with_comments() {
    let toml = "
        # leading comment
        [[profiles]]
        name = \"a\"

        [[profiles]]
        name = \"b\"
    ";
    let config = parse_config(toml).unwrap();
    let names: Vec<_> = config
        .profiles
        .iter()
        .map(|profile| &profile.name)
        .collect();
    assert_eq!(names, vec!["a", "b"]);
}

#[test]
fn parse_config_rejects_empty_config() {
    assert!(parse_config("").is_err());
}

#[test]
fn parse_config_rejects_duplicate_profile_names() {
    let toml = "[[profiles]]\nname = \"a\"\n[[profiles]]\nname = \"a\"\n";
    let error = parse_config(toml).unwrap_err();
    assert!(error.contains("duplicate profile name"));
}

#[test]
fn parse_config_rejects_field_outside_profile_block() {
    assert!(parse_config("name = \"x\"\n").is_err());
}

#[test]
fn parse_config_rejects_unknown_key() {
    let toml = "[[profiles]]\nname = \"a\"\nweird = \"x\"\n";
    assert!(parse_config(toml).is_err());
}

#[test]
fn parse_config_rejects_unsafe_names_and_runtime_aliases() {
    for name in [
        "",
        ".",
        "..",
        "../other",
        "/absolute",
        r"other\\local",
        r"line\nbreak",
        " name",
    ] {
        let input = format!("[[profiles]]\nname = \"{name}\"\n");
        let error = parse_config(&input).unwrap_err();
        assert!(error.contains("line 2: invalid profile name"), "{error}");
    }

    let input = "[[profiles]]\nname = \"work.v2\"\n[[profiles]]\nname = \"work_v2\"\n";
    let error = parse_config(input).unwrap_err();
    assert!(error.contains("same runtime filename"), "{error}");
    assert!(parse_config("[[profiles]]\nname = \"work.v2\"\n").is_ok());
}

#[test]
fn runtime_records_reject_zero_and_out_of_range_values() {
    assert_eq!(parse_lock_pid("pid=0\n"), None);
    assert_eq!(parse_lock_pid("pid=2147483648\n"), None);
    assert_eq!(parse_runtime_port("0"), None);
    assert_eq!(parse_runtime_port("65536"), None);
    assert_eq!(parse_runtime_port(" 65535\n"), Some(65535));
}

#[test]
fn parse_toml_string_handles_escapes() {
    assert_eq!(
        parse_toml_string("\"line\\nbreak\"", 1).unwrap(),
        "line\nbreak"
    );
    assert_eq!(parse_toml_string("\"a\\\\b\"", 1).unwrap(), "a\\b");
    assert_eq!(parse_toml_string("\"a\\\"b\"", 1).unwrap(), "a\"b");
}

#[test]
fn parse_toml_string_rejects_unquoted() {
    assert!(parse_toml_string("foo", 1).is_err());
}

#[test]
fn parse_toml_string_rejects_unknown_escape() {
    assert!(parse_toml_string("\"\\q\"", 1).is_err());
}

#[test]
fn safe_lock_name_keeps_allowed_characters() {
    assert_eq!(safe_lock_name("abc_def-123"), "abc_def-123");
}

#[test]
fn safe_lock_name_replaces_disallowed_characters() {
    assert_eq!(safe_lock_name("a/b c.d"), "a_b_c_d");
}

#[test]
fn parse_lock_pid_extracts_pid_line() {
    assert_eq!(parse_lock_pid("pid=4242\nprofile=default\n"), Some(4242));
    assert_eq!(parse_lock_pid("profile=default\npid=7\n"), Some(7));
    assert_eq!(parse_lock_pid("pid=4242\\nprofile=default\n"), Some(4242));
}

#[test]
fn acquire_profile_lock_writes_multiline_record_and_detects_pid_reuse() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let cache_root = env::temp_dir().join(format!("cdt-lock-unit-{}-{nonce}", std::process::id()));
    let profile = Profile {
        name: "default".to_string(),
        user_data_dir: "/tmp/unused".to_string(),
        wayland_display: None,
        disabled_tools: None,
    };
    let lock = acquire_profile_lock_in(&cache_root, &profile).unwrap();
    let lock_path = profile_lock_path_in(&cache_root, &profile);
    let content = std::fs::read_to_string(&lock_path).unwrap();
    assert!(
        !content.contains("\\n"),
        "lock file contained literal backslash-n: {content:?}"
    );
    let pid = parse_lock_pid(&content).expect("lock file PID must parse");
    assert_eq!(pid, std::process::id());
    assert!(lock_owner_alive(&content, pid));
    assert!(!lock_owner_alive(
        &format!("pid={pid}\nstart_token=bogus-start-token\nprofile=default\n"),
        pid
    ));
    drop(lock);
    assert!(!lock_path.exists());
    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn parse_proc_stat_start_token_handles_comm_with_spaces_and_parens() {
    let stat = "1234 (chrome ) worker) S 1 1234 1234 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 987654321 1000 100";
    assert_eq!(
        parse_proc_stat_start_token(stat).as_deref(),
        Some("987654321")
    );
}

#[test]
fn home_dir_from_rejects_missing_or_empty_values_and_atomic_config_write_preserves_existing() {
    use std::ffi::OsStr;
    assert!(home_dir_from(None).is_err());
    assert!(home_dir_from(Some(OsStr::new(""))).is_err());
    assert_eq!(
        home_dir_from(Some(OsStr::new("/tmp/home"))).unwrap(),
        PathBuf::from("/tmp/home")
    );

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = env::temp_dir().join(format!("cdt-cfg-unit-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let config_file = root.join("config.toml");
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let target = config_file.clone();
            std::thread::spawn(move || {
                write_default_config_atomically(&target, &default_config_content()).unwrap();
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    let written = std::fs::read_to_string(&config_file).unwrap();
    assert_eq!(written, default_config_content());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn parse_lock_pid_returns_none_without_pid() {
    assert_eq!(parse_lock_pid("profile=default\n"), None);
}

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
fn set_page_drops_target_id_when_the_page_changes() {
    let mut registry = SessionRegistry::default();
    let session = registry.create();
    registry
        .set_page(&session.id, 1, true, Some("about:blank".to_string()))
        .unwrap();
    registry.set_target_id(&session.id, Some("TARGET1".to_string()));
    assert_eq!(
        registry.sessions[&session.id].target_id.as_deref(),
        Some("TARGET1")
    );

    // Re-recording the same page keeps the target id (the case where goto only navigated within the
    // page).
    registry
        .set_page(
            &session.id,
            1,
            true,
            Some("https://example.com/".to_string()),
        )
        .unwrap();
    assert_eq!(
        registry.sessions[&session.id].target_id.as_deref(),
        Some("TARGET1")
    );

    // Moving to another page invalidates the target id.
    registry.set_page(&session.id, 2, false, None).unwrap();
    assert_eq!(registry.sessions[&session.id].target_id, None);
}

#[test]
fn clear_page_drops_target_id() {
    let mut registry = SessionRegistry::default();
    let session = registry.create();
    registry
        .set_page(&session.id, 1, true, Some("about:blank".to_string()))
        .unwrap();
    registry.set_target_id(&session.id, Some("TARGET1".to_string()));
    registry.clear_page(&session.id);
    assert_eq!(registry.sessions[&session.id].target_id, None);
}

#[test]
fn allowed_input_path_requires_an_existing_file_under_home_or_temp() {
    let dir = std::env::temp_dir().join(format!("cdt-input-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("resume.pdf");
    std::fs::write(&file, b"%PDF-1.7\n").unwrap();

    let resolved = crate::cdp::allowed_input_path(&file).unwrap();
    assert!(resolved.is_absolute());

    assert!(crate::cdp::allowed_input_path(std::path::Path::new("resume.pdf")).is_err());
    assert!(crate::cdp::allowed_input_path(&dir).is_err());
    assert!(crate::cdp::allowed_input_path(std::path::Path::new("/etc/hosts")).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parse_cdp_value_reads_deeply_nested_json() {
    // serde_json stops at 128 levels of nesting by default. CDP responses from pages with deep DOMs
    // exceed that, so check they can be read with the limit lifted.
    let depth = 512;
    let mut text = String::new();
    for _ in 0..depth {
        text.push('[');
    }
    for _ in 0..depth {
        text.push(']');
    }

    let value = crate::cdp::parse_cdp_value(&text, "test payload").unwrap();

    let mut current = &value;
    let mut nesting = 1;
    while let Some(inner) = current.as_array().and_then(|items| items.first()) {
        nesting += 1;
        current = inner;
    }
    assert_eq!(nesting, depth);
}

#[test]
fn parse_cdp_value_reports_what_failed() {
    let error = crate::cdp::parse_cdp_value("{", "CDP response").unwrap_err();
    assert!(
        error.starts_with("failed to parse CDP response: "),
        "{error}"
    );
}

#[test]
fn dialog_accepts_only_navigation_and_alerts() {
    // beforeunload is let through because the agent triggered it intending to navigate. alert has
    // no option other than closing. confirm / prompt can change page state, so they are not
    // accepted.
    assert!(crate::cdp::dialog_accepts("beforeunload"));
    assert!(crate::cdp::dialog_accepts("alert"));
    assert!(!crate::cdp::dialog_accepts("confirm"));
    assert!(!crate::cdp::dialog_accepts("prompt"));
    assert!(!crate::cdp::dialog_accepts("unknown"));
}

#[test]
fn session_without_a_watcher_reports_no_dialog_watch() {
    let mut registry = crate::router::SessionRegistry::default();
    let session = registry.create();

    registry.set_target_id(&session.id, Some("TAB-A".to_string()));

    assert!(!registry.watches_dialogs(&session.id, "TAB-A"));
    assert!(!registry.watches_dialogs(&session.id, "TAB-B"));
}

#[test]
fn generate_session_id_produces_unique_ids() {
    let mut ids = std::collections::HashSet::new();
    for _ in 0..100 {
        assert!(ids.insert(generate_session_id()));
    }
}

#[test]
fn session_registry_create_and_list() {
    let mut registry = SessionRegistry::default();
    let first = registry.create();
    let second = registry.create();
    assert_ne!(first.id, second.id);
    let listed = registry.list();
    assert_eq!(listed.len(), 2);
    assert!(listed[0].created_at <= listed[1].created_at);
}

#[test]
fn session_registry_close_removes_known_and_errors_on_unknown() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    assert!(registry.close(&state.id).is_ok());
    assert!(registry.list().is_empty());
    let error = registry.close("sess-missing").unwrap_err();
    assert!(error.contains("unknown session"));
}

#[test]
fn session_registry_close_rejects_owned_session() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    registry.bind(&state.id, None).unwrap();
    let error = registry.close(&state.id).unwrap_err();
    assert!(error.contains("session in use"));
}

#[test]
fn session_registry_bind_marks_owned_and_rejects_second_bind() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    assert!(registry.bind(&state.id, Some(4242)).is_ok());
    assert!(
        registry
            .sessions
            .get(&state.id)
            .map(|session| session.owned)
            .unwrap_or(false)
    );
    let error = registry.bind(&state.id, None).unwrap_err();
    assert!(error.contains("session in use"));
    assert!(error.contains("held by pid 4242 for "), "error: {error}");
}

#[test]
fn session_registry_bind_allows_another_session_to_bind() {
    let mut registry = SessionRegistry::default();
    let first = registry.create();
    let second = registry.create();
    registry.bind(&first.id, None).unwrap();
    registry.bind(&second.id, None).unwrap();
    assert!(registry.sessions.get(&first.id).unwrap().owned);
    assert!(registry.sessions.get(&second.id).unwrap().owned);
}

#[test]
fn session_registry_unbind_clears_owned() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    registry.bind(&state.id, None).unwrap();
    registry.unbind(&state.id);
    let session = registry.sessions.get(&state.id).unwrap();
    assert!(!session.owned);
}

#[test]
fn session_registry_touch_updates_last_used_at() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    let before = registry.sessions.get(&state.id).unwrap().last_used_at;
    std::thread::sleep(Duration::from_millis(5));
    registry.touch(&state.id);
    let after = registry.sessions.get(&state.id).unwrap().last_used_at;
    assert!(after > before);
}

#[test]
fn session_registry_reap_expired_drops_only_expired_unowned_sessions() {
    let mut registry = SessionRegistry::default();
    let fresh = registry.create();
    let expired_idle = registry.create();
    let expired_owned = registry.create();
    let stale = SystemTime::now() - SESSION_IDLE_TTL - Duration::from_secs(60);
    let idle = registry.sessions.get_mut(&expired_idle.id).unwrap();
    idle.last_used_at = stale;
    idle.page_id = Some(1);
    let owned = registry.sessions.get_mut(&expired_owned.id).unwrap();
    owned.last_used_at = stale;
    owned.owned = true;
    registry.reap_expired(SESSION_IDLE_TTL);
    let remaining: Vec<_> = registry
        .list()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert!(remaining.contains(&fresh.id));
    assert!(remaining.contains(&expired_owned.id));
    assert!(!remaining.contains(&expired_idle.id));
}

#[test]
fn session_registry_reap_expired_keeps_pageless_sessions_longer() {
    let mut registry = SessionRegistry::default();
    let pageless = registry.create();
    let with_page = registry.create();
    let stale = SystemTime::now() - SESSION_IDLE_TTL - Duration::from_secs(60);
    registry
        .sessions
        .get_mut(&pageless.id)
        .unwrap()
        .last_used_at = stale;
    let page_session = registry.sessions.get_mut(&with_page.id).unwrap();
    page_session.last_used_at = stale;
    page_session.page_id = Some(7);
    registry.reap_expired(SESSION_IDLE_TTL);
    assert!(registry.sessions.contains_key(&pageless.id));
    assert!(!registry.sessions.contains_key(&with_page.id));

    let ancient = SystemTime::now() - PAGELESS_SESSION_IDLE_TTL - Duration::from_secs(60);
    registry
        .sessions
        .get_mut(&pageless.id)
        .unwrap()
        .last_used_at = ancient;
    registry.reap_expired(SESSION_IDLE_TTL);
    assert!(!registry.sessions.contains_key(&pageless.id));
}

#[test]
fn unknown_session_message_names_why_the_session_is_gone() {
    let mut registry = SessionRegistry::default();
    let reaped = registry.create();
    let closed = registry.create();
    let dropped = registry.create();
    let stale = SystemTime::now() - SESSION_IDLE_TTL - Duration::from_secs(60);
    let reaped_state = registry.sessions.get_mut(&reaped.id).unwrap();
    reaped_state.last_used_at = stale;
    reaped_state.page_id = Some(3);
    registry.reap_expired(SESSION_IDLE_TTL);
    registry.close(&closed.id).unwrap();
    registry.clear_sessions("devtools unreachable");

    let message = registry.unknown_session_message(&reaped.id);
    assert!(message.starts_with(&format!("unknown session: {}", reaped.id)));
    assert!(message.contains("reaped after 2h01m idle"), "{message}");
    assert!(message.contains("reaped after 2h00m"), "{message}");

    let message = registry.unknown_session_message(&closed.id);
    assert!(
        message.contains("closed by session close-session"),
        "{message}"
    );

    let message = registry.unknown_session_message(&dropped.id);
    assert!(message.contains("`devtools unreachable`"), "{message}");

    let message = registry.unknown_session_message("sess-never");
    assert!(message.contains("no record"), "{message}");
    assert!(
        registry
            .bind(&reaped.id, None)
            .unwrap_err()
            .contains("reaped")
    );
}

#[test]
fn resolve_refs_substitutes_ref_with_previous_result() {
    let results = vec![serde_json::json!({
        "Label": "snap",
        "Result": {"content": [{"text": "hello"}]}
    })];
    let template = serde_json::json!({
        "value": {"$ref": "snap.Result.content.0.text"}
    });
    let resolved = resolve_refs(template, &results).unwrap();
    assert_eq!(resolved, serde_json::json!({"value": "hello"}));
}

#[test]
fn resolve_refs_returns_null_for_unknown_label() {
    let results: Vec<serde_json::Value> = vec![];
    let template = serde_json::json!({"value": {"$ref": "missing.x"}});
    let resolved = resolve_refs(template, &results).unwrap();
    assert_eq!(resolved, serde_json::json!({"value": null}));
}

#[test]
fn resolve_refs_passes_through_non_refs() {
    let template = serde_json::json!({"a": 1, "b": [2, 3]});
    let resolved = resolve_refs(template.clone(), &[]).unwrap();
    assert_eq!(resolved, template);
}

fn dummy_config() -> Config {
    Config {
        profiles: vec![Profile {
            name: "default".to_string(),
            user_data_dir: "/tmp/x".to_string(),
            wayland_display: None,
            disabled_tools: None,
        }],
    }
}

#[test]
fn parse_steps_reads_json_arrays_objects_and_shorthand() {
    let steps = parse_steps(&args(&[
        r#"[{"Type":"tool","Name":"list_pages"}]"#,
        r#"{"Type":"sleep_ms","Ms":10}"#,
        r#"Type=tool,Name=evaluate_script,Label=t,Args={"function":"() => [1, 2]"}"#,
        "Type=sleep_ms,Ms=5,OnError=stop",
    ]))
    .unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[0]["Name"], "list_pages");
    assert_eq!(steps[1]["Ms"], 10);
    assert_eq!(steps[2]["Args"]["function"], "() => [1, 2]");
    assert_eq!(steps[2]["Label"], "t");
    assert_eq!(steps[3]["Ms"], 5);
}

#[test]
fn parse_steps_rejects_lowercase_keys_and_bad_values() {
    let error = parse_steps(&args(&[r#"[{"type":"tool","name":"x"}]"#])).unwrap_err();
    assert_eq!(error.exit_code(), 252);
    assert!(error.message().contains("unknown key 'type'"), "{error}");
    assert!(parse_steps(&args(&["Type=sleep_ms,Ms=soon"])).is_err());
    assert!(parse_steps(&args(&["Type=tool,Name=sleep"])).is_err());
    assert!(parse_steps(&args(&["Type=tool,Name=x,OnError=retry"])).is_err());
    assert!(parse_steps(&args(&["not a step"])).is_err());
}

#[test]
fn session_value_turns_daemon_fields_into_pascal_case() {
    let value = session_value(
        "session=sess-1 created=10 last_used=11 owned=true owner_pid= page=2 page_created_by_daemon=false page_url=https://example.com/a b target_id=ABC snapshot_epoch=3",
    );
    assert_eq!(value["SessionId"], "sess-1");
    assert_eq!(value["Created"], 10);
    assert_eq!(value["Owned"], true);
    assert_eq!(value["OwnerPid"], serde_json::Value::Null);
    assert_eq!(value["Page"], 2);
    assert_eq!(value["PageUrl"], "https://example.com/a b");
    assert_eq!(value["TargetId"], "ABC");
    assert_eq!(value["SnapshotEpoch"], 3);
}

#[test]
fn expand_home_resolves_tilde_paths() {
    use std::ffi::OsStr;

    let fake_home = Some(OsStr::new("/tmp/fakehome"));
    assert_eq!(
        expand_home_with("~", fake_home).unwrap(),
        PathBuf::from("/tmp/fakehome")
    );
    assert_eq!(
        expand_home_with("~/foo", fake_home).unwrap(),
        PathBuf::from("/tmp/fakehome/foo")
    );
    assert_eq!(
        expand_home_with("/abs/path", fake_home).unwrap(),
        PathBuf::from("/abs/path")
    );
    assert_eq!(
        expand_home_with("/abs/path", None).unwrap(),
        PathBuf::from("/abs/path")
    );
    assert!(expand_home_with("~", None).is_err());
    assert!(expand_home_with("~/foo", Some(OsStr::new(""))).is_err());
}

#[test]
fn daemon_initialize_response_includes_id() {
    let response = daemon_initialize_response(7);
    assert!(response.contains("\"id\":7"));
    assert!(response.contains("\"protocolVersion\""));
}

#[test]
fn default_user_data_dir_for_profile_follows_prefix() {
    assert_eq!(
        default_user_data_dir_for_profile("conao3"),
        "~/.config/chrome-devtools/profiles/conao3"
    );
}

#[test]
fn find_profile_returns_named_profile_or_error() {
    let config = dummy_config();
    assert_eq!(find_profile(&config, "default").unwrap().name, "default");
    assert!(find_profile(&config, "missing").is_err());
}

#[test]
fn unix_secs_returns_zero_for_unix_epoch() {
    assert_eq!(unix_secs(UNIX_EPOCH), 0);
}

#[test]
fn chrome_extra_args_splits_on_whitespace() {
    assert_eq!(
        chrome_extra_args(Some("--disable-gpu  --lang=ja")),
        vec!["--disable-gpu".to_string(), "--lang=ja".to_string()]
    );
}

#[test]
fn chrome_extra_args_is_empty_without_value() {
    assert!(chrome_extra_args(None).is_empty());
    assert!(chrome_extra_args(Some("  ")).is_empty());
}

fn wayland_profile(wayland_display: Option<&str>) -> Profile {
    Profile {
        name: "wl".to_string(),
        user_data_dir: "/tmp/wl".to_string(),
        wayland_display: wayland_display.map(str::to_string),
        disabled_tools: None,
    }
}

#[test]
fn profile_wayland_display_is_none_without_setting() {
    assert_eq!(
        profile_wayland_display(&wayland_profile(None)).unwrap(),
        None
    );
}

#[test]
fn profile_wayland_display_returns_existing_socket_path() {
    let path = env::temp_dir();
    let profile = wayland_profile(Some(path.to_str().unwrap()));
    assert_eq!(profile_wayland_display(&profile).unwrap(), Some(path));
}

#[test]
fn profile_wayland_display_expands_home() {
    let profile = wayland_profile(Some("~/cdt-missing-wayland/wayland-0"));
    let error = profile_wayland_display(&profile).unwrap_err();
    let expanded =
        PathBuf::from(env::var_os("HOME").unwrap()).join("cdt-missing-wayland/wayland-0");
    assert!(
        error.starts_with(&format!(
            "wayland_display {} of profile wl",
            expanded.display()
        )),
        "{error}"
    );
}

#[test]
fn profile_wayland_display_names_setting_and_unit_when_missing() {
    let profile = wayland_profile(Some("/nonexistent-cdt-test/wayland-9"));
    let error = profile_wayland_display(&profile).unwrap_err();
    assert!(
        error.contains("wayland_display /nonexistent-cdt-test/wayland-9 of profile wl"),
        "{error}"
    );
    assert!(error.contains("sellaite-chrome-desktop"), "{error}");
}

fn command_env(command: &Command, key: &str) -> Option<Option<String>> {
    command
        .get_envs()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
}

#[test]
fn apply_wayland_display_sets_socket_drops_display_and_adds_ozone_flag() {
    let mut command = Command::new("chrome");
    command.env("DISPLAY", ":0").arg("--ozone-platform=x11");
    apply_wayland_display(
        &mut command,
        Some(Path::new("/run/user/1000/sellaite-chrome/wayland-0")),
    );
    assert_eq!(
        command_env(&command, "WAYLAND_DISPLAY"),
        Some(Some("/run/user/1000/sellaite-chrome/wayland-0".to_string()))
    );
    assert_eq!(command_env(&command, "DISPLAY"), Some(None));
    assert_eq!(command_env(&command, "XDG_RUNTIME_DIR"), None);
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(
        args.last().map(|arg| arg.to_string_lossy().into_owned()),
        Some("--ozone-platform=wayland".to_string())
    );
}

#[test]
fn apply_wayland_display_leaves_command_alone_without_setting() {
    let mut command = Command::new("chrome");
    command.env("DISPLAY", ":0");
    apply_wayland_display(&mut command, None);
    assert_eq!(
        command_env(&command, "DISPLAY"),
        Some(Some(":0".to_string()))
    );
    assert_eq!(command_env(&command, "WAYLAND_DISPLAY"), None);
    assert_eq!(command.get_args().count(), 0);
}

#[test]
fn extract_remote_debugging_port_reads_port_number() {
    let cmd = "/path/chrome --foo --remote-debugging-port=39277 --user-data-dir=/x";
    assert_eq!(extract_remote_debugging_port(cmd), Some(39277));
}

#[test]
fn extract_remote_debugging_port_returns_none_when_missing() {
    assert_eq!(extract_remote_debugging_port("/path/chrome --foo"), None);
}

#[test]
fn extract_remote_debugging_port_stops_at_next_flag() {
    let cmd = "chrome --remote-debugging-port=8080 --type=renderer";
    assert_eq!(extract_remote_debugging_port(cmd), Some(8080));
}

#[test]
fn extract_remote_debugging_port_returns_none_for_invalid_value() {
    let cmd = "chrome --remote-debugging-port=abc --user-data-dir=/x";
    assert_eq!(extract_remote_debugging_port(cmd), None);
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
fn find_profile_error_lists_available_profiles() {
    let error = find_profile(&dummy_config(), "missing").unwrap_err();
    assert!(error.contains("unknown profile: missing"));
    assert!(error.contains("available: default"));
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
fn process_exists_detects_live_and_dead_processes() {
    assert!(process_exists(std::process::id()));
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(!process_exists(pid));
}

#[test]
fn systemd_scope_unit_name_formats_profile_role_and_nonce() {
    assert_eq!(
        systemd_scope_unit_name("agent.001", "chrome", 42),
        "chrome-devtools-agent_001-chrome-42.scope"
    );
}

#[test]
fn label_matches_normalizes_case_and_whitespace() {
    assert!(label_matches("  Sign   In ", "sign in", false));
    assert!(label_matches("Sign in", "SIGN", false));
    assert!(!label_matches("Sign in", "sign in now", false));
    assert!(label_matches("Sign in", "sign in", true));
    assert!(!label_matches("Sign in", "sign", true));
}

#[test]
fn format_clickable_includes_kind_label_href_and_disabled() {
    let link = serde_json::json!({"tag": "a", "type": "", "label": "Pricing", "href": "/pricing", "disabled": false});
    assert_eq!(format_clickable(0, &link), "1. [a] \"Pricing\" -> /pricing");
    let submit = serde_json::json!({"tag": "input", "type": "submit", "label": "Send", "href": "", "disabled": true});
    assert_eq!(
        format_clickable(2, &submit),
        "3. [input type=submit] \"Send\" (disabled)"
    );
}

struct FailingWriter(std::io::ErrorKind);

impl std::io::Write for FailingWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(self.0))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_tolerating_closed_pipe_ignores_a_closed_consumer() {
    let mut writer = FailingWriter(std::io::ErrorKind::BrokenPipe);
    crate::output::write_tolerating_closed_pipe(&mut writer, "{}\n").unwrap();
}

#[test]
fn write_tolerating_closed_pipe_reports_other_write_errors() {
    let mut writer = FailingWriter(std::io::ErrorKind::PermissionDenied);
    let error = crate::output::write_tolerating_closed_pipe(&mut writer, "{}\n").unwrap_err();
    assert!(error.message().contains("failed to write stdout"));
}

#[test]
fn write_tolerating_closed_pipe_writes_the_text() {
    let mut written: Vec<u8> = Vec::new();
    crate::output::write_tolerating_closed_pipe(&mut written, "{}\n").unwrap();
    assert_eq!(written, b"{}\n");
}

#[test]
fn parse_steps_suggests_the_pascal_case_key_for_a_lowercase_or_mcp_style_key() {
    let error = parse_steps(&args(&[
        r#"[{"type":"tool","name":"goto","args":{"url":"https://example.com/"}}]"#,
    ]))
    .unwrap_err();
    assert!(
        error
            .message()
            .contains("rename the keys: type -> Type, name -> Name, args -> Args"),
        "{error}"
    );
    let error = parse_steps(&args(&[
        r#"[{"Type":"tool","Name":"goto","Arguments":{"url":"https://example.com/"}}]"#,
    ]))
    .unwrap_err();
    assert!(
        error
            .message()
            .contains("rename the keys: Arguments -> Args"),
        "{error}"
    );
    let error =
        parse_steps(&args(&[r#"[{"Type":"tool","Name":"goto","Whatever":1}]"#])).unwrap_err();
    assert!(!error.message().contains("rename the keys"), "{error}");
}

#[test]
fn encode_new_target_url_keeps_structure_and_encodes_breakers() {
    assert_eq!(encode_new_target_url("about:blank"), "about:blank");
    assert_eq!(
        encode_new_target_url("https://example.com/a b?x=1&y=2#frag"),
        "https://example.com/a%20b?x=1&y=2%23frag"
    );
}

#[test]
fn parse_new_target_reads_id_url_and_title() {
    let response =
        r#"{"id":"ABC123","type":"page","title":"Example","url":"https://example.com/"}"#;
    assert_eq!(
        parse_new_target(response).unwrap(),
        (
            "ABC123".to_string(),
            "https://example.com/".to_string(),
            "Example".to_string()
        )
    );
    assert!(parse_new_target("{}").is_err());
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
fn display_mode_parses_env_values() {
    assert_eq!(DisplayMode::parse("").unwrap(), DisplayMode::Auto);
    assert_eq!(DisplayMode::parse("auto").unwrap(), DisplayMode::Auto);
    assert_eq!(
        DisplayMode::parse("sellaite").unwrap(),
        DisplayMode::Sellaite
    );
    assert_eq!(DisplayMode::parse(" host ").unwrap(), DisplayMode::Host);
    let error = DisplayMode::parse("x11").unwrap_err();
    assert!(error.contains("CHROME_DEVTOOLS_DISPLAY=x11"), "{error}");
}

fn sellaite_bin() -> PathBuf {
    PathBuf::from("/usr/bin/sellaite")
}

#[test]
fn auto_display_prefers_on_demand_sellaite_on_linux() {
    assert_eq!(
        decide_launch_target(DisplayMode::Auto, None, Ok(Some(sellaite_bin())), true).unwrap(),
        LaunchTarget::OnDemandSellaite(sellaite_bin())
    );
    assert_eq!(
        decide_launch_target(DisplayMode::Auto, None, Ok(None), true).unwrap(),
        LaunchTarget::Host
    );
    assert_eq!(
        decide_launch_target(DisplayMode::Auto, None, Ok(Some(sellaite_bin())), false).unwrap(),
        LaunchTarget::Host
    );
}

#[test]
fn configured_wayland_display_wins_in_auto_and_sellaite_modes() {
    let socket = PathBuf::from("/run/user/1000/sellaite-chrome/wayland-0");
    for mode in [DisplayMode::Auto, DisplayMode::Sellaite] {
        assert_eq!(
            decide_launch_target(
                mode,
                Some(Ok(socket.clone())),
                Ok(Some(sellaite_bin())),
                true
            )
            .unwrap(),
            LaunchTarget::ExternalWayland(socket.clone())
        );
        let error = decide_launch_target(
            mode,
            Some(Err("wayland_display missing".to_string())),
            Ok(Some(sellaite_bin())),
            true,
        )
        .unwrap_err();
        assert_eq!(error, "wayland_display missing");
    }
}

#[test]
fn explicit_sellaite_never_falls_back_to_the_host() {
    let error = decide_launch_target(DisplayMode::Sellaite, None, Ok(None), true).unwrap_err();
    assert!(error.contains("needs the sellaite command"), "{error}");
    let error = decide_launch_target(
        DisplayMode::Sellaite,
        None,
        Err("CHROME_DEVTOOLS_SELLAITE_COMMAND=/nope was not found".to_string()),
        true,
    )
    .unwrap_err();
    assert!(error.contains("/nope"), "{error}");
}

#[test]
fn host_display_ignores_sellaite_and_wayland_display() {
    let socket = PathBuf::from("/run/user/1000/sellaite-chrome/wayland-0");
    assert_eq!(
        decide_launch_target(
            DisplayMode::Host,
            Some(Ok(socket)),
            Ok(Some(sellaite_bin())),
            true
        )
        .unwrap(),
        LaunchTarget::Host
    );
}

#[test]
fn host_display_falls_back_to_x11_zero_only_without_any_display() {
    use std::ffi::OsStr;
    assert_eq!(host_display_fallback(None, None, true, true), Some(":0"));
    assert_eq!(
        host_display_fallback(Some(OsStr::new("")), Some(OsStr::new("")), true, true),
        Some(":0")
    );
    assert_eq!(
        host_display_fallback(Some(OsStr::new(":1")), None, true, true),
        None
    );
    assert_eq!(
        host_display_fallback(None, Some(OsStr::new("wayland-0")), true, true),
        None
    );
    assert_eq!(host_display_fallback(None, None, false, true), None);
    assert_eq!(host_display_fallback(None, None, true, false), None);
}

#[test]
fn start_desktop_response_yields_the_wayland_socket() {
    let response = serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {"content": [{
        "type": "text",
        "text": "{\"Height\":1080,\"Id\":\"ePH8d0\",\"WaylandDisplay\":\"wayland-1\",\"Width\":1920,\"XdgRuntimeDir\":\"/tmp/sel.ePH8d0\"}"
    }]}});
    let desktop = parse_start_desktop_response(&response).unwrap();
    assert_eq!(desktop.id, "ePH8d0");
    assert_eq!(
        desktop.wayland_socket(),
        PathBuf::from("/tmp/sel.ePH8d0/wayland-1")
    );

    let structured = serde_json::json!({"result": {"content": [], "structuredContent": {
        "Id": "abc", "WaylandDisplay": "/abs/wayland-2", "XdgRuntimeDir": "/tmp/sel.abc"
    }}});
    let desktop = parse_start_desktop_response(&structured).unwrap();
    assert_eq!(desktop.wayland_socket(), PathBuf::from("/abs/wayland-2"));
}

#[test]
fn start_desktop_errors_are_reported() {
    let tool_error = serde_json::json!({"result": {"isError": true, "content": [
        {"type": "text", "text": "sway failed"}
    ]}});
    let error = parse_start_desktop_response(&tool_error).unwrap_err();
    assert!(error.contains("sway failed"), "{error}");

    let rpc_error = serde_json::json!({"error": {"code": -32601, "message": "no tool"}});
    let error = parse_start_desktop_response(&rpc_error).unwrap_err();
    assert!(error.contains("no tool"), "{error}");

    let missing = serde_json::json!({"result": {"content": [{"type": "text", "text": "{}"}]}});
    let error = parse_start_desktop_response(&missing).unwrap_err();
    assert!(error.contains("lacks Id"), "{error}");
}

#[test]
fn sellaite_runtime_roundtrips_through_json() {
    let runtime = SellaiteRuntime {
        desktop_id: "ePH8d0".to_string(),
        xdg_runtime_dir: "/tmp/sel.ePH8d0".to_string(),
        wayland_display: "/tmp/sel.ePH8d0/wayland-1".to_string(),
        supervisor_pid: 42,
        chrome_pid: Some(43),
    };
    assert_eq!(
        SellaiteRuntime::from_json(&runtime.to_json()),
        Some(runtime)
    );
    assert_eq!(SellaiteRuntime::from_json(&serde_json::json!({})), None);
}

#[test]
fn display_mode_wanted_kind_accepts_any_display_in_auto() {
    assert_eq!(DisplayMode::Auto.wanted_kind(), None);
    assert_eq!(
        DisplayMode::Sellaite.wanted_kind(),
        Some(DisplayKind::Sellaite)
    );
    assert_eq!(DisplayMode::Host.wanted_kind(), Some(DisplayKind::Host));
}

#[test]
fn cmdline_has_arg_matches_whole_arguments_only() {
    let cmdline = "chrome --user-data-dir=/p/conao3-screen --remote-debugging-port=1 ";
    assert!(!cmdline_has_arg(cmdline, "--user-data-dir=/p/conao3"));
    assert!(cmdline_has_arg(cmdline, "--user-data-dir=/p/conao3-screen"));
    assert!(cmdline_has_arg(
        "chrome --user-data-dir=/p/conao3",
        "--user-data-dir=/p/conao3"
    ));
    assert!(!cmdline_has_arg(
        "chrome x--user-data-dir=/p/conao3",
        "--user-data-dir=/p/conao3"
    ));
}

#[test]
fn user_data_dir_pkill_pattern_is_anchored_and_escaped() {
    assert_eq!(
        user_data_dir_pkill_pattern(Path::new("/home/u/.config/p/a+b")),
        "--user-data-dir=/home/u/\\.config/p/a\\+b( |$)"
    );
}

#[test]
fn parse_disabled_tools_splits_on_commas_and_whitespace() {
    assert_eq!(
        parse_disabled_tools(" take_screenshot, performance_*\nlighthouse_audit,,take_screenshot ")
            .unwrap(),
        vec!["take_screenshot", "performance_*", "lighthouse_audit"]
    );
    assert!(parse_disabled_tools("").unwrap().is_empty());
    assert!(parse_disabled_tools(" , ").unwrap().is_empty());
    assert_eq!(parse_disabled_tools("*").unwrap(), vec!["*"]);
    assert!(parse_disabled_tools("take_*shot").is_err());
    assert!(parse_disabled_tools("*take").is_err());
    assert!(parse_disabled_tools("take.screenshot").is_err());
}

#[test]
fn disabled_tool_patterns_match_exact_names_and_prefixes() {
    assert!(pattern_matches("take_screenshot", "take_screenshot"));
    assert!(!pattern_matches("take_screenshot", "take_screenshot_x"));
    assert!(!pattern_matches("take_screenshot", "take_snapshot"));
    assert!(pattern_matches("performance_*", "performance_start_trace"));
    assert!(!pattern_matches("performance_*", "performance"));
    assert!(pattern_matches("*", "anything"));
}

#[test]
fn disabled_tools_env_overrides_config_and_config_overrides_default() {
    let default = DisabledTools::resolve(None, None);
    assert_eq!(
        default.patterns,
        DEFAULT_DISABLED_TOOLS
            .iter()
            .map(|tool| tool.to_string())
            .collect::<Vec<_>>()
    );
    for tool in [
        "take_screenshot",
        "lighthouse_audit",
        "take_heapsnapshot",
        "performance_start_trace",
        "performance_stop_trace",
        "performance_analyze_insight",
        "screencast_start",
        "screencast_stop",
        "wait_for",
        "resize_page",
        "open_devtools",
        "reveal_in_devtools",
    ] {
        assert!(default.is_disabled(tool), "{tool}");
    }
    for tool in [
        "wait_for_js",
        "take_snapshot",
        "evaluate_script",
        "navigate_page",
        "emulate",
    ] {
        assert!(!default.is_disabled(tool), "{tool}");
    }
    assert_eq!(default.source, DisabledToolsSource::Default);

    let config = DisabledTools::resolve(None, Some("click"));
    assert_eq!(config.patterns, vec!["click"]);
    assert_eq!(config.source, DisabledToolsSource::Config);

    let config_empty = DisabledTools::resolve(None, Some(""));
    assert!(config_empty.patterns.is_empty());
    assert!(!config_empty.is_disabled("take_screenshot"));

    let env = DisabledTools::resolve(Some(""), Some("click"));
    assert!(env.patterns.is_empty());
    assert_eq!(env.source, DisabledToolsSource::Env);

    // An invalid environment value is ignored with a warning.
    let invalid_env = DisabledTools::resolve(Some("a*b"), Some("click"));
    assert_eq!(invalid_env.source, DisabledToolsSource::Config);
}

#[test]
fn disabled_tool_error_names_the_replacement_only_when_it_is_enabled() {
    let disabled = DisabledTools::resolve(None, Some("take_screenshot"));
    let message = disabled.call_error("take_screenshot", "conao3");
    assert!(message.contains("profile conao3"), "{message}");
    assert!(message.contains("Use screenshot_quiet"), "{message}");
    assert!(
        message.contains("CHROME_DEVTOOLS_DISABLED_TOOLS"),
        "{message}"
    );
    assert!(!message.contains("Execution context was destroyed"));

    let both = DisabledTools::resolve(None, Some("take_screenshot,screenshot_*"));
    assert!(!both.call_error("take_screenshot", "p").contains("Use "));

    let other = DisabledTools::resolve(None, Some("take_snapshot"));
    assert!(!other.call_error("take_snapshot", "p").contains("Use "));
}

#[test]
fn disabled_tool_replacements_are_daemon_native_tools_named_in_their_usage() {
    for (disabled, replacement, usage) in ALTERNATIVES {
        assert!(
            is_native_tool(replacement) || *replacement == "emulate",
            "{disabled} -> {replacement}"
        );
        assert!(!is_native_tool(disabled), "{disabled} is daemon-native");
        assert!(usage.starts_with(replacement), "{usage}");
    }
}

#[test]
fn disabled_tools_filter_tools_list_and_report_unmatched_patterns() {
    let disabled = DisabledTools::resolve(None, Some("take_*,goto,missing"));
    let line = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"take_snapshot"},{"name":"take_screenshot"},{"name":"click"},{"name":"goto"}]}}"#;
    let filtered = disabled.filter_tools_list(line);
    assert_eq!(tool_names(&filtered), vec!["click"]);
    let names = tool_names(line);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(disabled.unmatched(&names), vec!["missing"]);
    let error = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"x"}}"#;
    assert_eq!(disabled.filter_tools_list(error), error);
}

#[test]
fn internal_tools_are_hidden_even_with_an_empty_disabled_list() {
    let disabled = DisabledTools::resolve(Some(""), None);
    let line = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"page_id_for_target"},{"name":"click"}]}}"#;
    assert_eq!(tool_names(&disabled.filter_tools_list(line)), vec!["click"]);
}

#[test]
fn parse_config_reads_disabled_tools_and_rejects_invalid_entries() {
    let config =
        parse_config("[[profiles]]\nname = \"p\"\ndisabled_tools = \"take_screenshot, perf*\"\n")
            .unwrap();
    assert_eq!(
        config.profiles[0].disabled_tools.as_deref(),
        Some("take_screenshot, perf*")
    );
    assert!(
        parse_config("[[profiles]]\nname = \"p\"\n")
            .unwrap()
            .profiles[0]
            .disabled_tools
            .is_none()
    );
    let error = parse_config("[[profiles]]\nname = \"p\"\ndisabled_tools = \"a*b\"\n").unwrap_err();
    assert!(error.contains("line 3"), "{error}");
}

#[test]
fn evaluate_function_expression_wraps_the_source_like_chrome_devtools_mcp() {
    let expression = evaluate_function_expression("() => 1; \n");
    assert!(
        expression.contains("const __cdtFn = (\n() => 1\n);"),
        "{expression}"
    );
    assert!(expression.contains("JSON.stringify(await __cdtFn())"));
    // A trailing line comment stays inside the parentheses' own line.
    let commented = evaluate_function_expression("() => 2 // two");
    assert!(commented.contains("(\n() => 2 // two\n)"), "{commented}");
}

#[test]
fn stringify_primitive_matches_json_stringify() {
    let undefined = serde_json::json!({"type": "undefined"});
    assert_eq!(stringify_primitive(&undefined).unwrap(), None);
    let text = serde_json::json!({"type": "string", "value": "a\"b"});
    assert_eq!(stringify_primitive(&text).unwrap().unwrap(), r#""a\"b""#);
    let number = serde_json::json!({"type": "number", "value": 3});
    assert_eq!(stringify_primitive(&number).unwrap().unwrap(), "3");
    let nan = serde_json::json!({"type": "number", "unserializableValue": "NaN"});
    assert_eq!(stringify_primitive(&nan).unwrap().unwrap(), "null");
    let null = serde_json::json!({"type": "object", "subtype": "null", "value": null});
    assert_eq!(stringify_primitive(&null).unwrap().unwrap(), "null");
    let bigint = serde_json::json!({"type": "bigint", "unserializableValue": "5n"});
    assert!(stringify_primitive(&bigint).is_err());
}

#[test]
fn evaluate_script_with_uid_args_goes_to_mcp() {
    assert!(runs_natively("evaluate_script", None));
    assert!(runs_natively(
        "evaluate_script",
        Some(&serde_json::json!({"function": "() => 1", "args": []}))
    ));
    assert!(!runs_natively(
        "evaluate_script",
        Some(&serde_json::json!({"function": "(el) => el.id", "args": ["1_2"]}))
    ));
    assert!(runs_natively(
        "navigate_page",
        Some(&serde_json::json!({"type": "reload"}))
    ));
    assert!(!runs_natively("take_snapshot", None));
}

#[test]
fn native_definitions_replace_mcp_definitions_of_the_same_name() {
    let line = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"evaluate_script","description":"mcp"},{"name":"navigate_page","description":"mcp"},{"name":"click"}]}}"#;
    let injected = inject_native_tool_defs(line);
    let names = tool_names(&injected);
    for name in ["evaluate_script", "navigate_page", "goto", "click"] {
        assert_eq!(
            names.iter().filter(|tool| *tool == name).count(),
            1,
            "{name}: {names:?}"
        );
    }
    assert!(!injected.contains(r#""description":"mcp""#), "{injected}");
}

#[test]
fn allowed_output_path_and_save_script_output_reject_symlinks_and_non_regular_files() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = env::temp_dir().join(format!("cdt-out-sec-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let victim = root.join("victim.txt");
    std::fs::write(&victim, "original").unwrap();

    let png_link = root.join("shot.png");
    std::os::unix::fs::symlink(&victim, &png_link).unwrap();
    let err = allowed_output_path(&png_link, "screenshot_quiet").unwrap_err();
    assert!(err.contains("symbolic link"), "{err}");

    let subdir = root.join("subdir");
    std::fs::create_dir_all(&subdir).unwrap();
    let dir_err = allowed_output_path(&subdir, "print_pdf_quiet").unwrap_err();
    assert!(dir_err.contains("regular file"), "{dir_err}");

    let json_link = root.join("result.json");
    std::os::unix::fs::symlink(&victim, &json_link).unwrap();
    let raw_input = root.join("result.txt");
    let script_err = save_script_output(&raw_input, "{\"ok\":true}").unwrap_err();
    assert!(script_err.contains("symbolic link"), "{script_err}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");

    let valid_raw = root.join("clean.txt");
    let saved = save_script_output(&valid_raw, "{\"ok\":true}").unwrap();
    assert_eq!(saved, root.join("clean.json"));
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "{\"ok\":true}");

    let _ = std::fs::remove_dir_all(&root);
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

fn build_server_ws_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(10 + payload.len());
    frame.push((if fin { 0x80 } else { 0 }) | (opcode & 0x0f));
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    frame
}

fn read_masked_client_ws_frame(stream: &mut std::net::TcpStream) -> (u8, Vec<u8>) {
    use std::io::Read;
    let mut head = [0_u8; 2];
    stream.read_exact(&mut head).unwrap();
    assert_ne!(head[1] & 0x80, 0, "client frame must be masked");
    let opcode = head[0] & 0x0f;
    let mut len = (head[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0_u8; 2];
        stream.read_exact(&mut ext).unwrap();
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0_u8; 8];
        stream.read_exact(&mut ext).unwrap();
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0_u8; 4];
    stream.read_exact(&mut mask).unwrap();
    let mut payload = vec![0_u8; len];
    stream.read_exact(&mut payload).unwrap();
    for (idx, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[idx % 4];
    }
    (opcode, payload)
}

fn read_http_headers(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 256];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "unexpected EOF reading handshake");
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(buf).unwrap()
}

#[test]
fn parse_cdp_value_accepts_deep_dom_and_rejects_excessive_nesting() {
    let deep = format!("{}0{}", "[".repeat(512), "]".repeat(512));
    assert!(parse_cdp_value(&deep, "deep JSON").is_ok());

    let brackets_in_string = format!(r#"{{"s":"{}"}}"#, "[".repeat(10_000));
    assert!(parse_cdp_value(&brackets_in_string, "string brackets").is_ok());

    let too_deep = format!("{}0{}", "[".repeat(10_000), "]".repeat(10_000));
    let err = parse_cdp_value(&too_deep, "pathological JSON").unwrap_err();
    assert!(err.contains("nesting depth exceeds"), "{err}");
}

#[test]
fn read_bounded_line_and_cdp_size_guards_reject_oversized_inputs() {
    let mut ok_reader = std::io::Cursor::new(b"hello\nworld\n".to_vec());
    let mut out = String::new();
    assert_eq!(
        read_bounded_line(&mut ok_reader, &mut out, 6, "test").unwrap(),
        6
    );
    assert_eq!(out, "hello\n");

    let mut unbounded = std::io::Cursor::new(vec![b'a'; 128]);
    let mut out = String::new();
    let err = read_bounded_line(&mut unbounded, &mut out, 32, "client line").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("exceeds maximum line length"));

    // Oversized HTTP Content-Length is rejected before allocating.
    let http_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_server = std::thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _) = http_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 999999999999\r\nConnection: close\r\n\r\n",
        );
    });
    let http_err = http_request(http_port, "GET", "/json").unwrap_err();
    assert!(
        http_err.contains("DevTools HTTP body exceeds"),
        "{http_err}"
    );
    http_server.join().unwrap();

    // Oversized WebSocket 64-bit length header (u64::MAX) is rejected immediately.
    let ws_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let ws_server = std::thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _) = ws_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        let mut response =
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                .to_vec();
        response.push(0x81);
        response.push(127);
        response.extend_from_slice(&u64::MAX.to_be_bytes());
        stream.write_all(&response).unwrap();
    });
    let mut client = CdpClient::connect(ws_port, "/devtools/page/1").unwrap();
    let ws_err = client.read_text_deadline().unwrap_err();
    assert!(ws_err.contains("CDP WebSocket frame exceeds"), "{ws_err}");
    ws_server.join().unwrap();
}

#[test]
fn cdp_websocket_preserves_handshake_overread_handles_fragments_ping_and_midframe_timeouts() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req_headers = read_http_headers(&mut stream);
        assert!(
            !req_headers.contains("dGhlIHNhbXBsZSBub25jZQ=="),
            "must not use static RFC sample key: {req_headers}"
        );

        // 1. Send 101 handshake AND an immediate event frame in the exact same write_all.
        let mut first_packet =
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\n\r\n"
                .to_vec();
        first_packet.extend_from_slice(&build_server_ws_frame(
            true,
            0x1,
            br#"{"method":"Page.domContentEventFired"}"#,
        ));
        stream.write_all(&first_packet).unwrap();

        // 2. Read client's CDP request (id=1) and send fragmented response interleaved with Ping and Pong.
        let (opcode, req_bytes) = read_masked_client_ws_frame(&mut stream);
        assert_eq!(opcode, 0x1);
        let req: serde_json::Value =
            serde_json::from_str(&String::from_utf8(req_bytes).unwrap()).unwrap();
        assert_eq!(req["id"], 1);

        let full_reply = br#"{"id":1,"result":{"fragmented":"ok"}}"#;
        let split = full_reply.len() / 2;
        stream
            .write_all(&build_server_ws_frame(false, 0x1, &full_reply[..split]))
            .unwrap();
        // Interleaved Ping frame while fragmented message is in flight.
        stream
            .write_all(&build_server_ws_frame(true, 0x9, b"ping-token"))
            .unwrap();
        let (pong_opcode, pong_payload) = read_masked_client_ws_frame(&mut stream);
        assert_eq!(pong_opcode, 0xA);
        assert_eq!(pong_payload, b"ping-token");
        // Interleaved Pong frame (must be ignored).
        stream
            .write_all(&build_server_ws_frame(true, 0xA, b"unsolicited"))
            .unwrap();
        // Final continuation frame.
        stream
            .write_all(&build_server_ws_frame(true, 0x0, &full_reply[split..]))
            .unwrap();

        // 3. Send a frame split across a pause longer than the client's 80ms poll read timeout.
        let delayed = build_server_ws_frame(true, 0x1, br#"{"method":"Page.loadEventFired"}"#);
        stream.write_all(&delayed[..4]).unwrap();
        stream.flush().unwrap();
        std::thread::sleep(Duration::from_millis(160));
        stream.write_all(&delayed[4..]).unwrap();
        stream.flush().unwrap();
    });

    let mut client = CdpClient::connect(port, "/devtools/page/1").unwrap();
    // Over-read frame attached to 101 handshake arrives intact.
    assert_eq!(
        client.read_text_deadline().unwrap().as_deref(),
        Some(r#"{"method":"Page.domContentEventFired"}"#)
    );
    // Fragmented response with interleaved Ping/Pong succeeds.
    let reply = client
        .call(serde_json::json!({"method": "Runtime.enable"}))
        .unwrap();
    assert_eq!(reply["result"]["fragmented"], "ok");

    // Partial frame paused across a read timeout stays buffered and completes cleanly.
    client.set_read_timeout(Duration::from_millis(80)).unwrap();
    assert_eq!(client.read_text_deadline().unwrap(), None);
    let completed = client.read_text_deadline().unwrap().unwrap();
    assert_eq!(completed, r#"{"method":"Page.loadEventFired"}"#);

    server.join().unwrap();
}

#[test]
fn cdp_call_enforces_overall_deadline_under_steady_event_flood_and_checks_upgrade_header() {
    use std::io::Write;
    let bad_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_port = bad_listener.local_addr().unwrap().port();
    let bad_server = std::thread::spawn(move || {
        let (mut stream, _) = bad_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        let _ =
            stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\n");
    });
    let err = match CdpClient::connect(bad_port, "/devtools/page/1") {
        Ok(_) => panic!("expected missing Upgrade header to fail"),
        Err(error) => error,
    };
    assert!(err.contains("missing Upgrade: websocket"), "{err}");
    bad_server.join().unwrap();

    let flood_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let flood_port = flood_listener.local_addr().unwrap().port();
    let flood_server = std::thread::spawn(move || {
        let (mut stream, _) = flood_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();
        let _ = read_masked_client_ws_frame(&mut stream);
        let event = build_server_ws_frame(true, 0x1, br#"{"method":"Network.dataReceived"}"#);
        for _ in 0..30 {
            if stream.write_all(&event).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let mut client = CdpClient::connect(flood_port, "/devtools/page/1").unwrap();
    client.set_read_timeout(Duration::from_millis(150)).unwrap();
    let started = std::time::Instant::now();
    let call_err = client
        .call(serde_json::json!({"method": "Page.enable"}))
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "elapsed: {:?}",
        started.elapsed()
    );
    assert!(
        call_err.starts_with("failed to read CDP WebSocket frame:"),
        "{call_err}"
    );
    flood_server.join().unwrap();

    // Verify random masks and keys are non-constant.
    let masks: std::collections::HashSet<[u8; 4]> = (0..8)
        .map(|_| {
            let encoded = encode_ws_client_frame(0x81, b"hi");
            [encoded[2], encoded[3], encoded[4], encoded[5]]
        })
        .collect();
    assert!(masks.len() > 1, "expected randomized masks, got {masks:?}");
    assert_ne!(generate_ws_key(), generate_ws_key());
}

#[test]
fn wrap_boolean_expression_and_click_text_guard_handle_comments_and_dom_shifts() {
    let wrapped_comment = wrap_boolean_expression("window.__ready // trailing line comment");
    assert_eq!(
        wrapped_comment,
        "!!(\nwindow.__ready // trailing line comment\n)"
    );
    let wrapped_semi = wrap_boolean_expression("window.__ready;  \n");
    assert_eq!(wrapped_semi, "!!(\nwindow.__ready\n)");

    assert_eq!(select_all_modifiers_for_os("macos"), 4);
    assert_eq!(select_all_modifiers_for_os("linux"), 2);

    // Verify click_text TOCTOU guard rejects mutated labels and newly disabled elements.
    let ok_point =
        serde_json::json!({"x": 12.0, "y": 34.0, "label": "  Submit  Order ", "disabled": false});
    assert_eq!(
        verify_clicked_candidate(0, "Submit Order", &ok_point).unwrap(),
        (12.0, 34.0)
    );

    let shifted_point =
        serde_json::json!({"x": 12.0, "y": 34.0, "label": "Delete Account", "disabled": false});
    let shift_err = verify_clicked_candidate(0, "Submit Order", &shifted_point).unwrap_err();
    assert!(
        shift_err.contains("changed from \"Submit Order\" to \"Delete Account\""),
        "{shift_err}"
    );

    let disabled_point =
        serde_json::json!({"x": 12.0, "y": 34.0, "label": "Submit Order", "disabled": true});
    let dis_err = verify_clicked_candidate(0, "Submit Order", &disabled_point).unwrap_err();
    assert!(dis_err.contains("became disabled"), "{dis_err}");

    // End-to-end wait_for_js with `// comment` and click_text DOM mutation over local fake CDP.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let clicked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let clicked_server = std::sync::Arc::clone(&clicked);
    let server = std::thread::spawn(move || {
        use std::io::Write;
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_headers(&mut stream);
            if req.starts_with("GET /json ") {
                let body = format!(
                    r#"[{{"id":"T1","type":"page","url":"https://example.com","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/T1"}}]"#
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            } else if req.contains("Upgrade: websocket") {
                stream
                    .write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                    )
                    .unwrap();
                let mut eval_step = 0usize;
                while let Ok(mut head) = {
                    use std::io::Read;
                    let mut h = [0_u8; 2];
                    stream.read_exact(&mut h).map(|_| h)
                } {
                    use std::io::Read;
                    let mut len = (head[1] & 0x7f) as usize;
                    if len == 126 {
                        let mut ext = [0_u8; 2];
                        stream.read_exact(&mut ext).unwrap();
                        len = u16::from_be_bytes(ext) as usize;
                    } else if len == 127 {
                        let mut ext = [0_u8; 8];
                        stream.read_exact(&mut ext).unwrap();
                        len = u64::from_be_bytes(ext) as usize;
                    }
                    let mut mask = [0_u8; 4];
                    stream.read_exact(&mut mask).unwrap();
                    let mut payload = vec![0_u8; len];
                    stream.read_exact(&mut payload).unwrap();
                    for (i, b) in payload.iter_mut().enumerate() {
                        *b ^= mask[i % 4];
                    }
                    let _ = &mut head;
                    let msg: serde_json::Value =
                        serde_json::from_str(&String::from_utf8(payload).unwrap()).unwrap();
                    let id = msg["id"].as_i64().unwrap();
                    let method = msg["method"].as_str().unwrap_or("");
                    if method == "Input.dispatchMouseEvent" {
                        clicked_server.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    let expr = msg["params"]["expression"].as_str().unwrap_or("");
                    let value = if expr.contains("// comment") {
                        assert!(
                            expr.contains("!!(\nwindow.__ready // comment\n)"),
                            "unexpected wrapped expr: {expr}"
                        );
                        serde_json::json!(true)
                    } else if eval_step == 0 {
                        eval_step += 1;
                        serde_json::json!([{"tag": "button", "type": "", "label": "Save", "href": "", "disabled": false}])
                    } else {
                        serde_json::json!({"x": 20.0, "y": 20.0, "label": "Cancel", "disabled": false})
                    };
                    let resp = serde_json::json!({
                        "id": id,
                        "result": { "result": { "type": "object", "value": value } }
                    });
                    stream
                        .write_all(&build_server_ws_frame(
                            true,
                            0x1,
                            resp.to_string().as_bytes(),
                        ))
                        .unwrap();
                }
            }
        }
    });

    wait_for_js(
        port,
        "T1",
        "window.__ready // comment",
        Duration::from_secs(2),
        Duration::from_millis(20),
    )
    .unwrap();

    let click_err = click_text(port, "T1", "Save", true, None).unwrap_err();
    assert!(
        click_err.contains("changed from \"Save\" to \"Cancel\""),
        "{click_err}"
    );
    assert!(
        !clicked.load(std::sync::atomic::Ordering::SeqCst),
        "must not dispatch mouse click when target element changed"
    );
    server.join().unwrap();
}

#[test]
fn snapshot_uid_scanner_ignores_urls_quotes_and_non_snapshot_tokens() {
    use crate::router::{
        collect_text_uids, is_snapshot_raw_uid, replace_text_uids, should_rewrite_uid_response,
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
    let mut collected = Vec::new();
    collect_text_uids(sample, &mut collected);
    assert_eq!(collected, vec!["1_0", "1_1", "2_button", "2_after"]);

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
    assert!(bind_err.contains("failed to bind"), "{bind_err}");
    assert!(!pid_on_bind_fail.exists());

    // Case 2: PID write fails -> bound socket must be unlinked.
    let socket_on_pid_fail = dir.join("cleanup.sock");
    let bad_pid_dir = dir.join("pid-is-dir");
    std::fs::create_dir_all(&bad_pid_dir).unwrap();
    let pid_err =
        bind_daemon_listener_and_record_pid(&socket_on_pid_fail, &bad_pid_dir).unwrap_err();
    assert!(!pid_err.is_empty());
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
        mcp_err.contains("missing DevTools runtime port"),
        "{mcp_err}"
    );
    let daemon_mcp_err = daemon_mcp_command(&profile).unwrap_err();
    assert!(
        daemon_mcp_err.contains("missing DevTools runtime port"),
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
    assert!(err.contains("session registry poisoned"), "{err}");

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

#[test]
fn mcp_version_pin_stays_synchronized_across_daemon_nix_and_skill_docs() {
    use crate::daemon::DEFAULT_MCP_VERSION;

    let nix_pkg = include_str!("../nix/chrome-devtools-mcp.nix");
    let expected_nix = format!("  version = \"{DEFAULT_MCP_VERSION}\";");
    assert!(
        nix_pkg.contains(&expected_nix),
        "nix/chrome-devtools-mcp.nix does not contain {expected_nix:?}"
    );

    let skill_doc = include_str!("../SKILL.md");
    let expected_skill = format!("pinned to {DEFAULT_MCP_VERSION} (the Nix package");
    assert!(
        skill_doc.contains(&expected_skill),
        "SKILL.md does not contain {expected_skill:?}"
    );
}

#[test]
fn cdp_websocket_handles_16bit_and_64bit_extended_frames_in_both_directions() {
    use crate::cdp::CdpClient;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_16 = "x".repeat(4_096);
    let payload_64 = "y".repeat(70_000);
    let expected_16 = payload_16.clone();
    let expected_64 = payload_64.clone();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_headers(&mut stream);
        assert!(req.contains("Upgrade: websocket"), "{req}");
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();

        for expected_tag in [&expected_16, &expected_64] {
            let mut head = [0_u8; 2];
            stream.read_exact(&mut head).unwrap();
            assert_eq!(head[0], 0x81);
            assert_ne!(head[1] & 0x80, 0, "client frame must be masked");
            let len_code = head[1] & 0x7f;
            let len = if len_code == 126 {
                let mut ext = [0_u8; 2];
                stream.read_exact(&mut ext).unwrap();
                u16::from_be_bytes(ext) as usize
            } else if len_code == 127 {
                let mut ext = [0_u8; 8];
                stream.read_exact(&mut ext).unwrap();
                u64::from_be_bytes(ext) as usize
            } else {
                len_code as usize
            };
            if expected_tag.len() > 65_535 {
                assert_eq!(len_code, 127);
            } else {
                assert_eq!(len_code, 126);
            }
            let mut mask = [0_u8; 4];
            stream.read_exact(&mut mask).unwrap();
            let mut data = vec![0_u8; len];
            stream.read_exact(&mut data).unwrap();
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let msg: serde_json::Value =
                serde_json::from_str(&String::from_utf8(data).unwrap()).unwrap();
            assert_eq!(msg["params"]["blob"].as_str().unwrap(), expected_tag);
            let reply = serde_json::json!({
                "id": msg["id"],
                "result": { "echo": expected_tag }
            })
            .to_string();
            stream
                .write_all(&build_server_ws_frame(true, 0x1, reply.as_bytes()))
                .unwrap();
        }
    });

    let mut client = CdpClient::connect(port, "/devtools/page/T1").unwrap();
    let res_16 = client
        .call(serde_json::json!({"method": "Test.echo16", "params": {"blob": payload_16}}))
        .unwrap();
    assert_eq!(res_16["result"]["echo"].as_str().unwrap().len(), 4_096);

    let res_64 = client
        .call(serde_json::json!({"method": "Test.echo64", "params": {"blob": payload_64}}))
        .unwrap();
    assert_eq!(res_64["result"]["echo"].as_str().unwrap().len(), 70_000);
    server.join().unwrap();
}

#[test]
fn frame_locate_and_click_point_traverse_same_origin_and_cross_origin_iframes_on_mock_cdp() {
    use crate::cdp::CdpClient;
    use crate::frame;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let released =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Option<String>, String)>::new()));
    let released_server = std::sync::Arc::clone(&released);

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();

        loop {
            let mut head = [0_u8; 2];
            if stream.read_exact(&mut head).is_err() {
                break;
            }
            if head[0] & 0x0f == 0x8 {
                break;
            }
            let mut len = (head[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0_u8; 2];
                stream.read_exact(&mut ext).unwrap();
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0_u8; 8];
                stream.read_exact(&mut ext).unwrap();
                len = u64::from_be_bytes(ext) as usize;
            }
            let mut mask = [0_u8; 4];
            stream.read_exact(&mut mask).unwrap();
            let mut data = vec![0_u8; len];
            stream.read_exact(&mut data).unwrap();
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let msg: serde_json::Value =
                serde_json::from_str(&String::from_utf8(data).unwrap()).unwrap();
            let id = msg["id"].clone();
            let session_id = msg
                .get("sessionId")
                .and_then(|s| s.as_str())
                .map(str::to_string);
            let method = msg["method"].as_str().unwrap_or("");
            assert_ne!(
                method, "Target.getTargets",
                "enter_frame must not issue unused Target.getTargets"
            );

            let mut reply = match method {
                "Runtime.evaluate" => {
                    let expr = msg["params"]["expression"].as_str().unwrap_or("");
                    let ctx = msg["params"].get("contextId").and_then(|c| c.as_i64());
                    if expr.contains("iframe#same") {
                        assert_eq!(session_id, None);
                        assert_eq!(ctx, None);
                        serde_json::json!({"id": id, "result": {"result": {"objectId": "obj-same-iframe"}}})
                    } else if expr.contains("iframe#oop") {
                        assert_eq!(session_id, None);
                        assert_eq!(ctx, Some(77));
                        serde_json::json!({"id": id, "result": {"result": {"objectId": "obj-oop-iframe"}}})
                    } else if expr.contains("button#pay") {
                        assert_eq!(session_id.as_deref(), Some("oop-sess-1"));
                        assert_eq!(ctx, None);
                        serde_json::json!({"id": id, "result": {"result": {"objectId": "obj-pay-btn"}}})
                    } else {
                        serde_json::json!({"id": id, "result": {"result": {"value": {"url": "https://frame.test/", "iframes": []}}}})
                    }
                }
                "DOM.describeNode" => {
                    let obj = msg["params"]["objectId"].as_str().unwrap_or("");
                    let frame_id = match obj {
                        "obj-same-iframe" => "FRAME_SAME",
                        "obj-oop-iframe" => "FRAME_OOP",
                        other => panic!("unexpected describeNode objectId: {other}"),
                    };
                    serde_json::json!({"id": id, "result": {"node": {"nodeName": "IFRAME", "frameId": frame_id}}})
                }
                "Target.attachToTarget" => {
                    let target = msg["params"]["targetId"].as_str().unwrap_or("");
                    if target == "FRAME_SAME" {
                        serde_json::json!({"id": id, "error": {"code": -32602, "message": "No target with given id found"}})
                    } else if target == "FRAME_OOP" {
                        serde_json::json!({"id": id, "result": {"sessionId": "oop-sess-1"}})
                    } else {
                        panic!("unexpected attachToTarget: {target}");
                    }
                }
                "Page.createIsolatedWorld" => {
                    assert_eq!(msg["params"]["frameId"], "FRAME_SAME");
                    serde_json::json!({"id": id, "result": {"executionContextId": 77}})
                }
                "Runtime.callFunctionOn" => {
                    let obj = msg["params"]["objectId"].as_str().unwrap_or("");
                    let decl = msg["params"]["functionDeclaration"].as_str().unwrap_or("");
                    let val = if decl.contains("scrollIntoView") {
                        serde_json::Value::Null
                    } else if decl.contains("clientLeft") {
                        match obj {
                            "obj-same-iframe" => serde_json::json!({"x": 10.0, "y": 20.0}),
                            "obj-oop-iframe" => serde_json::json!({"x": 30.0, "y": 40.0}),
                            other => panic!("unexpected hop origin objectId: {other}"),
                        }
                    } else {
                        assert_eq!(obj, "obj-pay-btn");
                        assert_eq!(session_id.as_deref(), Some("oop-sess-1"));
                        serde_json::json!({"x": 5.0, "y": 8.0})
                    };
                    serde_json::json!({"id": id, "result": {"result": {"value": val}}})
                }
                "Runtime.releaseObject" => {
                    let obj = msg["params"]["objectId"].as_str().unwrap_or("").to_string();
                    released_server
                        .lock()
                        .unwrap()
                        .push((session_id.clone(), obj));
                    serde_json::json!({"id": id, "result": {}})
                }
                other => panic!("unexpected CDP method in frame test: {other}"),
            };
            if let Some(sid) = session_id {
                reply["sessionId"] = serde_json::Value::String(sid);
            }
            stream
                .write_all(&build_server_ws_frame(
                    true,
                    0x1,
                    reply.to_string().as_bytes(),
                ))
                .unwrap();
        }
    });

    let mut client = CdpClient::connect(port, "/devtools/page/T_FRAME").unwrap();
    let located = frame::locate(&mut client, "iframe#same >>> iframe#oop >>> button#pay").unwrap();
    let (x, y) = frame::click_point(&mut client, &located).unwrap();
    // Top viewport coordinates = same-origin iframe (10, 20) + OOP iframe (30, 40) + button center (5, 8).
    assert_eq!((x, y), (45.0, 68.0));
    located.release(&mut client);
    drop(client);
    server.join().unwrap();

    let released_items = released.lock().unwrap().clone();
    assert_eq!(
        released_items,
        vec![
            (None, "obj-same-iframe".to_string()),
            (None, "obj-oop-iframe".to_string()),
            (Some("oop-sess-1".to_string()), "obj-pay-btn".to_string()),
        ]
    );
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn next_bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn hostile_string(&mut self, min_len: usize, max_len: usize) -> String {
        const TOKENS: &[&str] = &[
            "a",
            "Z",
            "0",
            " ",
            "  ",
            "\t",
            "\n",
            "\r",
            "\r\n",
            "\0",
            "\x07",
            "\x1b",
            "%",
            "%20",
            "%25",
            "%0A",
            "%ZZ",
            "=",
            ",",
            "\"",
            "\\",
            "{",
            "}",
            "[",
            "]",
            "owned=false",
            "page=999",
            "target_id=SPOOF",
            "error=fake",
            "本文",
            "日本語",
            "🧪",
        ];
        let target_tokens = min_len + self.range(max_len.saturating_sub(min_len) + 1);
        let mut out = String::new();
        for _ in 0..target_tokens {
            out.push_str(TOKENS[self.range(TOKENS.len())]);
        }
        if min_len > 0 && out.is_empty() {
            out.push('x');
        }
        out
    }

    fn arbitrary_json(&mut self, depth: usize) -> serde_json::Value {
        if depth == 0 {
            return match self.range(6) {
                0 => serde_json::Value::Null,
                1 => serde_json::Value::Bool(self.next_bool()),
                2 => serde_json::json!(self.next_u64() % 100_000),
                3 => serde_json::Value::String(self.hostile_string(0, 6)),
                4 => serde_json::json!([]),
                _ => serde_json::json!({}),
            };
        }
        match self.range(6) {
            0 => serde_json::Value::Null,
            1 => serde_json::Value::Bool(self.next_bool()),
            2 => serde_json::json!((self.next_u64() % 10_000) as i64 - 5_000),
            3 => serde_json::Value::String(self.hostile_string(0, 8)),
            4 => {
                let len = self.range(4);
                let items: Vec<serde_json::Value> =
                    (0..len).map(|_| self.arbitrary_json(depth - 1)).collect();
                serde_json::Value::Array(items)
            }
            _ => {
                let len = self.range(4);
                let mut map = serde_json::Map::new();
                for idx in 0..len {
                    let key = if self.next_bool() {
                        format!("k{idx}_{}", self.hostile_string(0, 4))
                    } else {
                        self.hostile_string(0, 4)
                    };
                    map.insert(key, self.arbitrary_json(depth - 1));
                }
                serde_json::Value::Object(map)
            }
        }
    }
}

#[test]
fn pbt_format_session_line_and_control_error_roundtrip_arbitrary_strings() {
    use crate::cli::session_value;
    use crate::router::{
        SessionState, decode_control_error, format_control_error_line, format_session_line,
    };
    use std::time::{Duration, UNIX_EPOCH};

    let mut rng = SplitMix64::new(0xC0DE_CAFE_2026_0901);
    for case_idx in 0..500 {
        let id = format!("sess-{:016x}", rng.next_u64());
        let created_secs = rng.next_u64() % 2_000_000_000;
        let last_used_secs = created_secs + (rng.next_u64() % 10_000);
        let owned = rng.next_bool();
        let owner_pid = rng
            .next_bool()
            .then(|| (rng.next_u64() % 65_535) as u32 + 1);
        let page_id = rng.next_bool().then(|| rng.next_u64() % 1_000);
        let page_created_by_daemon = rng.next_bool();
        let page_url = rng.next_bool().then(|| rng.hostile_string(1, 12));
        let target_id = rng.next_bool().then(|| rng.hostile_string(1, 10));
        let snapshot_epoch = rng.next_u64() % 100_000;

        let state = SessionState {
            id: id.clone(),
            created_at: UNIX_EPOCH + Duration::from_secs(created_secs),
            last_used_at: UNIX_EPOCH + Duration::from_secs(last_used_secs),
            owned,
            owner_pid,
            owned_since: None,
            page_id,
            page_created_by_daemon,
            page_url: page_url.clone(),
            target_id: target_id.clone(),
            dialog_watcher: None,
            snapshot_epoch,
            uid_bindings: std::collections::HashMap::new(),
            page_ids_stale: false,
        };

        let wire = format_session_line(&state);
        assert!(
            !wire.contains('\n') && !wire.contains('\r'),
            "case {case_idx}: multiline session wire: {wire:?}"
        );
        let decoded = session_value(&wire);
        assert_eq!(decoded["SessionId"], id, "case {case_idx}");
        assert_eq!(decoded["Created"], created_secs, "case {case_idx}");
        assert_eq!(decoded["LastUsed"], last_used_secs, "case {case_idx}");
        assert_eq!(decoded["Owned"], owned, "case {case_idx}");
        assert_eq!(
            decoded["OwnerPid"],
            owner_pid
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}"
        );
        assert_eq!(
            decoded["Page"],
            page_id
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}"
        );
        assert_eq!(
            decoded["PageCreatedByDaemon"], page_created_by_daemon,
            "case {case_idx}"
        );
        assert_eq!(
            decoded["PageUrl"],
            page_url
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}: wire={wire:?}"
        );
        assert_eq!(
            decoded["TargetId"],
            target_id
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}: wire={wire:?}"
        );
        assert_eq!(decoded["SnapshotEpoch"], snapshot_epoch, "case {case_idx}");

        let err_msg = rng.hostile_string(0, 14);
        let err_wire = format_control_error_line(&err_msg);
        assert!(
            !err_wire.contains('\n') && !err_wire.contains('\r'),
            "case {case_idx}: multiline error wire: {err_wire:?}"
        );
        assert_eq!(
            decode_control_error(&err_wire).as_deref(),
            Some(err_msg.as_str()),
            "case {case_idx}"
        );
    }
}

#[test]
fn pbt_parse_shorthand_step_never_panics_and_matches_json_steps() {
    use crate::batch::{parse_shorthand_step, parse_steps};

    let mut rng = SplitMix64::new(0xB47C_4000_2026_0902);

    // 1. Arbitrary hostile inputs never panic.
    for _ in 0..500 {
        let raw = rng.hostile_string(0, 20);
        let _ = parse_shorthand_step(&raw);
        let _ = parse_steps(&[raw]);
    }

    // 2. Valid shorthand steps parse identically to their JSON step objects.
    const TOOLS: &[&str] = &[
        "goto",
        "evaluate_script",
        "take_snapshot",
        "click_selector",
        "navigate_page",
    ];
    const LABELS: &[&str] = &["step1", "nav_check", "title-read", "snap_0"];
    for case_idx in 0..300 {
        let (json_step, shorthand) = if rng.next_bool() {
            let tool = TOOLS[rng.range(TOOLS.len())];
            let args_val = serde_json::json!({
                "query": rng.hostile_string(0, 8),
                "nested": [rng.hostile_string(0, 5), {"eq": "a=b,c=d"}],
                "flag": rng.next_bool(),
            });
            let mut obj = serde_json::Map::new();
            let mut parts = vec![
                "Type=tool".to_string(),
                format!("Name={tool}"),
                format!("Args={}", serde_json::to_string(&args_val).unwrap()),
            ];
            obj.insert("Type".to_string(), serde_json::json!("tool"));
            obj.insert("Name".to_string(), serde_json::json!(tool));
            obj.insert("Args".to_string(), args_val);
            if rng.next_bool() {
                let label = LABELS[rng.range(LABELS.len())];
                parts.push(format!("Label={label}"));
                obj.insert("Label".to_string(), serde_json::json!(label));
            }
            if rng.next_bool() {
                let policy = if rng.next_bool() { "continue" } else { "stop" };
                parts.push(format!("OnError={policy}"));
                obj.insert("OnError".to_string(), serde_json::json!(policy));
            }
            (serde_json::Value::Object(obj), parts.join(","))
        } else {
            let ms = rng.next_u64() % 60_000;
            let mut obj = serde_json::Map::new();
            let mut parts = vec!["Type=sleep_ms".to_string(), format!("Ms={ms}")];
            obj.insert("Type".to_string(), serde_json::json!("sleep_ms"));
            obj.insert("Ms".to_string(), serde_json::json!(ms));
            if rng.next_bool() {
                let label = LABELS[rng.range(LABELS.len())];
                parts.push(format!("Label={label}"));
                obj.insert("Label".to_string(), serde_json::json!(label));
            }
            (serde_json::Value::Object(obj), parts.join(", "))
        };

        let from_shorthand = parse_steps(std::slice::from_ref(&shorthand))
            .unwrap_or_else(|err| panic!("case {case_idx} failed on {shorthand}: {err}"));
        let from_json = parse_steps(&[json_step.to_string()]).unwrap();
        assert_eq!(from_shorthand, from_json, "case {case_idx}: {shorthand}");
    }
}

#[test]
fn pbt_output_table_closes_borders_and_matches_display_widths_for_arbitrary_json() {
    use crate::output::{OutputFormat, Response, render};

    let mut rng = SplitMix64::new(0x7AB1_E000_2026_0903);
    for _ in 0..400 {
        let title = rng.hostile_string(0, 8);
        let value = rng.arbitrary_json(3);
        let rendered = render(&title, Response { value, text: None }, OutputFormat::Table).unwrap();
        for ch in rendered.chars() {
            assert!(
                ch == '\n' || !ch.is_control(),
                "unexpected control character {ch:?} in table:\n{rendered}"
            );
        }
        crate::output::tests::assert_closed_table_blocks(&rendered);
    }
}

#[test]
fn pbt_gate_enforces_reader_writer_exclusion_and_liveness() {
    use crate::mcp::{Gate, Queue};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut master_rng = SplitMix64::new(0x6A7E_5AFE_2026_0904);
    for schedule in 0..30 {
        let gate = Arc::new(Gate::default());
        let active_readers = Arc::new(AtomicUsize::new(0));
        let active_writers = Arc::new(AtomicUsize::new(0));
        let close_midway = schedule % 5 == 4;
        let mut handles = Vec::new();

        for worker in 0..6 {
            let seed = master_rng.next_u64() ^ ((worker as u64) << 16);
            let gate = Arc::clone(&gate);
            let active_readers = Arc::clone(&active_readers);
            let active_writers = Arc::clone(&active_writers);
            handles.push(std::thread::spawn(move || {
                let mut rng = SplitMix64::new(seed);
                for step in 0..12 {
                    if close_midway && worker == 0 && step == 6 {
                        gate.close();
                    }
                    let queue = match rng.range(3) {
                        0 => Queue::Page,
                        1 => Queue::Context,
                        _ => Queue::None,
                    };
                    let timeout = Duration::from_millis(1 + (rng.next_u64() % 15));
                    if let Ok(ticket) = Gate::enter(&gate, queue, timeout) {
                        match queue {
                            Queue::Page => {
                                let prev = active_readers.fetch_add(1, Ordering::SeqCst);
                                let _ = prev;
                                assert_eq!(
                                    active_writers.load(Ordering::SeqCst),
                                    0,
                                    "Page reader admitted while Context writer active"
                                );
                                if rng.next_bool() {
                                    std::thread::yield_now();
                                } else {
                                    std::thread::sleep(Duration::from_micros(
                                        50 + (rng.next_u64() % 400),
                                    ));
                                }
                                assert_eq!(
                                    active_writers.load(Ordering::SeqCst),
                                    0,
                                    "Context writer entered while Page reader active"
                                );
                                active_readers.fetch_sub(1, Ordering::SeqCst);
                            }
                            Queue::Context => {
                                let prev_w = active_writers.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(prev_w, 0, "two Context writers active simultaneously");
                                assert_eq!(
                                    active_readers.load(Ordering::SeqCst),
                                    0,
                                    "Context writer admitted while Page readers active"
                                );
                                if rng.next_bool() {
                                    std::thread::yield_now();
                                } else {
                                    std::thread::sleep(Duration::from_micros(
                                        50 + (rng.next_u64() % 400),
                                    ));
                                }
                                assert_eq!(
                                    active_readers.load(Ordering::SeqCst),
                                    0,
                                    "Page reader entered while Context writer active"
                                );
                                active_writers.fetch_sub(1, Ordering::SeqCst);
                            }
                            Queue::None => {
                                std::thread::yield_now();
                            }
                        }
                        drop(ticket);
                    }
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(active_readers.load(Ordering::SeqCst), 0);
        assert_eq!(active_writers.load(Ordering::SeqCst), 0);
        let (readers, writer, waiting_writers, closed) = gate.snapshot_state();
        assert_eq!(readers, 0, "schedule {schedule}");
        assert!(!writer, "schedule {schedule}");
        assert_eq!(waiting_writers, 0, "schedule {schedule}");
        assert_eq!(closed, close_midway, "schedule {schedule}");
    }
}
