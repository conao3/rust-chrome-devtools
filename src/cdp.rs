use crate::frame;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Value;
use std::fs;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use std::time::Instant;

struct PageTarget {
    id: String,
    url: String,
    websocket_path: String,
}

/// Connects only to the session's tab. **Never falls back to another tab.** A shared Chrome has
/// other agents' tabs side by side, and picking the wrong one would operate on someone else's form.
/// When the target is missing, return an error instead of silently grabbing another tab.
fn connect_page_client(port: u16, target_id: &str) -> Result<CdpClient, String> {
    let targets = list_page_targets(port)?;
    let target = targets
        .iter()
        .find(|target| target.id == target_id)
        .ok_or_else(|| format!("session page target {target_id} is gone; create a new session"))?;
    CdpClient::connect(port, &target.websocket_path)
}

/// Decides how to dismiss a JavaScript dialog based on its type.
///
/// `beforeunload` is let through because the agent triggered it intending to navigate. `alert` has
/// no option other than closing. `confirm` / `prompt` can change page state, so they are dismissed
/// without accepting.
pub(crate) fn dialog_accepts(dialog_type: &str) -> bool {
    matches!(dialog_type, "beforeunload" | "alert")
}

/// Persistent connection attached to the session's tab that keeps dismissing JavaScript dialogs.
///
/// When an alert / confirm / prompt / beforeunload opens, puppeteer's tool execution never returns,
/// MCP's toolMutex stays held, and every subsequent request waits. Chrome's PageHandler tracks
/// pending dialogs per client, so a client that connects after the dialog opened gets `No dialog is
/// showing` when it sends `Page.handleJavaScriptDialog`. A connection that ran `Page.enable` before
/// the dialog opened has to be kept alive.
pub(crate) struct DialogWatcher {
    target_id: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DialogWatcher {
    /// Connects to the tab and starts the event subscription thread. If connecting or `Page.enable`
    /// fails, the caller should still carry on, so the error is only returned and the daemon keeps
    /// running.
    pub(crate) fn spawn(port: u16, target_id: &str, session_id: &str) -> Result<Self, String> {
        let targets = list_page_targets(port)?;
        let target = targets
            .iter()
            .find(|target| target.id == target_id)
            .ok_or_else(|| format!("page target {target_id} is gone"))?;
        let mut client = CdpClient::connect(port, &target.websocket_path)?;
        client.call(serde_json::json!({ "method": "Page.enable" }))?;
        client.set_read_timeout(Duration::from_millis(500))?;

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = std::sync::Arc::clone(&stop);
        let session = session_id.to_string();
        let watched = target_id.to_string();
        thread::Builder::new()
            .name(format!("dialog-watch-{session_id}"))
            .spawn(move || watch_dialogs(client, stop_thread, &session, &watched))
            .map_err(|error| format!("failed to start the dialog watcher: {error}"))?;
        Ok(Self {
            target_id: target_id.to_string(),
            stop,
        })
    }

    pub(crate) fn target_id(&self) -> &str {
        &self.target_id
    }
}

impl Drop for DialogWatcher {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::fmt::Debug for DialogWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DialogWatcher")
            .field("target_id", &self.target_id)
            .finish()
    }
}

fn watch_dialogs(
    mut client: CdpClient,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    session_id: &str,
    target_id: &str,
) {
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let frame = match client.read_text_deadline() {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(error) => {
                eprintln!(
                    "dialog_watch_stopped session={session_id} target={target_id} reason={error}"
                );
                return;
            }
        };
        let Ok(value) = parse_cdp_value(&frame, "CDP event") else {
            continue;
        };
        if value.get("method").and_then(|method| method.as_str())
            != Some("Page.javascriptDialogOpening")
        {
            continue;
        }
        let params = value.get("params");
        let dialog_type = params
            .and_then(|params| params.get("type"))
            .and_then(|dialog_type| dialog_type.as_str())
            .unwrap_or("unknown");
        let accept = dialog_accepts(dialog_type);
        let _ = client.set_read_timeout(Duration::from_secs(5));
        let outcome = client.call(serde_json::json!({
            "method": "Page.handleJavaScriptDialog",
            "params": { "accept": accept }
        }));
        let _ = client.set_read_timeout(Duration::from_millis(500));
        match outcome {
            Ok(_) => eprintln!(
                "dialog_handled session={session_id} target={target_id} type={dialog_type} accept={accept}"
            ),
            Err(error) => eprintln!(
                "dialog_handle_failed session={session_id} target={target_id} type={dialog_type} error={error}"
            ),
        }
    }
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

pub(crate) const MAX_CDP_JSON_DEPTH: usize = 2048;

