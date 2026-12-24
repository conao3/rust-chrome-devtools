//! Definitions of the daemon-native tools and the rules that select them.

use crate::config::Profile;
use crate::tool_filter::DisabledTools;
use crate::tool_filter::INTERNAL_TOOLS;
use crate::tool_filter::called_tool;
use crate::tool_filter::internal_call_error;
use crate::tool_filter::tool_names;

pub(crate) fn is_native_tool(name: &str) -> bool {
    matches!(
        name,
        "goto"
            | "screenshot_quiet"
            | "wait_for_js"
            | "click_at"
            | "click_selector"
            | "click_text"
            | "list_clickables"
            | "dispatch_key"
            | "set_file_input"
            | "type_into"
            | "close_page_quiet"
            | "print_pdf_quiet"
            | "evaluate_script"
            | "navigate_page"
    )
}

/// Whether the daemon runs this call itself. `evaluate_script` with element uids in `args` needs
/// chrome-devtools-mcp's snapshot, so that call goes to MCP.
pub(crate) fn runs_natively(name: &str, arguments: Option<&serde_json::Value>) -> bool {
    if !is_native_tool(name) {
        return false;
    }
    match name {
        "evaluate_script" => !arguments
            .and_then(|arguments| arguments.get("args"))
            .and_then(|args| args.as_array())
            .is_some_and(|args| !args.is_empty()),
        _ => true,
    }
}

