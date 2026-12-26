//! `mcp run-batch`.

use crate::harness::*;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

#[test]
fn smoke_session_create_and_batch() {
    let mut env = TestEnv::new("smoke");
    env.start_daemon();
    let session = env.create_session();

    let script = env.home.join("batch.json");
    fs::write(
        &script,
        r#"[{"Type":"tool","Name":"take_snapshot","Args":{}}]"#,
    )
    .unwrap();
    let steps = format!("file://{}", script.display());
    let (ok, output) = env.run_cli(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        &session,
        "--steps",
        &steps,
    ]);
    assert!(ok, "batch failed: {output}");
    assert!(output.contains("snapshot page="), "batch output: {output}");
}

#[test]
fn batch_failure_emits_json_error_on_stdout() {
    let mut env = TestEnv::new("batcherr");
    env.start_daemon();
    let script = env.home.join("batch.json");
    fs::write(
        &script,
        r#"[{"Type":"tool","Name":"take_snapshot","Args":{}}]"#,
    )
    .unwrap();
    let steps = format!("file://{}", script.display());
    let output = env
        .cli()
        .args([
            "mcp",
            "run-batch",
            "--profile",
            "default",
            "--session-id",
            "sess-bogus",
            "--steps",
            &steps,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(254));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    assert_eq!(parsed["Steps"], serde_json::json!([]));
    assert!(
        parsed["Error"]
            .as_str()
            .unwrap()
            .contains("unknown session")
    );
}

pub(crate) fn write_script(env: &TestEnv, body: &str) -> PathBuf {
    let script = env.home.join("script.json");
    fs::write(&script, body).unwrap();
    script
}

pub(crate) fn batch_args(session: &str, script: &Path) -> Vec<String> {
    [
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        session,
        "--steps",
        &format!("file://{}", script.display()),
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

pub(crate) fn arg_refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

#[test]
fn batch_treats_a_navigation_context_loss_as_navigated() {
    let mut env = TestEnv::new("batchnav");
    env.start_daemon();
    let session = env.create_session();
    let script = write_script(
        &env,
        r#"[{"Type":"tool","Name":"navigating_click","Label":"nav"},{"Type":"tool","Name":"take_snapshot","Label":"after"}]"#,
    );
    let mut args = batch_args(&session, &script);
    args.push("--fail-fast".to_string());
    let (ok, value, output) = env.run_json(&arg_refs(&args));
    assert!(ok, "batch failed: {output}");
    let results = &value["Steps"];
    assert_eq!(results[0]["Navigated"], serde_json::json!(true));
    assert_eq!(results[0]["Error"], serde_json::Value::Null);
    assert_eq!(results[0]["Result"]["isError"], serde_json::json!(false));
    assert!(
        results[1]["Result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("snapshot page="),
        "output: {output}"
    );
    assert!(results[1].get("Navigated").is_none());
}

#[test]
fn batch_rejects_a_sleep_tool_step_before_running_anything() {
    let env = TestEnv::new("batchsleep");
    let script = write_script(
        &env,
        r#"[{"Type":"tool","Name":"take_snapshot"},{"Type":"tool","Name":"sleep_ms","Args":{"ms":1000}}]"#,
    );
    let output = env
        .cli()
        .args(batch_args("sess-bogus", &script))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(252));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("step 2: 'sleep_ms' is a step type, not a tool")
            && error.contains("Step types: tool, sleep_ms"),
        "error: {error}"
    );
}

#[test]
fn batch_reports_the_keys_of_a_step_without_type() {
    let env = TestEnv::new("batchkeys");
    let script = write_script(&env, r#"[{"Name":"take_snapshot","Args":{}}]"#);
    let (ok, output) = env.run_cli(&arg_refs(&batch_args("sess-bogus", &script)));
    assert!(!ok);
    assert!(
        output.contains("step 1 missing 'Type' (found: Name, Args)"),
        "output: {output}"
    );
}

#[test]
fn batch_rejects_a_mistyped_reference_before_running_anything() {
    // No daemon runs, so reaching the first step would end in a target error instead.
    let env = TestEnv::new("batchref");
    let script = write_script(
        &env,
        r#"[{"Type":"tool","Name":"take_snapshot"},{"Type":"tool","Name":"goto","Args":{"x":{"$ref":1}}}]"#,
    );
    let output = env
        .cli()
        .args(batch_args("sess-bogus", &script))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(252));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"Steps": [], "Error": "$ref must be a string"})
    );
}