fn check_json_depth(text: &str, max_depth: usize) -> Result<(), String> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return Err(format!("JSON nesting depth exceeds limit of {max_depth}"));
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Reads a CDP response into a `Value`. `serde_json` stops at 128 levels of nesting by default, so
/// responses from pages with deep DOMs such as Gmail fail with `recursion limit exceeded`. Bound
/// the maximum nesting depth explicitly before disabling `serde_json`'s 128-level limit so a
/// pathological payload cannot overflow the worker thread stack.
pub(crate) fn parse_cdp_value(text: &str, what: &str) -> Result<Value, String> {
    use serde::Deserialize;

    check_json_depth(text, MAX_CDP_JSON_DEPTH)
        .map_err(|error| format!("failed to parse {what}: {error}"))?;
    let mut deserializer = serde_json::Deserializer::from_str(text);
    deserializer.disable_recursion_limit();
    Value::deserialize(&mut deserializer)
        .map_err(|error| format!("failed to parse {what}: {error}"))
}

fn evaluate_value(client: &mut CdpClient, expression: &str) -> Result<Value, String> {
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
    if let Some(details) = result.get("exceptionDetails") {
        let text = details
            .get("exception")
            .and_then(|exception| exception.get("description"))
            .and_then(|description| description.as_str())
            .or_else(|| details.get("text").and_then(|text| text.as_str()))
            .unwrap_or("unknown evaluation error");
        return Err(format!("expression threw: {text}"));
    }
    Ok(result
        .get("result")
        .and_then(|inner| inner.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Gets the CDP objectId of the element returned by a JS expression. This avoids pulling in the
/// whole DOM tree via `DOM.getDocument`, so responses stay small even on pages with many nodes.
fn evaluate_object_id(client: &mut CdpClient, expression: &str) -> Result<Option<String>, String> {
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
    if let Some(details) = result.get("exceptionDetails") {
        let text = details
            .get("exception")
            .and_then(|exception| exception.get("description"))
            .and_then(|description| description.as_str())
            .or_else(|| details.get("text").and_then(|text| text.as_str()))
            .unwrap_or("unknown evaluation error");
        return Err(format!("expression threw: {text}"));
    }
    Ok(result
        .get("result")
        .and_then(|inner| inner.get("objectId"))
        .and_then(|object_id| object_id.as_str())
        .map(|object_id| object_id.to_string()))
}

/// Releases a remote object once it is no longer needed. Failure does not change whether the caller
/// succeeds.
fn release_object(client: &mut CdpClient, object_id: &str) {
    let _ = client.call(serde_json::json!({
        "method": "Runtime.releaseObject",
        "params": { "objectId": object_id }
    }));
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

fn wait_diagnostics(client: &mut CdpClient, expression: &str) -> String {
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

fn is_transient_navigation_error(error: &str) -> bool {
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

fn reject_non_regular_output_target(path: &Path, tool: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "{tool} filePath must not be a symbolic link: {}",
                    path.display()
                ));
            }
            if !metadata.is_file() {
                return Err(format!(
                    "{tool} filePath must be a regular file: {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "failed to inspect {tool} filePath {}: {error}",
            path.display()
        )),
    }
}

pub(crate) fn allowed_output_path(path: &Path, tool: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("{tool} filePath must be absolute"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{tool} filePath has no parent"))?;
    let parent = parent
        .canonicalize()
        .map_err(|error| format!("failed to resolve {tool} output parent: {error}"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{tool} filePath has no file name"))?;

    let mut roots = vec![std::env::temp_dir()];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home));
    }
    let allowed = roots
        .into_iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| parent.starts_with(root));
    if !allowed {
        return Err(format!(
            "{tool} filePath must be under HOME or the OS temp directory"
        ));
    }
    let candidate = parent.join(file_name);
    reject_non_regular_output_target(&candidate, tool)?;
    Ok(candidate)
}

fn write_output_file_atomically(output: &Path, bytes: &[u8], tool: &str) -> Result<(), String> {
    static TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = output
        .parent()
        .ok_or_else(|| format!("{tool} filePath has no parent"))?;
    let file_name = output
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let nonce = TEMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|error| format!("failed to create {}: {error}", temp_path.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("failed to write {}: {error}", temp_path.display()))?;
        drop(file);
        reject_non_regular_output_target(output, tool)?;
        fs::rename(&temp_path, output)
            .map_err(|error| format!("failed to write {}: {error}", output.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Validates a path to upload. Restricts it to the same scope as the MCP roots ($HOME and the OS
/// temp directory) and only lets existing files through.
pub(crate) fn allowed_input_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("file path must be absolute: {}", path.display()));
    }
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
    if !resolved.is_file() {
        return Err(format!("not a file: {}", resolved.display()));
    }
    let mut roots = vec![std::env::temp_dir()];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home));
    }
    let allowed = roots
        .into_iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| resolved.starts_with(root));
    if !allowed {
        return Err(format!(
            "file path must be under HOME or the OS temp directory: {}",
            resolved.display()
        ));
    }
    Ok(resolved)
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
fn screenshot_clip(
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
const SCREENSHOT_READ_TIMEOUTS: [Duration; 3] = [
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

fn dispatch_click(client: &mut CdpClient, x: f64, y: f64) -> Result<(), String> {
    for event_type in ["mousePressed", "mouseReleased"] {
        client.call(serde_json::json!({
            "method": "Input.dispatchMouseEvent",
            "params": {
                "type": event_type,
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }
        }))?;
    }
    Ok(())
}

pub(crate) fn click_at(port: u16, target_id: &str, x: f64, y: f64) -> Result<(), String> {
    let mut client = connect_page_client(port, target_id)?;
    dispatch_click(&mut client, x, y)
}

pub(crate) fn click_selector(
    port: u16,
    target_id: &str,
    selector: &str,
) -> Result<(f64, f64), String> {
    let mut client = connect_page_client(port, target_id)?;
    let located = frame::locate(&mut client, selector)?;
    let point = frame::click_point(&mut client, &located);
    located.release(&mut client);
    let (x, y) = point?;
    dispatch_click(&mut client, x, y)?;
    Ok((x, y))
}

/// The visible clickable elements of the top frame, in document order.
/// One collection serves both click_text and list_clickables, so the
/// 1-based numbers list_clickables prints are the indexes click_text
/// resolves against. Resolving at call time keeps clicks independent of
/// snapshot uids, which change on every snapshot.
const CLICKABLES_FN: &str = r#"() => {
  const els = [];
  const seen = new Set();
  for (const el of document.querySelectorAll('a, button, input, select, textarea, summary, [role="button"], [role="link"], [role="menuitem"], [role="tab"], [role="checkbox"], [role="radio"], [onclick]')) {
    if (seen.has(el)) continue;
    seen.add(el);
    const style = getComputedStyle(el);
    const rect = el.getBoundingClientRect();
    if (style.display === 'none' || style.visibility === 'hidden' || rect.width === 0 || rect.height === 0) continue;
    els.push(el);
  }
  return els;
}"#;

const CLICKABLE_DESCRIBE_JS: &str = r#"el => {
  let label = (el.innerText || '').trim().replace(/\s+/g, ' ');
  if (!label) label = (el.getAttribute('aria-label') || '').trim();
  if (!label && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) label = el.value || el.placeholder || '';
  if (!label) label = (el.getAttribute('title') || '').trim();
  return {
    tag: el.tagName.toLowerCase(),
    type: el.getAttribute('type') || '',
    label: label.slice(0, 80),
    href: el.tagName === 'A' ? (el.getAttribute('href') || '') : '',
    disabled: !!el.disabled,
  };
}"#;

