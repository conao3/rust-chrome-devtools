//! Batch steps.

use crate::batch::*;
use crate::tests::config::*;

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
fn validate_refs_agrees_with_resolve_refs_on_every_reference_shape() {
    for (arguments, valid) in [
        (serde_json::json!({"x": {"$ref": "a.b"}}), true),
        (serde_json::json!({"x": {"$ref": 1, "y": 2}}), true),
        (serde_json::json!({"$ref": 1}), false),
        (serde_json::json!({"x": [{"y": {"$ref": null}}]}), false),
    ] {
        assert_eq!(validate_refs(&arguments).is_ok(), valid, "{arguments}");
        assert_eq!(
            validate_refs(&arguments).err(),
            resolve_refs(arguments, &[]).err()
        );
    }
}

#[test]
fn resolve_path_indexes_by_segment_and_returns_null_when_a_segment_is_missing() {
    let results = vec![
        serde_json::json!({"Label": "a", "Result": [{"t": 1}]}),
        serde_json::json!({"Label": "a", "Result": 2}),
        serde_json::json!({"Label": "", "Result": {"": 3}}),
    ];
    assert_eq!(resolve_path("a", &results), results[0]);
    assert_eq!(resolve_path("a.Result.0.t", &results), 1);
    assert_eq!(resolve_path(".Result.", &results), 3);
    for missing in ["b", "a.Result.1", "a.Result.0.t.u", "a.x.y", "a."] {
        assert_eq!(
            resolve_path(missing, &results),
            serde_json::Value::Null,
            "{missing}"
        );
    }
}
