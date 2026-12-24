//! `disabled_tools` and tool definitions.

use crate::router::*;
use crate::tool_filter::*;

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