fn collect_clickables(client: &mut CdpClient) -> Result<Vec<Value>, String> {
    let expression = format!("({CLICKABLES_FN})().map({CLICKABLE_DESCRIBE_JS})");
    let value = evaluate_value(client, &expression)?;
    Ok(value.as_array().cloned().unwrap_or_default())
}

fn clickable_str<'a>(clickable: &'a Value, key: &str) -> &'a str {
    clickable.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn clickable_disabled(clickable: &Value) -> bool {
    clickable.get("disabled").and_then(|v| v.as_bool()) == Some(true)
}

pub(crate) fn format_clickable(index: usize, clickable: &Value) -> String {
    let tag = clickable_str(clickable, "tag");
    let ty = clickable_str(clickable, "type");
    let kind = if ty.is_empty() {
        tag.to_string()
    } else {
        format!("{tag} type={ty}")
    };
    let mut line = format!(
        "{}. [{}] \"{}\"",
        index + 1,
        kind,
        clickable_str(clickable, "label")
    );
    let href = clickable_str(clickable, "href");
    if !href.is_empty() {
        line.push_str(&format!(" -> {href}"));
    }
    if clickable_disabled(clickable) {
        line.push_str(" (disabled)");
    }
    line
}

fn normalize_label(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(crate) fn label_matches(label: &str, query: &str, exact: bool) -> bool {
    let label = normalize_label(label);
    let query = normalize_label(query);
    if exact {
        label == query
    } else {
        label.contains(&query)
    }
}

pub(crate) fn list_clickables(
    port: u16,
    target_id: &str,
    filter: Option<&str>,
) -> Result<String, String> {
    let mut client = connect_page_client(port, target_id)?;
    let candidates = collect_clickables(&mut client)?;
    let mut lines = Vec::new();
    let mut matched = 0;
    for (index, clickable) in candidates.iter().enumerate() {
        if let Some(filter) = filter {
            if !label_matches(clickable_str(clickable, "label"), filter, false) {
                continue;
            }
        }
        matched += 1;
        if lines.len() < 100 {
            lines.push(format_clickable(index, clickable));
        }
    }
    if lines.is_empty() {
        return Ok(match filter {
            Some(filter) => {
                format!(
                    "no clickable elements match \"{filter}\" ({})",
                    candidates.len()
                )
            }
            None => "no clickable elements on the page".to_string(),
        });
    }
    let mut out = lines.join("\n");
    if matched > lines.len() {
        out.push_str(&format!("\n... and {} more", matched - lines.len()));
    }
    Ok(out)
}

pub(crate) fn click_text(
    port: u16,
    target_id: &str,
    text: &str,
    exact: bool,
    index: Option<usize>,
) -> Result<String, String> {
    let mut client = connect_page_client(port, target_id)?;
    let candidates = collect_clickables(&mut client)?;
    let matches: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, clickable)| {
            !clickable_disabled(clickable)
                && label_matches(clickable_str(clickable, "label"), text, exact)
        })
        .map(|(index, _)| index)
        .collect();
    let chosen = match (matches.len(), index) {
        (0, _) => {
            return Err(format!(
                "no clickable element matches \"{text}\" ({} clickable elements on the page)",
                candidates.len()
            ));
        }
        (1, _) => matches[0],
        (_, Some(number)) => {
            let idx = number.saturating_sub(1);
            if !matches.contains(&idx) {
                return Err(format!(
                    "index {number} does not match \"{text}\"; matching numbers: {}",
                    matches
                        .iter()
                        .map(|i| (i + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            idx
        }
        (_, None) => {
            let listing = matches
                .iter()
                .map(|&i| format_clickable(i, &candidates[i]))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "\"{text}\" matches {} clickable elements; pass 'index' to choose one:\n{listing}",
                matches.len()
            ));
        }
    };
    let expected_label = clickable_str(&candidates[chosen], "label");
    let expression = format!(
        "(() => {{ const els = ({CLICKABLES_FN})(); const el = els[{chosen}]; \
         if (!el) return null; \
         const desc = ({CLICKABLE_DESCRIBE_JS})(el); \
         el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); \
         const r = el.getBoundingClientRect(); \
         return {{ x: r.x + r.width / 2, y: r.y + r.height / 2, label: desc.label, disabled: desc.disabled }}; }})()"
    );
    let point = evaluate_value(&mut client, &expression)?;
    let (x, y) = verify_clicked_candidate(chosen, expected_label, &point)?;
    dispatch_click(&mut client, x, y)?;
    Ok(format!("clicked \"{expected_label}\" at ({x:.0}, {y:.0})"))
}

pub(crate) fn verify_clicked_candidate(
    chosen: usize,
    expected_label: &str,
    point: &Value,
) -> Result<(f64, f64), String> {
    if point.is_null() {
        return Err(format!(
            "clickable element {} is no longer on the page",
            chosen + 1
        ));
    }
    if clickable_disabled(point) {
        return Err(format!(
            "clickable element {} (\"{expected_label}\") became disabled before click",
            chosen + 1
        ));
    }
    let actual_label = clickable_str(point, "label");
    if normalize_label(actual_label) != normalize_label(expected_label) {
        return Err(format!(
            "clickable element {} changed from \"{expected_label}\" to \"{actual_label}\" before click; retry click_text",
            chosen + 1
        ));
    }
    let x = point
        .get("x")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("clickable element {} is no longer on the page", chosen + 1))?;
    let y = point
        .get("y")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("clickable element {} is no longer on the page", chosen + 1))?;
    Ok((x, y))
}