pub(in crate::router) fn native_tool_defs() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "goto",
            "description": "Daemon-native: navigate the session page with CDP without bringing Chrome to the front, then wait for page readiness, a selector, or a JavaScript expression.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "waitSelector": {"type": "string", "description": "CSS selector to wait for after navigation"},
                    "waitExpression": {"type": "string", "description": "JS expression to wait for after navigation; mutually exclusive with waitSelector"},
                    "timeout": {"type": "number", "description": "max wait in ms (default 30000, max 120000)"},
                    "interval": {"type": "number", "description": "poll interval in ms (default 250)"}
                },
                "required": ["url"]
            }
        }),
        serde_json::json!({
            "name": "screenshot_quiet",
            "description": "Daemon-native: capture the session page directly with CDP (the visible viewport by default, the whole page with fullPage, or one element with selector), without selecting or foregrounding the page and without entering chrome-devtools-mcp's queues.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filePath": {"type": "string", "description": "absolute output path under HOME or the OS temp directory"},
                    "format": {"type": "string", "enum": ["png", "jpeg", "webp"], "description": "default png"},
                    "quality": {"type": "number", "description": "JPEG/WebP quality from 0 to 100"},
                    "fullPage": {"type": "boolean", "description": "capture the whole scrollable page instead of the viewport"},
                    "selector": {"type": "string", "description": "CSS selector (top document) of the element to capture; mutually exclusive with fullPage"}
                },
                "required": ["filePath"]
            }
        }),
        serde_json::json!({
            "name": "wait_for_js",
            "description": "Daemon-native: poll a JavaScript expression (or CSS selector) on the session page until it becomes truthy. Lightweight (no snapshot). Prefer this over fixed sleeps for SPA rendering waits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expression": {"type": "string", "description": "JS expression evaluated on the page; resolves when truthy"},
                    "selector": {"type": "string", "description": "CSS selector; resolves when it matches an element (alternative to expression)"},
                    "timeout": {"type": "number", "description": "max wait in ms (default 30000, max 120000)"},
                    "interval": {"type": "number", "description": "poll interval in ms (default 500)"}
                }
            }
        }),
        serde_json::json!({
            "name": "click_at",
            "description": "Daemon-native: dispatch a raw left click at viewport coordinates via CDP Input.dispatchMouseEvent. Works without a snapshot (use on pages too large for take_snapshot).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number"}
                },
                "required": ["x", "y"]
            }
        }),
        serde_json::json!({
            "name": "click_selector",
            "description": "Daemon-native: scroll the first element matching a CSS selector into view and click its center via CDP. Works without a snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS selector; prefix iframe selectors with >>> to reach inside iframes, e.g. iframe#a >>> input"}
                },
                "required": ["selector"]
            }
        }),
        serde_json::json!({
            "name": "click_text",
            "description": "Daemon-native: click a visible clickable element (link, button, input, ...) chosen by its visible text or aria-label, resolved in the page at call time, so no snapshot uid is needed. Top frame only; for elements inside iframes use click_selector. If several elements match, the error lists them with the numbers list_clickables shows; pass index to pick one.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "visible text or aria-label to match; case and whitespace are normalized"},
                    "exact": {"type": "boolean", "description": "match the whole label instead of a substring (default false)"},
                    "index": {"type": "number", "description": "1-based number from list_clickables, to disambiguate when text matches several elements"}
                },
                "required": ["text"]
            }
        }),
        serde_json::json!({
            "name": "list_clickables",
            "description": "Daemon-native: list the visible clickable elements of the top frame (links, buttons, inputs, ...) as compact numbered lines, without a full snapshot. The numbers are the index values click_text accepts. Top frame only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filter": {"type": "string", "description": "only list elements whose label contains this text"}
                },
                "required": []
            }
        }),
        serde_json::json!({
            "name": "dispatch_key",
            "description": "Daemon-native: dispatch a single key press (e.g. Escape, Enter, ArrowDown, Tab, or a single character) via CDP Input.dispatchKeyEvent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "modifiers": {"type": "number", "description": "bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8"}
                },
                "required": ["key"]
            }
        }),
        serde_json::json!({
            "name": "set_file_input",
            "description": "Daemon-native: attach files to the input[type=file] matched by a CSS selector via CDP DOM.setFileInputFiles. No snapshot and no file chooser, so it stays inside the session page and picks the exact input on pages that have several.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS selector for an input[type=file] on the session page; prefix iframe selectors with >>> to reach inside iframes, e.g. iframe#a >>> input[type=file]"},
                    "filePaths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "absolute paths under $HOME or the OS temp directory"
                    }
                },
                "required": ["selector", "filePaths"]
            }
        }),
        serde_json::json!({
            "name": "print_pdf_quiet",
            "description": "Daemon-native: save the session page as a PDF with Page.printToPDF, without foregrounding the tab or entering chrome-devtools-mcp's queues. Use it to keep invoices, receipts and emails as they were rendered. filePath must be absolute and under $HOME or the OS temp directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filePath": {"type": "string"},
                    "landscape": {"type": "boolean", "description": "default false"},
                    "printBackground": {"type": "boolean", "description": "default true"},
                    "scale": {"type": "number", "description": "0.1 to 2.0"}
                },
                "required": ["filePath"]
            }
        }),
        serde_json::json!({
            "name": "close_page_quiet",
            "description": "Daemon-native: close the session's own tab through the DevTools HTTP endpoint. The MCP close_page is a whole-browser call that waits for every running page call, including one stuck on the tab (a JavaScript dialog, a tool that never returns); closing the tab ends that call. A tab that another session opened is refused. The session picks up a fresh tab on its next call.",
            "inputSchema": {"type": "object", "properties": {}}
        }),
        serde_json::json!({
            "name": "type_into",
            "description": "Daemon-native: focus the element matched by a CSS selector and insert text with CDP Input.insertText. Use when a native value setter plus an input event does not reach the framework state (some React-based ATS forms).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS selector; prefix iframe selectors with >>> to reach inside iframes, e.g. iframe#a >>> input"},
                    "text": {"type": "string"},
                    "clear": {"type": "boolean", "description": "select all and delete before inserting (default false)"}
                },
                "required": ["selector", "text"]
            }
        }),
        serde_json::json!({
            "name": "evaluate_script",
            "description": "Daemon-native (same arguments and output as chrome-devtools-mcp): evaluate JavaScript in the session page with CDP Runtime.evaluate, on its own connection, outside chrome-devtools-mcp, where evaluate_script is a whole-browser call that waits for and holds up every session. Returns the result as JSON, so returned values have to be JSON-serializable. Calls with element uids in args are passed to chrome-devtools-mcp. JavaScript dialogs follow the daemon's policy (alert and beforeunload accepted, confirm and prompt dismissed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "function": {"type": "string", "description": "JavaScript source to execute in the page. Provide either this or sourcePath. With format \"function\" (default) it is a function declaration, called with no arguments and awaited, e.g. `() => document.title` or `async () => (await fetch(\"/api\")).status`."},
                    "sourcePath": {"type": "string", "description": "Absolute path of a JavaScript file under HOME or the OS temp directory; provide either this or function."},
                    "format": {"type": "string", "enum": ["function", "script"], "description": "\"function\" (default) treats the source as a function declaration; \"script\" evaluates it as classic JavaScript (a promise result is awaited) and does not take args."},
                    "args": {"type": "array", "items": {"type": "string", "description": "The uid of an element on the page from the page content snapshot"}, "description": "Element uids from take_snapshot to pass to the function; such a call is run by chrome-devtools-mcp."},
                    "filePath": {"type": "string", "description": "Absolute path under HOME or the OS temp directory to save the output to (its extension becomes .json); omit to return the output inline."},
                    "waitForStableDom": {"type": "boolean", "description": "Wait, after the script, until the DOM has not changed for 100ms (at most 3s). Pass false if the script only reads data. Defaults to true."},
                    "timeout": {"type": "number", "description": "max time for the script in ms (default 120000, max 300000)"}
                }
            }
        }),
        serde_json::json!({
            "name": "navigate_page",
            "description": "Daemon-native (same arguments and output as chrome-devtools-mcp): go to a URL, or back, forward, or reload, in the session page with CDP, then wait until the new document has loaded. Runs on its own connection, outside chrome-devtools-mcp's queues.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": {"type": "string", "enum": ["url", "back", "forward", "reload"], "description": "Navigate the page by URL, back or forward in history, or reload (default url when url is given)."},
                    "url": {"type": "string", "description": "Target URL (only type=url)"},
                    "ignoreCache": {"type": "boolean", "description": "Whether to ignore cache on reload."},
                    "timeout": {"type": "integer", "description": "Maximum wait time in milliseconds (default 30000, max 120000; 0 means the default)."},
                    "initScript": {"type": "string", "description": "A JavaScript script to be executed on each new document before any other scripts for the next navigation."},
                    "handleBeforeUnload": {"type": "string", "enum": ["accept"], "description": "beforeunload dialogs are accepted; \"dismiss\" is refused."}
                }
            }
        }),
    ]
}

