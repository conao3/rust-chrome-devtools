//! Tools the daemon hides from its clients (`disabled_tools`).
//!
//! A disabled tool is removed from the daemon's `tools/list` answer, and a client `tools/call` of
//! it is answered by the daemon with an error result that names the replacement. Internal tools
//! (`INTERNAL_TOOLS`) are hidden and refused the same way. The check applies only to requests from
//! clients; the daemon's own MCP calls (page allocation, the liveness probe) are not filtered.

use crate::config::{CONFIG_RELATIVE_PATH, Profile};
use std::env;

/// Environment variable that replaces the profile's `disabled_tools` setting in the daemon.
pub(crate) const DISABLED_TOOLS_ENV: &str = "CHROME_DEVTOOLS_DISABLED_TOOLS";

/// Tools the daemon uses for itself and never offers to clients, whatever `disabled_tools` says.
pub(crate) const INTERNAL_TOOLS: &[&str] = &[crate::mcp::PAGE_ID_FOR_TARGET];

/// The error text for a client call of an internal tool.
pub(crate) fn internal_call_error(tool: &str) -> String {
    format!("tool {tool} is used by the daemon itself and is not offered to clients.")
}

/// Tools disabled when neither the environment nor the profile sets a list.
pub(crate) const DEFAULT_DISABLED_TOOLS: &[&str] = &[
    "take_screenshot",
    "lighthouse_audit",
    "take_heapsnapshot",
    "performance_*",
    "screencast_*",
    "wait_for",
    "resize_page",
    "open_devtools",
    "reveal_in_devtools",
];

/// Where the effective list came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisabledToolsSource {
    Env,
    Config,
    Default,
}

impl DisabledToolsSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            DisabledToolsSource::Env => "env",
            DisabledToolsSource::Config => "config",
            DisabledToolsSource::Default => "default",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DisabledTools {
    pub(crate) patterns: Vec<String>,
    pub(crate) source: DisabledToolsSource,
}

/// Replacement for a tool, shown in the error of a disabled tool when the replacement itself is
/// not disabled.
pub(crate) const ALTERNATIVES: &[(&str, &str, &str)] = &[
    (
        "take_screenshot",
        "screenshot_quiet",
        "screenshot_quiet {filePath, format?, quality?, fullPage?, selector?}",
    ),
    (
        "wait_for",
        "wait_for_js",
        "wait_for_js {expression | selector, timeout?} (text: expression \"document.body.innerText.includes('...')\")",
    ),
    (
        "resize_page",
        "emulate",
        "emulate {viewport: \"<width>x<height>x<devicePixelRatio>\"}, which changes only the session's tab",
    ),
    (
        "click",
        "click_selector",
        "click_selector {selector} or click_at {x, y}",
    ),
    (
        "open_devtools",
        "evaluate_script",
        "evaluate_script, take_snapshot, list_console_messages or list_network_requests on the session's tab",
    ),
    (
        "reveal_in_devtools",
        "evaluate_script",
        "evaluate_script, take_snapshot, list_console_messages or list_network_requests on the session's tab",
    ),
    ("close_page", "close_page_quiet", "close_page_quiet"),
    (
        "upload_file",
        "set_file_input",
        "set_file_input {selector, filePaths}",
    ),
    (
        "type_text",
        "type_into",
        "type_into {selector, text, clear?}",
    ),
];

/// Splits a `disabled_tools` value into patterns. Entries are separated by commas or whitespace;
/// empty entries are dropped, so an empty value means "disable nothing". A pattern is a tool name
/// (letters, digits, `_`, `-`), optionally ending in `*` to match every tool starting with the
/// rest; `*` alone matches every tool.
pub(crate) fn parse_disabled_tools(value: &str) -> Result<Vec<String>, String> {
    let mut patterns = Vec::new();
    for entry in value
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|entry| !entry.is_empty())
    {
        let name = entry.strip_suffix('*').unwrap_or(entry);
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(format!(
                "invalid disabled_tools entry {entry:?}: use a tool name, optionally ending in *"
            ));
        }
        if !patterns.iter().any(|pattern| pattern == entry) {
            patterns.push(entry.to_string());
        }
    }
    Ok(patterns)
}

pub(crate) fn pattern_matches(pattern: &str, tool: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => tool.starts_with(prefix),
        None => pattern == tool,
    }
}

