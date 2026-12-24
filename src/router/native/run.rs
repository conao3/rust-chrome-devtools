//! Execution of the daemon-native tools over CDP.

use crate::cdp;
use crate::config::Profile;
use crate::daemon::current_port;
use crate::router::*;
use std::time::Duration;

pub(in crate::router) fn run_native_tool(
    profile: &Profile,
    sessions: &SharedSessions,
    session_id: Option<&str>,
    target_id: &str,
    name: &str,
    arguments: &serde_json::Value,
) -> Result<String, String> {
    let port = current_port(profile).ok_or_else(|| "missing DevTools port".to_string())?;
    match name {
        "goto" => {
            let url = arguments
                .get("url")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "goto requires 'url'".to_string())?;
            let selector = arguments
                .get("waitSelector")
                .and_then(|value| value.as_str());
            let expression = arguments
                .get("waitExpression")
                .and_then(|value| value.as_str());
            if selector.is_some() && expression.is_some() {
                return Err("goto accepts only one of waitSelector or waitExpression".into());
            }
            let wait_expression = match (selector, expression) {
                (Some(selector), None) => {
                    format!("document.querySelector({})", serde_json::json!(selector))
                }
                (None, Some(expression)) => expression.to_string(),
                (None, None) => "document.readyState === 'complete'".to_string(),
                _ => unreachable!(),
            };
            let timeout = arguments
                .get("timeout")
                .and_then(|value| value.as_u64())
                .unwrap_or(30_000)
                .clamp(100, 120_000);
            let interval = arguments
                .get("interval")
                .and_then(|value| value.as_u64())
                .unwrap_or(250)
                .clamp(50, 10_000);
            let (elapsed, final_url) = cdp::goto(
                port,
                target_id,
                url,
                &wait_expression,
                Duration::from_millis(timeout),
                Duration::from_millis(interval),
            )?;
            if let Some(session_id) = session_id {
                if let Some(page_id) = session_page(sessions, session_id) {
                    record_session_page(
                        sessions,
                        session_id,
                        page_id,
                        session_page_created_by_daemon(sessions, session_id),
                        Some(final_url.clone()),
                    )?;
                }
            }
            Ok(format!(
                "navigated to {final_url}; condition became truthy after {}ms",
                elapsed.as_millis()
            ))
        }
        "screenshot_quiet" => {
            let file_path = arguments
                .get("filePath")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "screenshot_quiet requires 'filePath'".to_string())?;
            let format = arguments
                .get("format")
                .and_then(|value| value.as_str())
                .unwrap_or("png");
            if !matches!(format, "png" | "jpeg" | "webp") {
                return Err("screenshot_quiet format must be png, jpeg, or webp".into());
            }
            let quality = arguments.get("quality").and_then(|value| value.as_u64());
            let full_page = arguments
                .get("fullPage")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let selector = arguments.get("selector").and_then(|value| value.as_str());
            let area = match (full_page, selector) {
                (true, Some(_)) => {
                    return Err("screenshot_quiet takes fullPage or selector, not both".into());
                }
                (true, None) => cdp::ScreenshotArea::FullPage,
                (false, Some(selector)) => cdp::ScreenshotArea::Selector(selector),
                (false, None) => cdp::ScreenshotArea::Viewport,
            };
            let output = cdp::screenshot_quiet(
                port,
                target_id,
                std::path::Path::new(file_path),
                format,
                quality,
                area,
            )?;
            Ok(format!("saved screenshot to {}", output.display()))
        }
        "wait_for_js" => {
            let expression = match (
                arguments.get("expression").and_then(|value| value.as_str()),
                arguments.get("selector").and_then(|value| value.as_str()),
            ) {
                (Some(expression), _) => expression.to_string(),
                (None, Some(selector)) => {
                    format!("document.querySelector({})", serde_json::json!(selector))
                }
                (None, None) => {
                    return Err("wait_for_js requires 'expression' or 'selector'".to_string());
                }
            };
            let timeout = arguments
                .get("timeout")
                .and_then(|value| value.as_u64())
                .unwrap_or(30_000)
                .clamp(100, 120_000);
            let interval = arguments
                .get("interval")
                .and_then(|value| value.as_u64())
                .unwrap_or(500)
                .clamp(50, 10_000);
            let elapsed = cdp::wait_for_js(
                port,
                target_id,
                &expression,
                Duration::from_millis(timeout),
                Duration::from_millis(interval),
            )?;
            Ok(format!(
                "condition became truthy after {}ms",
                elapsed.as_millis()
            ))
        }
        "click_at" => {
            let x = arguments
                .get("x")
                .and_then(|value| value.as_f64())
                .ok_or_else(|| "click_at requires numeric 'x'".to_string())?;
            let y = arguments
                .get("y")
                .and_then(|value| value.as_f64())
                .ok_or_else(|| "click_at requires numeric 'y'".to_string())?;
            cdp::click_at(port, target_id, x, y)?;
            Ok(format!("clicked at ({x}, {y})"))
        }
        "click_selector" => {
            let selector = arguments
                .get("selector")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "click_selector requires 'selector'".to_string())?;
            let (x, y) = cdp::click_selector(port, target_id, selector)?;
            Ok(format!("clicked {selector} at ({x:.0}, {y:.0})"))
        }
        "click_text" => {
            let text = arguments
                .get("text")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "click_text requires 'text'".to_string())?;
            let exact = arguments
                .get("exact")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let index = arguments
                .get("index")
                .and_then(|value| value.as_u64())
                .map(|n| n as usize);
            cdp::click_text(port, target_id, text, exact, index)
        }
        "list_clickables" => {
            let filter = arguments.get("filter").and_then(|value| value.as_str());
            cdp::list_clickables(port, target_id, filter)
        }
        "dispatch_key" => {
            let key = arguments
                .get("key")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "dispatch_key requires 'key'".to_string())?;
            let modifiers = arguments
                .get("modifiers")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            cdp::dispatch_key(port, target_id, key, modifiers)?;
            Ok(format!("dispatched key {key}"))
        }
        "set_file_input" => {
            let selector = arguments
                .get("selector")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "set_file_input requires 'selector'".to_string())?;
            let files = arguments
                .get("filePaths")
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(|path| path.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if files.is_empty() {
                return Err("set_file_input requires a non-empty 'filePaths' array".to_string());
            }
            let files = files
                .iter()
                .map(|path| {
                    cdp::allowed_input_path(std::path::Path::new(path))
                        .map(|resolved| resolved.to_string_lossy().into_owned())
                })
                .collect::<Result<Vec<_>, _>>()?;
            cdp::set_file_input(port, target_id, selector, &files)?;
            Ok(format!("attached {} file(s) to {selector}", files.len()))
        }
        "evaluate_script" => {
            let source = match (
                arguments.get("function").and_then(|value| value.as_str()),
                arguments.get("sourcePath").and_then(|value| value.as_str()),
            ) {
                (Some(source), None) => source.to_string(),
                (None, Some(path)) => {
                    let path = cdp::allowed_input_path(std::path::Path::new(path))?;
                    std::fs::read_to_string(&path).map_err(|error| {
                        format!(
                            "Unable to read script source from {}: {error}",
                            path.display()
                        )
                    })?
                }
                _ => return Err("Specify exactly one of function or sourcePath.".to_string()),
            };
            let format = match arguments.get("format").and_then(|value| value.as_str()) {
                None | Some("function") => cdp::ScriptFormat::Function,
                Some("script") => cdp::ScriptFormat::Script,
                Some(other) => {
                    return Err(format!(
                        "format must be \"function\" or \"script\", not {other:?}"
                    ));
                }
            };
            let timeout = arguments
                .get("timeout")
                .and_then(|value| value.as_u64())
                .filter(|value| *value > 0)
                .unwrap_or(120_000)
                .clamp(1_000, 300_000);
            let wait_for_stable_dom = arguments
                .get("waitForStableDom")
                .and_then(|value| value.as_bool())
                .unwrap_or(true);
            let output = cdp::evaluate_script(
                port,
                target_id,
                &source,
                format,
                Duration::from_millis(timeout),
                wait_for_stable_dom,
            )?;
            let output = output.unwrap_or_else(|| "undefined".to_string());
            match arguments.get("filePath").and_then(|value| value.as_str()) {
                Some(file_path) => {
                    let saved = cdp::save_script_output(std::path::Path::new(file_path), &output)?;
                    Ok(format!(
                        "Script ran on page. Output saved to {}.",
                        saved.display()
                    ))
                }
                None => Ok(format!(
                    "Script ran on page and returned:\n```json\n{output}\n```"
                )),
            }
        }
        "navigate_page" => {
            let url = arguments.get("url").and_then(|value| value.as_str());
            let kind = arguments.get("type").and_then(|value| value.as_str());
            let navigation = match (kind, url) {
                (None, None) => return Err("Either URL or a type is required.".to_string()),
                (None | Some("url"), Some(url)) => cdp::Navigation::Url(url.to_string()),
                (Some("url"), None) => {
                    return Err("A URL is required for navigation of type=url.".to_string());
                }
                (Some("back"), _) => cdp::Navigation::Back,
                (Some("forward"), _) => cdp::Navigation::Forward,
                (Some("reload"), _) => cdp::Navigation::Reload {
                    ignore_cache: arguments
                        .get("ignoreCache")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                },
                (Some(other), _) => {
                    return Err(format!(
                        "type must be url, back, forward or reload, not {other:?}"
                    ));
                }
            };
            if arguments
                .get("handleBeforeUnload")
                .and_then(|value| value.as_str())
                == Some("dismiss")
            {
                return Err("handleBeforeUnload \"dismiss\" is not supported: the daemon accepts beforeunload dialogs, so the navigation would go ahead".to_string());
            }
            let timeout = arguments
                .get("timeout")
                .and_then(|value| value.as_u64())
                .filter(|value| *value > 0)
                .unwrap_or(30_000)
                .clamp(100, 120_000);
            let init_script = arguments.get("initScript").and_then(|value| value.as_str());
            let (message, final_url) = cdp::navigate_page(
                port,
                target_id,
                &navigation,
                init_script,
                Duration::from_millis(timeout),
            )?;
            if let Some(session_id) = session_id {
                if let Some(page_id) = session_page(sessions, session_id) {
                    record_session_page(
                        sessions,
                        session_id,
                        page_id,
                        session_page_created_by_daemon(sessions, session_id),
                        Some(final_url),
                    )?;
                }
            }
            Ok(message)
        }
        "print_pdf_quiet" => {
            let file_path = arguments
                .get("filePath")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "print_pdf_quiet requires 'filePath'".to_string())?;
            let landscape = arguments
                .get("landscape")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let print_background = arguments
                .get("printBackground")
                .and_then(|value| value.as_bool())
                .unwrap_or(true);
            let scale = arguments.get("scale").and_then(|value| value.as_f64());
            let output = cdp::print_pdf_quiet(
                port,
                target_id,
                std::path::Path::new(file_path),
                landscape,
                print_background,
                scale,
            )?;
            Ok(format!("saved PDF to {}", output.display()))
        }
        "close_page_quiet" => {
            if let Some(session_id) = session_id {
                let registry = sessions
                    .0
                    .lock()
                    .map_err(|_| "session registry poisoned".to_string())?;
                if let Some(page_id) = registry.page_id(session_id) {
                    registry.check_page_closable(Some(session_id), page_id)?;
                }
            }
            cdp::close_target(port, target_id)?;
            if let Some(session_id) = session_id {
                let (lock, _) = &**sessions;
                if let Ok(mut registry) = lock.lock() {
                    registry.clear_page(session_id);
                }
            }
            Ok(format!("closed page target {target_id}"))
        }
        "type_into" => {
            let selector = arguments
                .get("selector")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "type_into requires 'selector'".to_string())?;
            let text = arguments
                .get("text")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "type_into requires 'text'".to_string())?;
            let clear = arguments
                .get("clear")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            cdp::type_into(port, target_id, selector, text, clear)?;
            Ok(format!(
                "typed {} char(s) into {selector}",
                text.chars().count()
            ))
        }
        other => Err(format!("unknown native tool: {other}")),
    }
}