fn key_info(key: &str) -> (String, i64, Option<String>) {
    // Maps to (code, windowsVirtualKeyCode, text). text is set only for keys that produce character
    // input.
    match key {
        "Enter" => ("Enter".to_string(), 13, Some("\r".to_string())),
        "Escape" => ("Escape".to_string(), 27, None),
        "Tab" => ("Tab".to_string(), 9, None),
        "Backspace" => ("Backspace".to_string(), 8, None),
        "Delete" => ("Delete".to_string(), 46, None),
        "ArrowUp" => ("ArrowUp".to_string(), 38, None),
        "ArrowDown" => ("ArrowDown".to_string(), 40, None),
        "ArrowLeft" => ("ArrowLeft".to_string(), 37, None),
        "ArrowRight" => ("ArrowRight".to_string(), 39, None),
        "Home" => ("Home".to_string(), 36, None),
        "End" => ("End".to_string(), 35, None),
        "PageUp" => ("PageUp".to_string(), 33, None),
        "PageDown" => ("PageDown".to_string(), 34, None),
        " " | "Space" => ("Space".to_string(), 32, Some(" ".to_string())),
        other if other.chars().count() == 1 => {
            let ch = other.chars().next().unwrap();
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{}", ch.to_ascii_uppercase())
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else {
                String::new()
            };
            (
                code,
                ch.to_ascii_uppercase() as i64,
                Some(other.to_string()),
            )
        }
        other => (other.to_string(), 0, None),
    }
}

pub(crate) fn dispatch_key(
    port: u16,
    target_id: &str,
    key: &str,
    modifiers: u64,
) -> Result<(), String> {
    let mut client = connect_page_client(port, target_id)?;
    let (code, virtual_key_code, text) = key_info(key);
    let mut down = serde_json::json!({
        "method": "Input.dispatchKeyEvent",
        "params": {
            "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": virtual_key_code,
            "nativeVirtualKeyCode": virtual_key_code,
            "modifiers": modifiers
        }
    });
    if let Some(text) = &text {
        down["params"]["text"] = serde_json::json!(text);
        down["params"]["unmodifiedText"] = serde_json::json!(text);
    }
    client.call(down)?;
    client.call(serde_json::json!({
        "method": "Input.dispatchKeyEvent",
        "params": {
            "type": "keyUp",
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": virtual_key_code,
            "nativeVirtualKeyCode": virtual_key_code,
            "modifiers": modifiers
        }
    }))?;
    Ok(())
}

fn validate_input_files(files: &[String]) -> Result<Vec<String>, String> {
    files
        .iter()
        .map(|path| {
            allowed_input_path(Path::new(path))
                .map(|resolved| resolved.to_string_lossy().into_owned())
        })
        .collect()
}