impl DisabledTools {
    /// The list the daemon of `profile` applies: `CHROME_DEVTOOLS_DISABLED_TOOLS` when set (even
    /// when empty), else the profile's `disabled_tools`, else [`DEFAULT_DISABLED_TOOLS`].
    pub(crate) fn for_profile(profile: &Profile) -> Self {
        Self::resolve(
            env::var(DISABLED_TOOLS_ENV).ok().as_deref(),
            profile.disabled_tools.as_deref(),
        )
    }

    pub(crate) fn resolve(env_value: Option<&str>, profile_value: Option<&str>) -> Self {
        if let Some(value) = env_value {
            match parse_disabled_tools(value) {
                Ok(patterns) => {
                    return Self {
                        patterns,
                        source: DisabledToolsSource::Env,
                    };
                }
                Err(error) => {
                    static WARNED: std::sync::Once = std::sync::Once::new();
                    WARNED.call_once(|| {
                        eprintln!("warning: ignoring {DISABLED_TOOLS_ENV}: {error}");
                    });
                }
            }
        }
        if let Some(value) = profile_value {
            // The config parser has validated the value already.
            if let Ok(patterns) = parse_disabled_tools(value) {
                return Self {
                    patterns,
                    source: DisabledToolsSource::Config,
                };
            }
        }
        Self {
            patterns: DEFAULT_DISABLED_TOOLS
                .iter()
                .map(|tool| tool.to_string())
                .collect(),
            source: DisabledToolsSource::Default,
        }
    }

    pub(crate) fn is_disabled(&self, tool: &str) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern_matches(pattern, tool))
    }

    /// Comma-separated patterns, as `daemon get-daemon-status` shows them.
    pub(crate) fn joined(&self) -> String {
        self.patterns.join(",")
    }

    /// Patterns that match none of `tools`: misspelled names or tools this MCP version lacks.
    pub(crate) fn unmatched<'a>(&'a self, tools: &[&str]) -> Vec<&'a str> {
        self.patterns
            .iter()
            .filter(|pattern| !tools.iter().any(|tool| pattern_matches(pattern, tool)))
            .map(String::as_str)
            .collect()
    }

    /// The error text for a client call of the disabled `tool`.
    pub(crate) fn call_error(&self, tool: &str, profile: &str) -> String {
        let mut message = format!(
            "tool {tool} is disabled on the daemon of profile {profile} (disabled_tools={} from {}).",
            self.joined(),
            self.source.label()
        );
        if let Some((_, _, usage)) = ALTERNATIVES
            .iter()
            .find(|(disabled, replacement, _)| *disabled == tool && !self.is_disabled(replacement))
        {
            message.push_str(&format!(" Use {usage} instead."));
        }
        message.push_str(&format!(
            " To change the list, set disabled_tools for the profile in ~/{CONFIG_RELATIVE_PATH} or {DISABLED_TOOLS_ENV} in the daemon's environment, then restart the daemon."
        ));
        message
    }

    /// Removes disabled tools from a `tools/list` response line. Lines that are not a successful
    /// `tools/list` response are returned unchanged.
    pub(crate) fn filter_tools_list(&self, line: &str) -> String {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
            return line.to_string();
        };
        let Some(tools) = value
            .get_mut("result")
            .and_then(|result| result.get_mut("tools"))
            .and_then(|tools| tools.as_array_mut())
        else {
            return line.to_string();
        };
        tools.retain(|tool| {
            tool.get("name")
                .and_then(|name| name.as_str())
                .is_none_or(|name| !self.is_disabled(name) && !INTERNAL_TOOLS.contains(&name))
        });
        value.to_string()
    }
}

/// Tool names listed in a `tools/list` response line.
pub(crate) fn tool_names(line: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.pointer("/result/tools").cloned())
        .and_then(|tools| {
            tools.as_array().map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(|name| name.as_str()))
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// The `tools/call` tool name of a request line, if the line is one.
pub(crate) fn called_tool(value: &serde_json::Value) -> Option<&str> {
    if value.get("method").and_then(|method| method.as_str()) != Some("tools/call") {
        return None;
    }
    value
        .get("params")
        .and_then(|params| params.get("name"))
        .and_then(|name| name.as_str())
}
