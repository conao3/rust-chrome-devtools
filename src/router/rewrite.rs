//! Rewrites of MCP requests and responses: page id schemas, page markers and snapshot uids.

use super::*;
use std::collections::HashMap;
use std::collections::HashSet;

pub(super) fn strip_page_id_schema(line: &str) -> String {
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
    for tool in tools.iter_mut() {
        let name = tool
            .get("name")
            .and_then(|name| name.as_str())
            .unwrap_or("")
            .to_string();
        let takes_page_id = tool.pointer("/inputSchema/properties/pageId").is_some();
        if !runs_on_session_page(&name, takes_page_id) {
            continue;
        }
        let Some(schema) = tool.get_mut("inputSchema").and_then(|s| s.as_object_mut()) else {
            continue;
        };
        if let Some(properties) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
            properties.remove("pageId");
        }
        if let Some(required) = schema.get_mut("required").and_then(|r| r.as_array_mut()) {
            required.retain(|entry| entry.as_str() != Some("pageId"));
        }
    }
    value.to_string()
}

pub(super) fn rewrite_selected_page(line: &str, page_id: u64) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
        return line.to_string();
    };
    if let Some(pages) = value
        .get_mut("result")
        .and_then(|result| result.get_mut("structuredContent"))
        .and_then(|structured| structured.get_mut("pages"))
        .and_then(|pages| pages.as_array_mut())
    {
        for page in pages.iter_mut() {
            let is_target = page.get("id").and_then(|id| id.as_u64()) == Some(page_id);
            if let Some(object) = page.as_object_mut() {
                object.insert("selected".to_string(), serde_json::json!(is_target));
            }
        }
    }
    value.to_string()
}

/// The distinct raw uids of one response, in the order they first appear.
#[derive(Default)]
pub(crate) struct RawUids<'a> {
    seen: HashSet<&'a str>,
    pub(crate) ordered: Vec<String>,
}

impl<'a> RawUids<'a> {
    fn push(&mut self, raw_uid: &'a str) {
        if self.seen.insert(raw_uid) {
            self.ordered.push(raw_uid.to_string());
        }
    }
}

pub(super) fn collect_raw_uids<'a>(value: &'a serde_json::Value, out: &mut RawUids<'a>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if key == "uid" {
                    if let Some(raw_uid) = value.as_str() {
                        out.push(raw_uid);
                    }
                } else {
                    collect_raw_uids(value, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_raw_uids(item, out);
            }
        }
        serde_json::Value::String(text) => {
            collect_text_uids(text, out);
        }
        _ => {}
    }
}

pub(crate) fn is_snapshot_raw_uid(candidate: &str) -> bool {
    let Some((prefix, suffix)) = candidate.split_once('_') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.bytes().all(|byte| byte.is_ascii_digit())
        && !suffix.is_empty()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn should_rewrite_uid_response(
    tool_name: &str,
    arguments: Option<&serde_json::Value>,
) -> bool {
    tool_name == "take_snapshot"
        || arguments
            .and_then(|arguments| arguments.get("includeSnapshot"))
            .and_then(|value| value.as_bool())
            == Some(true)
}

pub(super) enum SnapshotTextPart<'a> {
    Segment(&'a str),
    Uid(&'a str),
}

pub(super) fn scan_snapshot_text_uids<'a>(
    text: &'a str,
    mut on_part: impl FnMut(SnapshotTextPart<'a>),
) {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut emitted = 0;
    let mut line_start = true;
    let mut in_quotes = false;
    let mut escaped = false;

    while index < bytes.len() {
        if !in_quotes
            && text[index..].starts_with("uid=")
            && (line_start || matches!(bytes[index - 1], b' ' | b'\t'))
        {
            let val_start = index + 4;
            let mut val_end = val_start;
            while val_end < bytes.len()
                && (bytes[val_end].is_ascii_alphanumeric() || bytes[val_end] == b'_')
            {
                val_end += 1;
            }
            let candidate = &text[val_start..val_end];
            let valid_boundary = val_end == bytes.len()
                || text[val_end..].chars().next().is_some_and(|ch| {
                    ch.is_whitespace() || matches!(ch, ')' | ']' | '}' | ',' | ';')
                });
            if is_snapshot_raw_uid(candidate) && valid_boundary {
                on_part(SnapshotTextPart::Segment(&text[emitted..val_start]));
                on_part(SnapshotTextPart::Uid(candidate));
                index = val_end;
                emitted = val_end;
                line_start = false;
                escaped = false;
                continue;
            }
        }

        let ch = text[index..].chars().next().expect("index < len");
        match ch {
            '\n' | '\r' => {
                line_start = true;
                in_quotes = false;
                escaped = false;
            }
            '\\' if in_quotes => {
                escaped = !escaped;
                line_start = false;
            }
            '"' if !escaped => {
                in_quotes = !in_quotes;
                line_start = false;
            }
            _ => {
                escaped = false;
                line_start = false;
            }
        }
        index += ch.len_utf8();
    }
    on_part(SnapshotTextPart::Segment(&text[emitted..]));
}

pub(crate) fn collect_text_uids<'a>(text: &'a str, out: &mut RawUids<'a>) {
    scan_snapshot_text_uids(text, |part| {
        if let SnapshotTextPart::Uid(raw_uid) = part {
            out.push(raw_uid);
        }
    });
}

pub(super) fn replace_raw_uids(
    value: &mut serde_json::Value,
    replacements: &HashMap<String, String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if key == "uid" {
                    if let Some(raw_uid) = value.as_str() {
                        if let Some(token) = replacements.get(raw_uid) {
                            *value = serde_json::Value::String(token.clone());
                        }
                    }
                } else {
                    replace_raw_uids(value, replacements);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                replace_raw_uids(item, replacements);
            }
        }
        serde_json::Value::String(text) => {
            *text = replace_text_uids(text, replacements);
        }
        _ => {}
    }
}

