//! Page targets: listing, creation, navigation, waiting and capture.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(super) struct PageTarget {
    pub(super) id: String,
    pub(super) url: String,
    pub(super) websocket_path: String,
}

/// Connects only to the session's tab. **Never falls back to another tab.** A shared Chrome has
/// other agents' tabs side by side, and picking the wrong one would operate on someone else's form.
/// When the target is missing, return an error instead of silently grabbing another tab.
pub(super) fn connect_page_client(port: u16, target_id: &str) -> Result<CdpClient, String> {
    let targets = list_page_targets(port)?;
    let target = targets
        .iter()
        .find(|target| target.id == target_id)
        .ok_or_else(|| format!("session page target {target_id} is gone; create a new session"))?;
    CdpClient::connect(port, &target.websocket_path)
}

/// Closes the tab owned by the session. MCP's `close_page` queues behind the toolMutex, so it never
/// arrives while MCP is stuck on a dialog or a heavy tool. Hitting the DevTools HTTP endpoint
/// directly can close the tab even in that state, and MCP recovers once it is closed.
pub(crate) fn close_target(port: u16, target_id: &str) -> Result<(), String> {
    let targets = list_page_targets(port)?;
    if !targets.iter().any(|target| target.id == target_id) {
        return Err(format!("page target {target_id} is already gone"));
    }
    let response = http_get(port, &format!("/json/close/{target_id}"))?;
    if response.contains("Target is closing") || response.trim().is_empty() {
        return Ok(());
    }
    Err(format!(
        "unexpected /json/close response: {}",
        response.trim()
    ))
}

/// Lists the page target ids from `/json`. Used to diff before and after `new_page` to pin down the
/// target id of the tab assigned to the session.
pub(crate) fn page_target_ids(port: u16) -> Result<Vec<String>, String> {
    Ok(list_page_targets(port)?
        .into_iter()
        .map(|target| target.id)
        .collect())
}

pub(crate) fn candidate_target_ids(port: u16, url: Option<&str>) -> Result<Vec<String>, String> {
    let targets = list_page_targets(port)?;
    let matching = targets
        .iter()
        .filter(|target| Some(target.url.as_str()) == url)
        .map(|target| target.id.clone())
        .collect::<Vec<_>>();
    if matching.is_empty() {
        return Ok(targets.into_iter().map(|target| target.id).collect());
    }
    Ok(matching)
}

pub(crate) fn take_pin_marker(port: u16, target_id: &str) -> Result<Option<String>, String> {
    let mut client = connect_page_client(port, target_id)?;
    client.set_read_timeout(Duration::from_secs(3))?;
    let value = evaluate_value(
        &mut client,
        "(() => { const v = window.__cdt_pin; delete window.__cdt_pin; return v === undefined ? null : String(v); })()",
    )?;
    Ok(value.as_str().map(str::to_string))
}

