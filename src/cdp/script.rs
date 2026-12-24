//! `evaluate_script`.

use super::*;
use serde_json::Value;
use std::time::Duration;

/// How `evaluate_script` interprets its source, as chrome-devtools-mcp does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScriptFormat {
    /// A function declaration; the daemon calls it with no arguments and awaits the result.
    Function,
    /// Classic JavaScript evaluated as is; a promise result is awaited.
    Script,
}

/// The page-side wrapper of a `function` source: call it, await it, and return
/// `JSON.stringify` of the result. A thrown value that is not an Error becomes one, so its text
/// survives, as in chrome-devtools-mcp.
pub(crate) fn evaluate_function_expression(source: &str) -> String {
    let source = source.trim_end();
    let source = source.strip_suffix(';').unwrap_or(source);
    format!(
        "(async () => {{ const __cdtFn = (\n{source}\n); try {{ return JSON.stringify(await __cdtFn()); }} catch (err) {{ if (err instanceof Error || (typeof err === 'object' && err !== null && typeof err.message === 'string')) {{ throw err; }} let message; try {{ message = typeof err === 'object' && err !== null ? JSON.stringify(err) : String(err); }} catch {{ message = String(err); }} throw new Error(message); }} }})()"
    )
}

pub(crate) fn exception_text(details: &Value) -> String {
    details
        .get("exception")
        .and_then(|exception| exception.get("description"))
        .and_then(|description| description.as_str())
        .or_else(|| details.get("text").and_then(|text| text.as_str()))
        .unwrap_or("unknown evaluation error")
        .to_string()
}

/// `JSON.stringify` of a primitive `RemoteObject` that has no objectId, or `None` for
/// `undefined`.
pub(crate) fn stringify_primitive(remote: &Value) -> Result<Option<String>, String> {
    if remote.get("type").and_then(|value| value.as_str()) == Some("undefined") {
        return Ok(None);
    }
    if let Some(unserializable) = remote
        .get("unserializableValue")
        .and_then(|value| value.as_str())
    {
        return match unserializable {
            "-0" => Ok(Some("0".to_string())),
            value if value.ends_with('n') => {
                Err("TypeError: Do not know how to serialize a BigInt".to_string())
            }
            _ => Ok(Some("null".to_string())),
        };
    }
    Ok(Some(
        remote
            .get("value")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string(),
    ))
}

pub(super) fn evaluation_error(error: String) -> String {
    if is_transient_navigation_error(&error) {
        format!(
            "{error} (the page navigated while the script ran, so its result was lost; wait for the new page with wait_for_js and read it again)"
        )
    } else if error.starts_with("failed to read CDP WebSocket frame") {
        format!(
            "the script did not finish before the timeout (raise timeout, up to 300000ms, for a slow script): {error}"
        )
    } else {
        error
    }
}

/// Runs `source` in the session's tab with `Runtime.evaluate` and returns what
/// chrome-devtools-mcp's `evaluate_script` would print: the `JSON.stringify` text of the result,
/// or `None` for `undefined`. The call waits on its own CDP connection, never in
/// chrome-devtools-mcp's queues.
pub(crate) fn evaluate_script(
    port: u16,
    target_id: &str,
    source: &str,
    format: ScriptFormat,
    timeout: Duration,
    wait_for_stable_dom: bool,
) -> Result<Option<String>, String> {
    let mut client = connect_page_client(port, target_id)?;
    client.set_read_timeout(timeout)?;
    let output = match format {
        ScriptFormat::Function => {
            let response = client
                .call(serde_json::json!({
                    "method": "Runtime.evaluate",
                    "params": {
                        "expression": evaluate_function_expression(source),
                        "awaitPromise": true,
                        "returnByValue": true,
                        "userGesture": true
                    }
                }))
                .map_err(evaluation_error)?;
            let result = response
                .get("result")
                .ok_or_else(|| "Runtime.evaluate returned no result".to_string())?;
            if let Some(details) = result.get("exceptionDetails") {
                return Err(evaluation_error(exception_text(details)));
            }
            let remote = result.get("result").cloned().unwrap_or(Value::Null);
            remote
                .get("value")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        }
        ScriptFormat::Script => {
            let response = client
                .call(serde_json::json!({
                    "method": "Runtime.evaluate",
                    "params": {
                        "expression": source,
                        "awaitPromise": true,
                        "returnByValue": false,
                        "userGesture": true,
                        "objectGroup": "cdt-evaluate-script"
                    }
                }))
                .map_err(evaluation_error)?;
            let result = response
                .get("result")
                .ok_or_else(|| "Runtime.evaluate returned no result".to_string())?;
            if let Some(details) = result.get("exceptionDetails") {
                return Err(evaluation_error(exception_text(details)));
            }
            let remote = result.get("result").cloned().unwrap_or(Value::Null);
            let output = match remote.get("objectId").and_then(|value| value.as_str()) {
                Some(object_id) => {
                    let response = client
                        .call(serde_json::json!({
                            "method": "Runtime.callFunctionOn",
                            "params": {
                                "objectId": object_id,
                                "functionDeclaration": "function () { return JSON.stringify(this); }",
                                "returnByValue": true
                            }
                        }))
                        .map_err(evaluation_error);
                    let _ = client.call(serde_json::json!({
                        "method": "Runtime.releaseObjectGroup",
                        "params": { "objectGroup": "cdt-evaluate-script" }
                    }));
                    let response = response?;
                    let result = response
                        .get("result")
                        .ok_or_else(|| "Runtime.callFunctionOn returned no result".to_string())?;
                    if let Some(details) = result.get("exceptionDetails") {
                        return Err(evaluation_error(exception_text(details)));
                    }
                    result
                        .get("result")
                        .and_then(|remote| remote.get("value"))
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                }
                None => stringify_primitive(&remote)?,
            };
            output
        }
    };
    if wait_for_stable_dom {
        wait_for_stable_dom_after(&mut client);
    }
    Ok(output)
}