pub(crate) fn inject_native_tool_defs(line: &str) -> String {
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
    let native = native_tool_defs();
    // A tool the daemon serves under chrome-devtools-mcp's name (evaluate_script, navigate_page)
    // replaces MCP's definition instead of appearing twice.
    tools.retain(|tool| {
        let name = tool.get("name").and_then(|name| name.as_str());
        !native
            .iter()
            .any(|def| def.get("name").and_then(|name| name.as_str()) == name)
    });
    tools.extend(native);
    value.to_string()
}

/// Logs, once per daemon, the `disabled_tools` patterns that match no tool in `tools/list`.
pub(in crate::router) fn log_unmatched_disabled_tools(
    disabled: &DisabledTools,
    tools_list_line: &str,
) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let names = tool_names(tools_list_line);
    if names.is_empty() {
        return;
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let unmatched = disabled.unmatched(&names);
    if unmatched.is_empty() {
        return;
    }
    LOGGED.call_once(|| {
        eprintln!(
            "warning: disabled_tools entries match no tool: {}",
            unmatched.join(",")
        );
    });
}

/// The daemon's answer to a client `tools/call` of a disabled tool, or `None` when `value` is not
/// one.
pub(in crate::router) fn disabled_tool_response_for_value(
    profile: &Profile,
    value: &serde_json::Value,
) -> Option<Vec<String>> {
    let tool = called_tool(value)?;
    let message = if INTERNAL_TOOLS.contains(&tool) {
        internal_call_error(tool)
    } else {
        let disabled = DisabledTools::for_profile(profile);
        if !disabled.is_disabled(tool) {
            return None;
        }
        disabled.call_error(tool, &profile.name)
    };
    eprintln!("disabled_tool_call tool={tool}");
    // A call without an id is a notification: refuse it without an answer.
    let Some(id) = value.get("id").cloned() else {
        return Some(Vec::new());
    };
    Some(native_tool_response(id, message, true))
}

pub(in crate::router) fn native_tool_response(
    id: serde_json::Value,
    text: String,
    is_error: bool,
) -> Vec<String> {
    let mut result = serde_json::json!({
        "content": [{"type": "text", "text": text}]
    });
    if is_error {
        result["isError"] = serde_json::json!(true);
    }
    vec![
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        })
        .to_string(),
    ]
}