pub(crate) fn set_file_input_files(
    port: u16,
    target_id: &str,
    files: &[String],
) -> Result<(), String> {
    if files.is_empty() {
        return Err("upload_file fallback requires at least one file".to_string());
    }
    let validated = validate_input_files(files)?;
    let mut client = connect_page_client(port, target_id)?;
    let object_id = first_file_input_object_id(&mut client)?;
    let outcome = client.call(serde_json::json!({
        "method": "DOM.setFileInputFiles",
        "params": {
            "objectId": object_id,
            "files": validated
        }
    }));
    release_object(&mut client, &object_id);
    outcome?;
    Ok(())
}

/// Hands files to the `input[type=file]` matched by the selector. Not using the file chooser leaves
/// no way to steal another session's chooser, and on pages with several file inputs the caller
/// decides which one gets the attachment. `iframe >>> input` reaches inside iframes.
pub(crate) fn set_file_input(
    port: u16,
    target_id: &str,
    selector: &str,
    files: &[String],
) -> Result<(), String> {
    if files.is_empty() {
        return Err("set_file_input requires at least one file".to_string());
    }
    let validated = validate_input_files(files)?;
    let mut client = connect_page_client(port, target_id)?;
    let located = frame::locate(&mut client, selector)?;
    let outcome = if frame::is_file_input(&mut client, &located)? {
        frame::set_files(&mut client, &located, &validated)
    } else {
        Err(frame::not_file_input(&mut client, &located, selector))
    };
    located.release(&mut client);
    outcome
}

/// CDP key modifier bit for the platform's Select-All shortcut (`Meta` = 4 on macOS, `Ctrl` = 2
/// elsewhere).
pub(crate) fn select_all_modifiers_for_os(os: &str) -> u64 {
    if os == "macos" { 4 } else { 2 }
}

/// Gives the selector's element real focus and inserts the string with `Input.insertText`. This
/// follows the same path as real key input, so the value sticks even in frameworks (some
/// React-based ATSs) whose state is not updated by a native value setter plus an `input` event.
pub(crate) fn type_into(
    port: u16,
    target_id: &str,
    selector: &str,
    text: &str,
    clear: bool,
) -> Result<(), String> {
    let mut client = connect_page_client(port, target_id)?;
    let located = frame::locate(&mut client, selector)?;
    let focused = frame::focus(&mut client, &located);
    if !matches!(focused, Ok(true)) {
        let message = match focused {
            Ok(_) => {
                frame::failure_context(&mut client, &located, selector, "could not focus selector")
            }
            Err(error) => error,
        };
        located.release(&mut client);
        return Err(message);
    }
    let dom_selected = if clear {
        frame::select_all(&mut client, &located).unwrap_or(false)
    } else {
        false
    };
    located.release(&mut client);
    if clear {
        if !dom_selected {
            let modifiers = select_all_modifiers_for_os(std::env::consts::OS);
            for event_type in ["keyDown", "keyUp"] {
                client.call(serde_json::json!({
                    "method": "Input.dispatchKeyEvent",
                    "params": {
                        "type": event_type,
                        "key": "a",
                        "code": "KeyA",
                        "windowsVirtualKeyCode": 65,
                        "nativeVirtualKeyCode": 65,
                        "modifiers": modifiers
                    }
                }))?;
            }
        }
        for event_type in ["keyDown", "keyUp"] {
            client.call(serde_json::json!({
                "method": "Input.dispatchKeyEvent",
                "params": {
                    "type": event_type,
                    "key": "Delete",
                    "code": "Delete",
                    "windowsVirtualKeyCode": 46,
                    "nativeVirtualKeyCode": 46
                }
            }))?;
        }
    }
    client.call(serde_json::json!({
        "method": "Input.insertText",
        "params": {"text": text}
    }))?;
    Ok(())
}

/// Finds the file input used by the `upload_file` fallback. Inputs inside a form are checked first
/// so that sites with a hidden input at the top of the page do not miss the real attachment field.
fn first_file_input_object_id(client: &mut CdpClient) -> Result<String, String> {
    for selector in ["form input[type=file]", "input[type=file]"] {
        let selector_json = serde_json::json!(selector).to_string();
        if let Some(object_id) =
            evaluate_object_id(client, &format!("document.querySelector({selector_json})"))?
        {
            return Ok(object_id);
        }
    }
    Err("no input[type=file] for upload_file fallback".to_string())
}

fn list_page_targets(port: u16) -> Result<Vec<PageTarget>, String> {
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

fn http_put(port: u16, path: &str) -> Result<String, String> {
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

pub(crate) const MAX_CDP_MESSAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_HTTP_HEADER_LINE_BYTES: usize = 64 * 1024;
const MAX_HTTP_HEADER_LINES: usize = 256;
const MAX_WS_HANDSHAKE_BYTES: usize = 64 * 1024;
const CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CDP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

fn connect_devtools_tcp(port: u16, what: &str) -> Result<TcpStream, String> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&addr, CDP_CONNECT_TIMEOUT)
        .map_err(|error| format!("failed to connect {what}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| format!("failed to configure {what} timeout: {error}"))?;
    stream
        .set_write_timeout(Some(CDP_WRITE_TIMEOUT))
        .map_err(|error| format!("failed to configure {what} write timeout: {error}"))?;
    Ok(stream)
}

fn fill_random_bytes(buf: &mut [u8]) {
    if let Ok(mut urandom) = fs::File::open("/dev/urandom") {
        if urandom.read_exact(buf).is_ok() {
            return;
        }
    }
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ (std::process::id() as u64).rotate_left(17)
        ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, std::sync::atomic::Ordering::Relaxed);
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    for byte in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state & 0xff) as u8;
    }
}