pub(crate) fn replace_text_uids(text: &str, replacements: &HashMap<String, String>) -> String {
    let mut output = String::with_capacity(text.len());
    scan_snapshot_text_uids(text, |part| match part {
        SnapshotTextPart::Segment(segment) => output.push_str(segment),
        SnapshotTextPart::Uid(raw_uid) => {
            if let Some(token) = replacements.get(raw_uid) {
                output.push_str(token);
            } else {
                output.push_str(raw_uid);
            }
        }
    });
    output
}

pub(super) fn rewrite_uid_response(
    line: &str,
    sessions: &SharedSessions,
    session_id: &str,
    page_id: u64,
) -> Result<String, String> {
    if response_is_error(line) {
        return Ok(line.to_string());
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
        return Ok(line.to_string());
    };
    let mut collected = RawUids::default();
    collect_raw_uids(&value, &mut collected);
    let raw_uids = collected.ordered;
    if raw_uids.is_empty() {
        return Ok(line.to_string());
    }
    let replacements = {
        let (lock, _) = &**sessions;
        let mut registry = lock
            .lock()
            .map_err(|_| "session registry poisoned".to_string())?;
        registry.record_snapshot_uids(session_id, page_id, &raw_uids)?
    };
    replace_raw_uids(&mut value, &replacements);
    Ok(value.to_string())
}

pub(super) fn rewrite_uid_responses(
    lines: Vec<String>,
    sessions: &SharedSessions,
    session_id: &str,
    page_id: u64,
) -> Result<Vec<String>, String> {
    lines
        .into_iter()
        .map(|line| rewrite_uid_response(&line, sessions, session_id, page_id))
        .collect()
}

pub(super) fn translate_uid_fields(
    arguments: &mut serde_json::Value,
    sessions: &SharedSessions,
    session_id: &str,
    page_id: u64,
) -> Result<(), String> {
    let (lock, _) = &**sessions;
    let registry = lock
        .lock()
        .map_err(|_| "session registry poisoned".to_string())?;
    translate_uid_key(arguments, "uid", &registry, session_id, page_id)?;
    translate_uid_key(arguments, "from_uid", &registry, session_id, page_id)?;
    translate_uid_key(arguments, "to_uid", &registry, session_id, page_id)?;
    if let Some(elements) = arguments
        .get_mut("elements")
        .and_then(|elements| elements.as_array_mut())
    {
        for element in elements {
            translate_uid_key(element, "uid", &registry, session_id, page_id)?;
        }
    }
    if let Some(args) = arguments
        .get_mut("args")
        .and_then(|args| args.as_array_mut())
    {
        for arg in args {
            if let Some(token) = arg.as_str() {
                *arg = serde_json::Value::String(
                    registry.translate_uid_token(session_id, page_id, token)?,
                );
            }
        }
    }
    Ok(())
}

pub(super) fn translate_uid_key(
    arguments: &mut serde_json::Value,
    key: &str,
    registry: &SessionRegistry,
    session_id: &str,
    page_id: u64,
) -> Result<(), String> {
    if let Some(value) = arguments.get_mut(key) {
        if let Some(token) = value.as_str() {
            *value = serde_json::Value::String(
                registry.translate_uid_token(session_id, page_id, token)?,
            );
        }
    }
    Ok(())
}

pub(super) fn request_error_line(value: &serde_json::Value, message: &str) -> Vec<String> {
    value
        .get("id")
        .cloned()
        .map(|id| vec![jsonrpc_error_response(id, -32000, message)])
        .unwrap_or_default()
}

pub(super) fn error_response_for_id(id: Option<serde_json::Value>, message: &str) -> Vec<String> {
    id.map(|id| vec![jsonrpc_error_response(id, -32000, message)])
        .unwrap_or_default()
}