pub(crate) fn try_native_tool_value(
    profile: &Profile,
    sessions: &SharedSessions,
    session_id: Option<&str>,
    value: &serde_json::Value,
) -> Option<Vec<String>> {
    if value.get("method").and_then(|method| method.as_str()) != Some("tools/call") {
        return None;
    }
    let name = value
        .get("params")
        .and_then(|params| params.get("name"))
        .and_then(|name| name.as_str())?
        .to_string();
    if !runs_natively(&name, value.pointer("/params/arguments")) {
        return None;
    }
    // A fresh session has no MCP page id yet. Let the router allocate and record
    // one once; after that, native tools do not go through MCP.
    let session_id = session_id?;
    session_page(sessions, session_id)?;
    // A session whose target id is unresolved has to resolve it from MCP's page id, so leave it to
    // the path that queues it on MCP (route_request).
    let target_id = session_target_id(sessions, session_id)?;
    let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let empty_args = serde_json::json!({});
    let arguments = value
        .get("params")
        .and_then(|params| params.get("arguments"))
        .unwrap_or(&empty_args);
    if let Some(port) = current_port(profile) {
        attach_dialog_watcher(sessions, session_id, port, &target_id);
    }
    Some(
        match run_native_tool(
            profile,
            sessions,
            Some(session_id),
            &target_id,
            &name,
            arguments,
        ) {
            Ok(text) => native_tool_response(id, text, false),
            Err(message) => native_tool_response(id, format!("{name} failed: {message}"), true),
        },
    )
}