pub(crate) fn random_ws_mask() -> [u8; 4] {
    let mut mask = [0_u8; 4];
    fill_random_bytes(&mut mask);
    if mask == [0, 0, 0, 0] {
        mask[0] = 1;
    }
    mask
}

pub(crate) fn generate_ws_key() -> String {
    let mut nonce = [0_u8; 16];
    fill_random_bytes(&mut nonce);
    BASE64_STANDARD.encode(nonce)
}

fn http_get(port: u16, path: &str) -> Result<String, String> {
    http_request(port, "GET", path)
}

pub(crate) fn http_request(port: u16, method: &str, path: &str) -> Result<String, String> {
    let mut stream = connect_devtools_tcp(port, "DevTools HTTP")?;
    stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .map_err(|error| format!("failed to request DevTools HTTP: {error}"))?;
    // Chrome may keep the connection open even after sending Connection: close, so an EOF-based
    // read_to_string dies on the read timeout (EAGAIN). Read Content-Length and read exactly that
    // much body.
    let mut reader = BufReader::new(&mut stream);
    let mut status = String::new();
    crate::router::read_bounded_line(
        &mut reader,
        &mut status,
        MAX_HTTP_HEADER_LINE_BYTES,
        "DevTools HTTP status",
    )
    .map_err(|error| format!("failed to read DevTools HTTP status: {error}"))?;
    if !status.starts_with("HTTP/1.1 200") && !status.starts_with("HTTP/1.0 200") {
        return Err(format!("DevTools HTTP returned {}", status.trim_end()));
    }
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;
    loop {
        header_count += 1;
        if header_count > MAX_HTTP_HEADER_LINES {
            return Err("DevTools HTTP returned too many header lines".to_string());
        }
        let mut line = String::new();
        crate::router::read_bounded_line(
            &mut reader,
            &mut line,
            MAX_HTTP_HEADER_LINE_BYTES,
            "DevTools HTTP header",
        )
        .map_err(|error| format!("failed to read DevTools HTTP headers: {error}"))?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, raw_value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let raw_len = raw_value.trim().parse::<u64>().map_err(|_| {
                    format!("invalid DevTools HTTP Content-Length: {}", raw_value.trim())
                })?;
                let parsed = usize::try_from(raw_len)
                    .ok()
                    .filter(|&len| len <= MAX_CDP_MESSAGE_BYTES)
                    .ok_or_else(|| {
                        format!(
                            "DevTools HTTP body exceeds {MAX_CDP_MESSAGE_BYTES} bytes ({raw_len})"
                        )
                    })?;
                content_length = Some(parsed);
            }
        }
    }
    match content_length {
        Some(length) => {
            let mut body = vec![0_u8; length];
            reader
                .read_exact(&mut body)
                .map_err(|error| format!("failed to read DevTools HTTP body: {error}"))?;
            String::from_utf8(body)
                .map_err(|error| format!("DevTools HTTP body is not UTF-8: {error}"))
        }
        None => {
            // No Content-Length (chunked etc. is not expected from DevTools): read bounded until EOF.
            let mut body = Vec::new();
            std::io::Read::take(
                &mut reader,
                (MAX_CDP_MESSAGE_BYTES as u64).saturating_add(1),
            )
            .read_to_end(&mut body)
            .map_err(|error| format!("failed to read DevTools HTTP body: {error}"))?;
            if body.len() > MAX_CDP_MESSAGE_BYTES {
                return Err(format!(
                    "DevTools HTTP body exceeds {MAX_CDP_MESSAGE_BYTES} bytes"
                ));
            }
            String::from_utf8(body)
                .map_err(|error| format!("DevTools HTTP body is not UTF-8: {error}"))
        }
    }
}

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

pub(crate) struct CdpClient {
    stream: TcpStream,
    rx_buf: Vec<u8>,
    fragment_buf: Option<Vec<u8>>,
    call_timeout: Duration,
    next_id: i64,
}

impl CdpClient {
    pub(crate) fn set_read_timeout(&mut self, timeout: Duration) -> Result<(), String> {
        self.call_timeout = timeout;
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(|error| format!("failed to configure DevTools WebSocket timeout: {error}"))
    }

