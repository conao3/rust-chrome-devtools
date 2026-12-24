//! `upload_file` logging, error hints and the CDP fallback.

pub(super) const UPLOAD_FILE_HINT: &str = "Hint: use set_file_input with a CSS selector.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UploadFileOutcome {
    Ok,
    Error,
    FallbackOk,
    FallbackFailed,
}

impl UploadFileOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::FallbackOk => "fallback_ok",
            Self::FallbackFailed => "fallback_failed",
        }
    }
}

/// Escapes control characters and Unicode line separators, so a value taken from a request can
/// never start a new line in the daemon log.
pub(crate) fn log_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// The JSON-RPC id as it appears in the log: JSON-encoded (a string id keeps its quotes), with
/// control characters escaped.
pub(crate) fn upload_file_request_id(value: &serde_json::Value) -> String {
    match value.get("id") {
        Some(id) => log_escape(&id.to_string()),
        None => "none".to_string(),
    }
}

pub(crate) fn upload_file_start_log(
    request_id: &str,
    session_id: &str,
    page_id: Option<u64>,
    target_id: Option<&str>,
) -> String {
    let page = page_id.map_or_else(|| "none".to_string(), |page_id| page_id.to_string());
    format!(
        "upload_file_start request={request_id} session={session_id} page={page} target={}",
        target_id.unwrap_or("none")
    )
}

/// Start and end lines of one `upload_file` request. A line not written by the time the value is
/// dropped is written then: the start line with `page=none`, the end line with `outcome=error`.
pub(crate) struct UploadFileLog {
    request_id: String,
    session_id: String,
    started: bool,
    ended: bool,
}

impl UploadFileLog {
    pub(crate) fn new(value: &serde_json::Value, session_id: Option<&str>) -> Self {
        Self {
            request_id: upload_file_request_id(value),
            session_id: session_id.unwrap_or("none").to_string(),
            started: false,
            ended: false,
        }
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    pub(crate) fn start(&mut self, page_id: Option<u64>, target_id: Option<&str>) {
        if self.started {
            return;
        }
        self.started = true;
        eprintln!(
            "{}",
            upload_file_start_log(&self.request_id, &self.session_id, page_id, target_id)
        );
    }

    pub(crate) fn end(&mut self, outcome: UploadFileOutcome) {
        self.start(None, None);
        if self.ended {
            return;
        }
        self.ended = true;
        eprintln!(
            "{}",
            upload_file_end_log(&self.request_id, &self.session_id, outcome)
        );
    }
}

impl Drop for UploadFileLog {
    fn drop(&mut self) {
        self.end(UploadFileOutcome::Error);
    }
}

/// The log of an `upload_file` call, or `None` when `value` is not one.
pub(crate) fn upload_file_log_for_value(
    value: Option<&serde_json::Value>,
    session_id: Option<&str>,
) -> Option<UploadFileLog> {
    let value = value?;
    let is_upload_file = value.get("method").and_then(|method| method.as_str())
        == Some("tools/call")
        && value
            .get("params")
            .and_then(|params| params.get("name"))
            .and_then(|name| name.as_str())
            == Some("upload_file");
    is_upload_file.then(|| UploadFileLog::new(value, session_id))
}

pub(super) fn end_upload_file_log(log: &mut Option<UploadFileLog>, outcome: UploadFileOutcome) {
    if let Some(log) = log.as_mut() {
        log.end(outcome);
    }
}

/// Every page-scoped call forwarded to MCP carries the session's `pageId`, which is set inside
/// `arguments`. A call whose `arguments` is present but not an object cannot carry it.
pub(crate) fn page_scoped_arguments_error(value: &serde_json::Value) -> Option<String> {
    match value
        .get("params")
        .and_then(|params| params.get("arguments"))
    {
        None | Some(serde_json::Value::Object(_)) => None,
        Some(_) => Some("tool arguments must be a JSON object".to_string()),
    }
}

pub(crate) fn upload_file_end_log(
    request_id: &str,
    session_id: &str,
    outcome: UploadFileOutcome,
) -> String {
    format!(
        "upload_file_end request={request_id} session={session_id} outcome={}",
        outcome.as_str()
    )
}

pub(crate) fn upload_file_fallback_log(request_id: &str, session_id: &str, page_id: u64) -> String {
    format!("upload_file_fallback request={request_id} session={session_id} page={page_id}")
}

pub(crate) fn upload_file_fallback_failed_log(
    request_id: &str,
    session_id: &str,
    page_id: u64,
    error: &str,
) -> String {
    format!(
        "warning: upload_file_fallback_failed request={request_id} session={session_id} page={page_id} error={}",
        log_escape(error)
    )
}

pub(crate) fn upload_file_error_with_hint(line: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
        return line.to_string();
    };
    if let Some(text) = value
        .get_mut("result")
        .and_then(|result| result.get_mut("content"))
        .and_then(|content| content.as_array_mut())
        .and_then(|content| content.first_mut())
        .and_then(|item| item.get_mut("text"))
    {
        if let Some(existing) = text.as_str() {
            *text = serde_json::Value::String(format!("{existing}\n{UPLOAD_FILE_HINT}"));
        }
    }
    value.to_string()
}

pub(super) fn response_is_error(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .map(|response| {
            response.get("error").is_some()
                || response
                    .get("result")
                    .and_then(|result| result.get("isError"))
                    .and_then(|is_error| is_error.as_bool())
                    == Some(true)
        })
        .unwrap_or(false)
}

pub(super) fn upload_file_needs_fallback(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    let text = value
        .get("result")
        .and_then(|result| result.get("content"))
        .and_then(|content| content.as_array())
        .and_then(|content| content.first())
        .and_then(|item| item.get("text"))
        .and_then(|text| text.as_str())
        .unwrap_or("");
    value
        .get("result")
        .and_then(|result| result.get("isError"))
        .and_then(|is_error| is_error.as_bool())
        == Some(true)
        && text.contains("could not accept the file directly")
        && text.contains("clicking it did not trigger a file chooser")
}

pub(super) fn upload_file_paths(arguments: &serde_json::Value) -> Vec<String> {
    let mut paths = Vec::new();
    for key in ["filePath", "path"] {
        if let Some(path) = arguments.get(key).and_then(|value| value.as_str()) {
            paths.push(path.to_string());
        }
    }
    for key in ["filePaths", "files"] {
        if let Some(items) = arguments.get(key).and_then(|value| value.as_array()) {
            paths.extend(
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(|item| item.to_string()),
            );
        }
    }
    paths
}

pub(super) fn upload_file_fallback_response(line: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.get("id").cloned())
        .map(|id| {
            vec![
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": "uploaded file via CDP fallback"
                        }],
                        "structuredContent": {}
                    }
                })
                .to_string(),
            ]
        })
        .unwrap_or_default()
}