pub(super) fn evaluate_value(client: &mut CdpClient, expression: &str) -> Result<Value, String> {
    let response = client.call(serde_json::json!({
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true
        }
    }))?;
    let result = response
        .get("result")
        .ok_or_else(|| "Runtime.evaluate returned no result".to_string())?;
    if let Some(error) = result_exception_error(result) {
        return Err(error);
    }
    Ok(result
        .get("result")
        .and_then(|inner| inner.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Gets the CDP objectId of the element returned by a JS expression. This avoids pulling in the
/// whole DOM tree via `DOM.getDocument`, so responses stay small even on pages with many nodes.
pub(super) fn evaluate_object_id(
    client: &mut CdpClient,
    expression: &str,
) -> Result<Option<String>, String> {
    let response = client.call(serde_json::json!({
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": false
        }
    }))?;
    let result = response
        .get("result")
        .ok_or_else(|| "Runtime.evaluate returned no result".to_string())?;
    if let Some(error) = result_exception_error(result) {
        return Err(error);
    }
    Ok(result
        .get("result")
        .and_then(|inner| inner.get("objectId"))
        .and_then(|object_id| object_id.as_str())
        .map(|object_id| object_id.to_string()))
}

/// Releases a remote object once it is no longer needed. Failure does not change whether the caller
/// succeeds.
pub(crate) fn release_object_in(client: &mut CdpClient, session_id: Option<&str>, object_id: &str) {
    let _ = client.call_in(
        session_id,
        serde_json::json!({
            "method": "Runtime.releaseObject",
            "params": { "objectId": object_id }
        }),
    );
}

pub(super) fn release_object(client: &mut CdpClient, object_id: &str) {
    release_object_in(client, None, object_id);
}

pub(crate) fn result_exception_error(result: &Value) -> Option<String> {
    let details = result.get("exceptionDetails")?;
    Some(format!("expression threw: {}", exception_text(details)))
}

pub(crate) fn wrap_parenthesized_expression(expression: &str) -> String {
    let mut trimmed = expression.trim_end();
    while let Some(without_semi) = trimmed.strip_suffix(';') {
        trimmed = without_semi.trim_end();
    }
    format!("(\n{trimmed}\n)")
}

pub(crate) fn wrap_boolean_expression(expression: &str) -> String {
    format!("!!{}", wrap_parenthesized_expression(expression))
}

pub(super) fn wait_diagnostics(client: &mut CdpClient, expression: &str) -> String {
    let page = evaluate_value(
        client,
        "({ url: location.href, title: document.title, readyState: document.readyState })",
    )
    .ok()
    .filter(|value| value.is_object());
    let Some(page) = page else {
        return String::new();
    };
    let field = |name: &str| {
        page.get(name)
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string()
    };
    let parenthesized = wrap_parenthesized_expression(expression);
    let condition = evaluate_value(
        client,
        &format!(
            "(() => {{ try {{ const v = {parenthesized}; return v === undefined ? 'undefined' : JSON.stringify(v); }} catch (e) {{ return 'threw: ' + e; }} }})()"
        ),
    )
    .ok()
    .and_then(|value| value.as_str().map(str::to_string))
    .unwrap_or_else(|| "unavailable".to_string());
    format!(
        " (current url: {}, title: {:?}, readyState: {}; condition evaluated to: {condition})",
        field("url"),
        field("title"),
        field("readyState")
    )
}

pub(super) fn is_transient_navigation_error(error: &str) -> bool {
    [
        "Cannot find context with specified id",
        "Execution context was destroyed",
        "Inspected target navigated or closed",
    ]
    .iter()
    .any(|message| error.contains(message))
}

pub(crate) fn goto(
    port: u16,
    target_id: &str,
    url: &str,
    wait_expression: &str,
    timeout: Duration,
    interval: Duration,
) -> Result<(Duration, String), String> {
    let mut client = connect_page_client(port, target_id)?;
    client.set_read_timeout(Duration::from_secs(3))?;
    let response = client.call(serde_json::json!({
        "method": "Page.navigate",
        "params": {"url": url}
    }))?;
    if let Some(error_text) = response
        .get("result")
        .and_then(|result| result.get("errorText"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        return Err(format!("Page.navigate failed: {error_text}"));
    }

    let wrapped = wrap_boolean_expression(wait_expression);
    let started = Instant::now();
    loop {
        match evaluate_value(&mut client, &wrapped) {
            Ok(value) if value.as_bool() == Some(true) => {
                match evaluate_value(&mut client, "location.href") {
                    Ok(value) => {
                        let final_url = value.as_str().unwrap_or(url).to_string();
                        return Ok((started.elapsed(), final_url));
                    }
                    Err(error) if is_transient_navigation_error(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(_) => {}
            Err(error) if is_transient_navigation_error(&error) => {}
            Err(error) if error.starts_with("expression threw:") => return Err(error),
            Err(error) => {
                if started.elapsed() >= timeout {
                    return Err(format!(
                        "goto timed out after {}ms while waiting for {wait_expression}: {error}{}",
                        timeout.as_millis(),
                        wait_diagnostics(&mut client, wait_expression)
                    ));
                }
            }
        }
        if started.elapsed() >= timeout {
            return Err(format!(
                "goto timed out after {}ms while waiting for {wait_expression}{}",
                timeout.as_millis(),
                wait_diagnostics(&mut client, wait_expression)
            ));
        }
        thread::sleep(interval);
    }
}

/// What `screenshot_quiet` captures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScreenshotArea<'a> {
    /// The visible viewport.
    Viewport,
    /// The whole scrollable page.
    FullPage,
    /// The border box of the first element matching a CSS selector in the top document.
    Selector(&'a str),
}

/// The `clip` for `Page.captureScreenshot` (document CSS pixels), or `None` for the viewport.
pub(super) fn screenshot_clip(
    client: &mut CdpClient,
    area: ScreenshotArea<'_>,
) -> Result<Option<Value>, String> {
    match area {
        ScreenshotArea::Viewport => Ok(None),
        ScreenshotArea::FullPage => {
            let metrics = client.call(serde_json::json!({
                "method": "Page.getLayoutMetrics",
                "params": {}
            }))?;
            let size = metrics
                .pointer("/result/cssContentSize")
                .or_else(|| metrics.pointer("/result/contentSize"))
                .ok_or_else(|| "Page.getLayoutMetrics returned no content size".to_string())?;
            let width = size.get("width").and_then(Value::as_f64).unwrap_or(0.0);
            let height = size.get("height").and_then(Value::as_f64).unwrap_or(0.0);
            if width <= 0.0 || height <= 0.0 {
                return Err(format!("page content size is {width}x{height}"));
            }
            Ok(Some(serde_json::json!({
                "x": 0, "y": 0, "width": width.ceil(), "height": height.ceil(), "scale": 1
            })))
        }
        ScreenshotArea::Selector(selector) => {
            if selector.contains(">>>") {
                return Err(
                    "screenshot_quiet selector does not support >>> (iframes); use fullPage or the viewport"
                        .to_string(),
                );
            }
            let selector_json = serde_json::to_string(selector)
                .map_err(|error| format!("invalid selector: {error}"))?;
            let rect = evaluate_value(
                client,
                &format!(
                    "(() => {{ const el = document.querySelector({selector_json}); if (!el) return null; const r = el.getBoundingClientRect(); return {{ x: r.left + window.scrollX, y: r.top + window.scrollY, width: r.width, height: r.height }}; }})()"
                ),
            )?;
            if rect.is_null() {
                return Err(format!("no element matches selector {selector}"));
            }
            let field = |key: &str| rect.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            let (width, height) = (field("width"), field("height"));
            if width <= 0.0 || height <= 0.0 {
                return Err(format!(
                    "element matching {selector} has no size ({width}x{height})"
                ));
            }
            Ok(Some(serde_json::json!({
                "x": field("x"), "y": field("y"), "width": width, "height": height, "scale": 1
            })))
        }
    }
}

/// How long each `screenshot_quiet` attempt waits for `Page.captureScreenshot` to answer. The
/// first attempt is short, because a newly-created background target sometimes answers only on a
/// new connection; later attempts wait longer, because a WebGL page or a busy main thread can take
/// seconds to render the frame the capture waits for.
pub(super) const SCREENSHOT_READ_TIMEOUTS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(20),
    Duration::from_secs(60),
];

pub(crate) fn screenshot_quiet(
    port: u16,
    target_id: &str,
    file_path: &Path,
    format: &str,
    quality: Option<u64>,
    area: ScreenshotArea<'_>,
) -> Result<PathBuf, String> {
    let output = allowed_output_path(file_path, "screenshot_quiet")?;
    let mut params = serde_json::json!({
        "format": format,
        "fromSurface": true,
        "captureBeyondViewport": area != ScreenshotArea::Viewport
    });
    if matches!(format, "jpeg" | "webp") {
        if let Some(quality) = quality {
            params["quality"] = serde_json::json!(quality.clamp(0, 100));
        }
    }
    // A newly-created background target can briefly accept CDP connections but
    // delay its first paint. Retry transport failures without activating the tab.
    let started = Instant::now();
    let mut timed_out_attempts = 0;
    let response = loop {
        let read_timeout =
            SCREENSHOT_READ_TIMEOUTS[timed_out_attempts.min(SCREENSHOT_READ_TIMEOUTS.len() - 1)];
        let attempt = connect_page_client(port, target_id).and_then(|mut client| {
            client.set_read_timeout(read_timeout)?;
            let mut params = params.clone();
            if let Some(clip) = screenshot_clip(&mut client, area)? {
                params["clip"] = clip;
            }
            client.call(serde_json::json!({
                "method": "Page.captureScreenshot",
                "params": params
            }))
        });
        match attempt {
            Ok(response) => break response,
            // The capture did not answer in time: retry with the next, longer timeout.
            Err(error)
                if error.starts_with("failed to read CDP WebSocket frame:")
                    && timed_out_attempts + 1 < SCREENSHOT_READ_TIMEOUTS.len() =>
            {
                timed_out_attempts += 1;
            }
            Err(error)
                if started.elapsed() < Duration::from_secs(30)
                    && (error.contains("WebSocket") || error.contains("DevTools HTTP")) =>
            {
                thread::sleep(Duration::from_millis(250));
            }
            Err(error) => return Err(error),
        }
    };
    let encoded = response
        .get("result")
        .and_then(|result| result.get("data"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| "Page.captureScreenshot returned no data".to_string())?;
    let bytes = BASE64_STANDARD
        .decode(encoded)
        .map_err(|error| format!("invalid screenshot base64: {error}"))?;
    write_output_file_atomically(&output, &bytes, "screenshot_quiet")?;
    Ok(output)
}

/// Saves the page as a PDF. Used to keep records (invoices, receipts, emails) as they are. Does not
/// bring the tab to the front and does not go through chrome-devtools-mcp.
pub(crate) fn print_pdf_quiet(
    port: u16,
    target_id: &str,
    file_path: &Path,
    landscape: bool,
    print_background: bool,
    scale: Option<f64>,
) -> Result<PathBuf, String> {
    let output = allowed_output_path(file_path, "print_pdf_quiet")?;
    let mut params = serde_json::json!({
        "landscape": landscape,
        "printBackground": print_background,
        "transferMode": "ReturnAsBase64"
    });
    if let Some(scale) = scale {
        params["scale"] = serde_json::json!(scale.clamp(0.1, 2.0));
    }
    let mut client = connect_page_client(port, target_id)?;
    client.set_read_timeout(Duration::from_secs(60))?;
    let response = client.call(serde_json::json!({
        "method": "Page.printToPDF",
        "params": params
    }))?;
    let encoded = response
        .get("result")
        .and_then(|result| result.get("data"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| "Page.printToPDF returned no data".to_string())?;
    let bytes = BASE64_STANDARD
        .decode(encoded)
        .map_err(|error| format!("invalid PDF base64: {error}"))?;
    write_output_file_atomically(&output, &bytes, "print_pdf_quiet")?;
    Ok(output)
}

pub(crate) fn wait_for_js(
    port: u16,
    target_id: &str,
    expression: &str,
    timeout: Duration,
    interval: Duration,
) -> Result<Duration, String> {
    // Always coerce the expression to a bool with !!(). A syntax error or throw fails immediately
    // without polling.
    let wrapped = wrap_boolean_expression(expression);
    let started = Instant::now();
    // The CDP connection may stop responding or break while a click triggers navigation, so keep
    // the per-poll read timeout short and reconnect on connection errors as long as the deadline
    // allows.
    let poll_read_timeout = Duration::from_secs(3);
    let mut client: Option<CdpClient> = None;
    loop {
        if client.is_none() {
            match connect_page_client(port, target_id) {
                Ok(mut new_client) => {
                    let _ = new_client.set_read_timeout(poll_read_timeout);
                    client = Some(new_client);
                }
                Err(error) => {
                    if started.elapsed() >= timeout {
                        return Err(format!(
                            "wait_for_js timed out after {}ms (page not reachable: {error}): {expression}",
                            timeout.as_millis()
                        ));
                    }
                    thread::sleep(interval);
                    continue;
                }
            }
        }
        match evaluate_value(client.as_mut().unwrap(), &wrapped) {
            Ok(value) => {
                if value.as_bool() == Some(true) {
                    return Ok(started.elapsed());
                }
            }
            Err(error) if error.starts_with("expression threw:") => return Err(error),
            Err(_) => {
                // Connection dropped, e.g. by navigation: reconnect on the next iteration.
                client = None;
            }
        }
        if started.elapsed() >= timeout {
            let diagnostics = client
                .as_mut()
                .map(|client| wait_diagnostics(client, expression))
                .unwrap_or_default();
            return Err(format!(
                "wait_for_js timed out after {}ms: {expression}{diagnostics}",
                timeout.as_millis()
            ));
        }
        thread::sleep(interval);
    }
}

pub(super) fn list_page_targets(port: u16) -> Result<Vec<PageTarget>, String> {
    let response = http_get(port, "/json")?;
    let targets = parse_cdp_value(&response, "/json response")?;
    let Some(items) = targets.as_array() else {
        return Err("/json response is not an array".to_string());
    };
    Ok(items
        .iter()
        .filter(|item| item.get("type").and_then(|value| value.as_str()) == Some("page"))
        .filter_map(|item| {
            let id = item.get("id").and_then(|value| value.as_str())?;
            let url = item.get("url").and_then(|value| value.as_str())?;
            let websocket = item
                .get("webSocketDebuggerUrl")
                .and_then(|value| value.as_str())?;
            let websocket_path = websocket
                .split_once("://")
                .and_then(|(_, rest)| rest.split_once('/'))
                .map(|(_, path)| format!("/{path}"))?;
            Some(PageTarget {
                id: id.to_string(),
                url: url.to_string(),
                websocket_path,
            })
        })
        .collect())
}

/// Opens a tab in the background (it does not become the visible tab of its window) and returns
/// its target id.
pub(crate) fn create_background_target(port: u16, url: &str) -> Result<String, String> {
    let version = parse_cdp_value(&http_get(port, "/json/version")?, "/json/version response")?;
    let websocket = version
        .get("webSocketDebuggerUrl")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "/json/version has no webSocketDebuggerUrl".to_string())?;
    let path = websocket
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(_, path)| format!("/{path}"))
        .ok_or_else(|| format!("unexpected browser WebSocket URL {websocket}"))?;
    let mut client = CdpClient::connect(port, &path)?;
    let response = client.call(serde_json::json!({
        "method": "Target.createTarget",
        "params": { "url": url, "background": true }
    }))?;
    response
        .pointer("/result/targetId")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .ok_or_else(|| format!("unexpected Target.createTarget response: {response}"))
}

pub(crate) fn new_target(port: u16, url: &str) -> Result<(String, String, String), String> {
    let path = format!("/json/new?{}", encode_new_target_url(url));
    let response = http_put(port, &path)?;
    parse_new_target(&response)
}

pub(super) fn http_put(port: u16, path: &str) -> Result<String, String> {
    http_request(port, "PUT", path)
}

/// /json/new takes the whole query string as the URL, so URL structure
/// characters stay intact; only bytes that would break the request line
/// or the query are percent-encoded.
pub(crate) fn encode_new_target_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for byte in url.bytes() {
        match byte {
            b' ' | b'#' | b'<' | b'>' | b'"' | 0..=0x1f | 0x7f..=0xff => {
                out.push_str(&format!("%{byte:02X}"));
            }
            _ => out.push(byte as char),
        }
    }
    out
}

pub(crate) fn parse_new_target(response: &str) -> Result<(String, String, String), String> {
    let value = parse_cdp_value(response, "/json/new response")?;
    let field = |key: &str| {
        value
            .get(key)
            .and_then(|field| field.as_str())
            .unwrap_or("")
            .to_string()
    };
    let id = field("id");
    if id.is_empty() {
        return Err(format!(
            "unexpected /json/new response: {}",
            response.trim()
        ));
    }
    Ok((id, field("url"), field("title")))
}

/// After a script ran, waits until the DOM has had no mutation for 100ms, for at most 3 seconds,
/// as chrome-devtools-mcp does with `waitForStableDom`. The quiet period is measured with
/// `performance.now()` polled from the daemon, so timer throttling in a background tab does not
/// stretch it. Errors (a navigation, a missing body) end the wait.
pub(super) fn wait_for_stable_dom_after(client: &mut CdpClient) {
    let _ = client.set_read_timeout(Duration::from_secs(3));
    let installed = evaluate_value(
        client,
        "(() => { if (!document.body) return false; const state = { last: performance.now() }; const observer = new MutationObserver(() => { state.last = performance.now(); }); observer.observe(document.body, { childList: true, subtree: true, attributes: true }); window.__cdtStableDom = { state, observer }; return true; })()",
    );
    if !matches!(installed, Ok(Value::Bool(true))) {
        return;
    }
    let started = Instant::now();
    let check = "(() => { const w = window.__cdtStableDom; if (!w) return true; if (performance.now() - w.state.last < 100) return false; w.observer.disconnect(); delete window.__cdtStableDom; return true; })()";
    while started.elapsed() < Duration::from_secs(3) {
        match evaluate_value(client, check) {
            Ok(Value::Bool(false)) => thread::sleep(Duration::from_millis(25)),
            _ => return,
        }
    }
    let _ = evaluate_value(
        client,
        "(() => { const w = window.__cdtStableDom; if (w) { w.observer.disconnect(); delete window.__cdtStableDom; } return true; })()",
    );
}

/// What `navigate_page` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Navigation {
    Url(String),
    Back,
    Forward,
    Reload { ignore_cache: bool },
}

impl Navigation {
    fn failure_prefix(&self) -> &'static str {
        match self {
            Navigation::Url(_) => "Unable to navigate in the selected page",
            Navigation::Back => "Unable to navigate back in the selected page",
            Navigation::Forward => "Unable to navigate forward in the selected page",
            Navigation::Reload { .. } => "Unable to reload the selected page",
        }
    }
}

/// Navigates the session's tab with CDP and waits until the new document has loaded
/// (`readyState === 'complete'`), as chrome-devtools-mcp's `navigate_page` does. Returns the
/// message chrome-devtools-mcp prints and the URL the tab ends on.
///
/// A marker on `window` tells the old document from the new one, so a poll that runs before the
/// navigation commits does not take the old page's `complete` for the new one. Back and forward
/// wait for the history index to move instead, which also covers same-document entries and pages
/// restored from the back/forward cache.
pub(crate) fn navigate_page(
    port: u16,
    target_id: &str,
    navigation: &Navigation,
    init_script: Option<&str>,
    timeout: Duration,
) -> Result<(String, String), String> {
    let mut client = connect_page_client(port, target_id)?;
    let started = Instant::now();
    let remaining = |started: Instant| timeout.saturating_sub(started.elapsed());
    client.set_read_timeout(timeout.max(Duration::from_secs(1)))?;
    let init_script_id = match init_script {
        Some(source) => client
            // Scripts added for new documents run only while the Page domain is enabled on the
            // connection that added them.
            .call(serde_json::json!({ "method": "Page.enable", "params": {} }))
            .and_then(|_| {
                client.call(serde_json::json!({
                    "method": "Page.addScriptToEvaluateOnNewDocument",
                    "params": { "source": source }
                }))
            })?
            .pointer("/result/identifier")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        None => None,
    };
    let outcome = navigate_page_with(&mut client, navigation, timeout, started, &remaining);
    if let Some(identifier) = init_script_id {
        let _ = client.set_read_timeout(Duration::from_secs(3));
        let _ = client.call(serde_json::json!({
            "method": "Page.removeScriptToEvaluateOnNewDocument",
            "params": { "identifier": identifier }
        }));
    }
    let final_url =
        outcome.map_err(|error| format!("{}: {error}.", navigation.failure_prefix()))?;
    let message = match navigation {
        Navigation::Url(url) => format!("Successfully navigated to {url}."),
        Navigation::Back => format!("Successfully navigated back to {final_url}."),
        Navigation::Forward => format!("Successfully navigated forward to {final_url}."),
        Navigation::Reload { .. } => "Successfully reloaded the page.".to_string(),
    };
    Ok((message, final_url))
}

pub(super) fn navigate_page_with(
    client: &mut CdpClient,
    navigation: &Navigation,
    timeout: Duration,
    started: Instant,
    remaining: &dyn Fn(Instant) -> Duration,
) -> Result<String, String> {
    let token = format!(
        "{:x}{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default(),
        std::process::id()
    );
    let _ = evaluate_value(client, &format!("window.__cdtNavigation = '{token}'"));
    let still_old_document = format!("window.__cdtNavigation === '{token}'");
    match navigation {
        Navigation::Url(url) => {
            let response = client.call(serde_json::json!({
                "method": "Page.navigate",
                "params": { "url": url }
            }))?;
            if let Some(error_text) = response
                .pointer("/result/errorText")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
            {
                return Err(error_text.to_string());
            }
            // A same-document navigation (a fragment change) has no loader and no new document.
            let new_document = response
                .pointer("/result/loaderId")
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.is_empty());
            let wait_old = if new_document {
                Some(still_old_document.as_str())
            } else {
                None
            };
            wait_navigation_loaded(client, wait_old, None, timeout, started, remaining)
        }
        Navigation::Reload { ignore_cache } => {
            client.call(serde_json::json!({
                "method": "Page.reload",
                "params": { "ignoreCache": ignore_cache }
            }))?;
            wait_navigation_loaded(
                client,
                Some(still_old_document.as_str()),
                None,
                timeout,
                started,
                remaining,
            )
        }
        Navigation::Back | Navigation::Forward => {
            let history = client.call(serde_json::json!({
                "method": "Page.getNavigationHistory",
                "params": {}
            }))?;
            let current = history
                .pointer("/result/currentIndex")
                .and_then(|value| value.as_i64())
                .ok_or_else(|| "Page.getNavigationHistory returned no currentIndex".to_string())?;
            let entries = history
                .pointer("/result/entries")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default();
            let target = if *navigation == Navigation::Back {
                current - 1
            } else {
                current + 1
            };
            let entry = usize::try_from(target)
                .ok()
                .and_then(|index| entries.get(index))
                .ok_or_else(|| "there is no history entry to go to".to_string())?;
            let entry_id = entry
                .get("id")
                .cloned()
                .ok_or_else(|| "the history entry has no id".to_string())?;
            client.call(serde_json::json!({
                "method": "Page.navigateToHistoryEntry",
                "params": { "entryId": entry_id }
            }))?;
            wait_navigation_loaded(client, None, Some(target), timeout, started, remaining)
        }
    }
}