    pub(crate) fn connect(port: u16, path: &str) -> Result<Self, String> {
        let mut stream = connect_devtools_tcp(port, "DevTools WebSocket")?;
        let key = generate_ws_key();
        stream
            .write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
                )
                .as_bytes(),
            )
            .map_err(|error| format!("failed to write DevTools WebSocket handshake: {error}"))?;
        let mut rx_buf = Vec::with_capacity(512);
        let header_end = loop {
            if let Some(pos) = rx_buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos;
            }
            if rx_buf.len() >= MAX_WS_HANDSHAKE_BYTES {
                return Err("DevTools WebSocket handshake headers exceed maximum size".to_string());
            }
            let mut chunk = [0_u8; 1024];
            let max_read = (MAX_WS_HANDSHAKE_BYTES + 4)
                .saturating_sub(rx_buf.len())
                .min(chunk.len());
            let read = stream
                .read(&mut chunk[..max_read])
                .map_err(|error| format!("failed to read DevTools WebSocket handshake: {error}"))?;
            if read == 0 {
                return Err(
                    "failed to read DevTools WebSocket handshake: unexpected EOF".to_string(),
                );
            }
            rx_buf.extend_from_slice(&chunk[..read]);
        };
        let header_text = std::str::from_utf8(&rx_buf[..header_end]).map_err(|error| {
            format!("DevTools WebSocket handshake headers are not UTF-8: {error}")
        })?;
        let mut lines = header_text.split("\r\n");
        let status = lines.next().unwrap_or("");
        if !status.starts_with("HTTP/1.1 101") && !status.starts_with("HTTP/1.0 101") {
            return Err(format!(
                "DevTools WebSocket handshake returned {}",
                status.trim_end()
            ));
        }
        let mut has_upgrade_websocket = false;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("upgrade")
                    && value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
                {
                    has_upgrade_websocket = true;
                }
            }
        }
        if !has_upgrade_websocket {
            return Err(
                "DevTools WebSocket handshake missing Upgrade: websocket header".to_string(),
            );
        }
        // Keep any bytes already received past `\r\n\r\n` so an early WebSocket frame arriving in
        // the same TCP read as the 101 response is preserved intact.
        rx_buf.drain(..header_end + 4);
        Ok(Self {
            stream,
            rx_buf,
            fragment_buf: None,
            call_timeout: Duration::from_secs(10),
            next_id: 1,
        })
    }

    pub(crate) fn call_in(
        &mut self,
        session_id: Option<&str>,
        mut request: Value,
    ) -> Result<Value, String> {
        if let Some(session_id) = session_id {
            request["sessionId"] = serde_json::json!(session_id);
        }
        self.call(request)
    }

    pub(crate) fn call(&mut self, mut request: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = serde_json::json!(id);
        write_ws_text(&mut self.stream, &request.to_string())?;
        let deadline = Instant::now() + self.call_timeout;
        let result = (|| -> Result<Value, String> {
            loop {
                let response = self
                    .read_next_text_frame(Some(deadline), false)?
                    .ok_or_else(|| {
                        format!(
                            "failed to read CDP WebSocket frame: timed out after {}ms waiting for CDP response",
                            self.call_timeout.as_millis()
                        )
                    })?;
                let value = parse_cdp_value(&response, "CDP response")?;
                if value.get("id").and_then(|value| value.as_i64()) == Some(id) {
                    if let Some(error) = value.get("error") {
                        return Err(format!("CDP call failed: {error}"));
                    }
                    return Ok(value);
                }
            }
        })();
        let _ = self.stream.set_read_timeout(Some(self.call_timeout));
        result
    }

    /// Returns `Ok(None)` when the socket read timeout expires while waiting for more bytes.
    /// Partial frame bytes and in-flight fragments stay buffered in `self.rx_buf` / `self.fragment_buf`
    /// so subsequent calls never lose frame alignment.
    pub(crate) fn read_text_deadline(&mut self) -> Result<Option<String>, String> {
        self.read_next_text_frame(None, true)
    }

    fn read_next_text_frame(
        &mut self,
        deadline: Option<Instant>,
        allow_timeout_none: bool,
    ) -> Result<Option<String>, String> {
        loop {
            while let Some(frame) = try_take_ws_frame(&mut self.rx_buf)? {
                match frame.opcode {
                    0x1 => {
                        if self.fragment_buf.is_some() {
                            return Err(
                                "unexpected new CDP WebSocket text frame during fragmented message"
                                    .to_string(),
                            );
                        }
                        if frame.fin {
                            return String::from_utf8(frame.payload).map(Some).map_err(|error| {
                                format!("CDP WebSocket text is not UTF-8: {error}")
                            });
                        }
                        self.fragment_buf = Some(frame.payload);
                    }
                    0x0 => {
                        let Some(accumulated) = self.fragment_buf.as_mut() else {
                            return Err("unexpected CDP WebSocket continuation frame".to_string());
                        };
                        accumulated
                            .len()
                            .checked_add(frame.payload.len())
                            .filter(|&len| len <= MAX_CDP_MESSAGE_BYTES)
                            .ok_or_else(|| {
                                format!(
                                    "CDP WebSocket message exceeds {MAX_CDP_MESSAGE_BYTES} bytes"
                                )
                            })?;
                        accumulated.extend_from_slice(&frame.payload);
                        if frame.fin {
                            let full = self.fragment_buf.take().unwrap_or_default();
                            return String::from_utf8(full).map(Some).map_err(|error| {
                                format!("CDP WebSocket text is not UTF-8: {error}")
                            });
                        }
                    }
                    0x9 => {
                        write_ws_frame(&mut self.stream, 0x8A, &frame.payload)?;
                    }
                    0xA => {}
                    0x8 => return Err("CDP WebSocket closed".to_string()),
                    other => return Err(format!("unexpected CDP WebSocket opcode {other}")),
                }
            }

            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                self.stream
                    .set_read_timeout(Some(remaining))
                    .map_err(|error| {
                        format!("failed to configure DevTools WebSocket timeout: {error}")
                    })?;
            }

            let mut chunk = [0_u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err("failed to read CDP WebSocket frame: unexpected EOF".to_string());
                }
                Ok(bytes) => {
                    self.rx_buf.extend_from_slice(&chunk[..bytes]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if allow_timeout_none || deadline.is_some_and(|d| Instant::now() >= d) {
                        return Ok(None);
                    }
                    return Err(format!("failed to read CDP WebSocket frame: {error}"));
                }
                Err(error) => {
                    return Err(format!("failed to read CDP WebSocket frame: {error}"));
                }
            }
        }
    }
}

pub(crate) fn encode_ws_client_frame(fin_and_opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = random_ws_mask();
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(fin_and_opcode);
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    frame
}

fn write_ws_frame(
    stream: &mut TcpStream,
    fin_and_opcode: u8,
    payload: &[u8],
) -> Result<(), String> {
    let frame = encode_ws_client_frame(fin_and_opcode, payload);
    stream
        .write_all(&frame)
        .map_err(|error| format!("failed to write CDP WebSocket frame: {error}"))
}

fn write_ws_text(stream: &mut TcpStream, text: &str) -> Result<(), String> {
    write_ws_frame(stream, 0x81, text.as_bytes())
}

fn try_take_ws_frame(buf: &mut Vec<u8>) -> Result<Option<WsFrame>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err(format!(
            "unexpected CDP WebSocket reserved bits: {:#x}",
            buf[0]
        ));
    }
    let opcode = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let len_code = (buf[1] & 0x7f) as u64;
    let mut offset = 2usize;
    let raw_len = if len_code == 126 {
        if buf.len() < offset + 2 {
            return Ok(None);
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as u64;
        offset += 2;
        len
    } else if len_code == 127 {
        if buf.len() < offset + 8 {
            return Ok(None);
        }
        let mut extended = [0_u8; 8];
        extended.copy_from_slice(&buf[2..10]);
        offset += 8;
        u64::from_be_bytes(extended)
    } else {
        len_code
    };

    if !matches!(opcode, 0x0 | 0x1 | 0x8 | 0x9 | 0xA) {
        return Err(format!("unexpected CDP WebSocket opcode {opcode}"));
    }
    if opcode >= 0x8 {
        if !fin {
            return Err("fragmented CDP WebSocket control frame".to_string());
        }
        if raw_len > 125 {
            return Err(format!(
                "CDP WebSocket control frame payload exceeds 125 bytes ({raw_len})"
            ));
        }
    }
    let payload_len = usize::try_from(raw_len)
        .ok()
        .filter(|&len| len <= MAX_CDP_MESSAGE_BYTES)
        .ok_or_else(|| {
            format!("CDP WebSocket frame exceeds {MAX_CDP_MESSAGE_BYTES} bytes ({raw_len})")
        })?;
    let mask_len = if masked { 4 } else { 0 };
    let total_len = offset
        .checked_add(mask_len)
        .and_then(|n| n.checked_add(payload_len))
        .ok_or_else(|| "CDP WebSocket frame length overflow".to_string())?;
    if buf.len() < total_len {
        return Ok(None);
    }
    let mut payload = buf[offset + mask_len..total_len].to_vec();
    if masked {
        let mask = [
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ];
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    buf.drain(..total_len);
    Ok(Some(WsFrame {
        fin,
        opcode,
        payload,
    }))
}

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

fn exception_text(details: &Value) -> String {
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

fn evaluation_error(error: String) -> String {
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

/// After a script ran, waits until the DOM has had no mutation for 100ms, for at most 3 seconds,
/// as chrome-devtools-mcp does with `waitForStableDom`. The quiet period is measured with
/// `performance.now()` polled from the daemon, so timer throttling in a background tab does not
/// stretch it. Errors (a navigation, a missing body) end the wait.
fn wait_for_stable_dom_after(client: &mut CdpClient) {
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

fn navigate_page_with(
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
fn wait_navigation_loaded(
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

/// Writes `evaluate_script` output to `path` with its extension replaced by `.json`, as
/// chrome-devtools-mcp does; the path must be under HOME or the OS temp directory.
pub(crate) fn save_script_output(path: &Path, text: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("evaluate_script filePath must be absolute".to_string());
    }
    if path.file_name().is_none() {
        return Err("evaluate_script filePath has no file name".to_string());
    }
    let target = path.with_extension("json");
    let output = allowed_output_path(&target, "evaluate_script")?;
    write_output_file_atomically(&output, text.as_bytes(), "evaluate_script")?;
    Ok(output)
}