/// Polls until the navigation committed (the old document's marker is gone, or the history index
/// reached `history_index`) and the document is `complete`; returns `location.href`.
pub(super) fn wait_navigation_loaded(
    client: &mut CdpClient,
    old_document: Option<&str>,
    history_index: Option<i64>,
    timeout: Duration,
    started: Instant,
    remaining: &dyn Fn(Instant) -> Duration,
) -> Result<String, String> {
    let _ = client.set_read_timeout(Duration::from_secs(3));
    let condition = match old_document {
        Some(old) => format!(
            "(() => !({old}) && document.readyState === 'complete' ? location.href : null)()"
        ),
        None => "(() => document.readyState === 'complete' ? location.href : null)()".to_string(),
    };
    loop {
        let committed = match history_index {
            Some(index) => {
                client
                    .call(serde_json::json!({
                        "method": "Page.getNavigationHistory",
                        "params": {}
                    }))
                    .ok()
                    .and_then(|history| {
                        history
                            .pointer("/result/currentIndex")
                            .and_then(|v| v.as_i64())
                    })
                    == Some(index)
            }
            None => true,
        };
        if committed {
            match evaluate_value(client, &condition) {
                Ok(Value::String(url)) => return Ok(url),
                Ok(_) => {}
                Err(error) if is_transient_navigation_error(&error) => {}
                Err(error) if error.starts_with("failed to read CDP WebSocket frame") => {}
                Err(error) => return Err(error),
            }
        }
        if remaining(started).is_zero() {
            return Err(format!(
                "Navigation timeout of {} ms exceeded",
                timeout.as_millis()
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}
