//! Routing of one client request to its handler.

use super::*;
use crate::cdp;
use crate::config::Profile;
use crate::daemon::current_port;
use crate::mcp::McpConnection;
use crate::tool_filter::DisabledTools;
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
pub(super) fn route_request(
    mcp: &McpConnection,
    profile: &Profile,
    sessions: &SharedSessions,
    session_id: Option<&str>,
    request: IncomingRequest,
    upload_file_cdp_fallback: bool,
) -> Result<Vec<String>, String> {
    let timeout = request.timeout();
    let IncomingRequest { raw, value } = request;
    let Some(value) = value else {
        return forward_line(mcp, &raw, timeout);
    };
    let method = value.get("method").and_then(|m| m.as_str()).unwrap_or("");
    if method == "tools/list" {
        let mut lines = forward_line(mcp, &raw, timeout)?;
        if let Some(last) = lines.last_mut() {
            *last = strip_page_id_schema(last);
            *last = inject_native_tool_defs(last);
            let disabled = DisabledTools::for_profile(profile);
            log_unmatched_disabled_tools(&disabled, last);
            *last = disabled.filter_tools_list(last);
        }
        return Ok(lines);
    }
    if method != "tools/call" {
        return forward_line(mcp, &raw, timeout);
    }
    let name = value
        .get("params")
        .and_then(|params| params.get("name"))
        .and_then(|name| name.as_str())
        .unwrap_or("")
        .to_string();
    let page_scoped = page_scoped_tool(mcp, &name)?;
    match name.as_str() {
        "new_page" => route_new_page(mcp, profile, sessions, session_id, value, timeout),
        "list_pages" => {
            let lines = {
                let _tabs = tab_changes();
                forward_line(mcp, &raw, timeout)?
            };
            mark_page_ids_listed(sessions, session_id, &lines);
            Ok(annotate_session_page(
                lines,
                session_id.and_then(|id| session_page(sessions, id)),
            ))
        }
        "select_page" => {
            route_select_page(mcp, profile, sessions, session_id, &value, &raw, timeout)
        }
        "close_page" => route_close_page(mcp, sessions, session_id, &value, timeout),
        other if runs_natively(other, value.pointer("/params/arguments")) => {
            let Some(session_id) = session_id else {
                return Err("native tool requires a bound session".to_string());
            };
            ensure_session_page(mcp, sessions, session_id, current_port(profile))?;
            if let Err(message) = ensure_session_target(mcp, profile, sessions, session_id) {
                let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
                return Ok(native_tool_response(
                    id,
                    format!("{other} failed: {message}"),
                    true,
                ));
            }
            try_native_tool_value(profile, sessions, Some(session_id), &value)
                .ok_or_else(|| format!("failed to route native tool: {other}"))
        }
        _ if page_scoped => {
            let other = name.as_str();
            // Dropping the log writes the start and end lines that are still missing, so every
            // upload_file request gets both, whichever path returns.
            let mut upload_log =
                (other == "upload_file").then(|| UploadFileLog::new(&value, session_id));
            let Some(session_id) = session_id else {
                return Err("page-scoped tool requires a bound session".to_string());
            };
            if let Some(message) = page_scoped_arguments_error(&value) {
                return Ok(request_error_line(&value, &message));
            }
            let page_id = ensure_session_page(mcp, sessions, session_id, current_port(profile))?;
            let mut forwarded = value;
            if let Some(log) = upload_log.as_mut() {
                let target_id = session_target_id(sessions, session_id);
                log.start(Some(page_id), target_id.as_deref());
            }
            let upload_request_id = upload_log.as_ref().map(|log| log.request_id().to_string());
            let upload_paths = if other == "upload_file" {
                forwarded
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .map(upload_file_paths)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            inject_page_id(&mut forwarded, page_id);
            if let Some(arguments) = forwarded
                .get_mut("params")
                .and_then(|params| params.get_mut("arguments"))
            {
                if let Err(message) = translate_uid_fields(arguments, sessions, session_id, page_id)
                {
                    return Ok(request_error_line(&forwarded, &message));
                }
            }
            let produces_snapshot =
                should_rewrite_uid_response(other, forwarded.pointer("/params/arguments"));
            let navigated_url = if other == "navigate_page" {
                forwarded
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .and_then(|arguments| arguments.get("url"))
                    .and_then(|url| url.as_str())
                    .map(|url| url.to_string())
            } else {
                None
            };
            let lines = forward_line(mcp, &forwarded.to_string(), timeout)?;
            let lines = if let Some(request_id) = upload_request_id.as_deref() {
                let needs_fallback =
                    lines.last().map(|line| upload_file_needs_fallback(line)) == Some(true);
                if needs_fallback && upload_file_cdp_fallback {
                    match current_port(profile)
                        .ok_or_else(|| "missing DevTools port".to_string())
                        .and_then(|port| {
                            // Pin the fallback to the session's tab as well. When the target id is
                            // unavailable, fail rather than hand off to another tab (the
                            // session-boundary requirement from the project notes).
                            let target_id = session_target_id(sessions, session_id)
                                .ok_or_else(|| "session page target is not resolved".to_string())?;
                            cdp::set_file_input_files(port, &target_id, &upload_paths)
                        }) {
                        Ok(()) => {
                            eprintln!(
                                "{}",
                                upload_file_fallback_log(request_id, session_id, page_id)
                            );
                            end_upload_file_log(&mut upload_log, UploadFileOutcome::FallbackOk);
                            lines
                                .last()
                                .map(|line| upload_file_fallback_response(line))
                                .unwrap_or_default()
                        }
                        Err(error) => {
                            eprintln!(
                                "{}",
                                upload_file_fallback_failed_log(
                                    request_id, session_id, page_id, &error
                                )
                            );
                            end_upload_file_log(&mut upload_log, UploadFileOutcome::FallbackFailed);
                            lines
                        }
                    }
                } else if needs_fallback {
                    let mut hinted = lines;
                    if let Some(last) = hinted.last_mut() {
                        *last = upload_file_error_with_hint(last);
                    }
                    end_upload_file_log(&mut upload_log, UploadFileOutcome::Error);
                    hinted
                } else {
                    let outcome = if lines.last().is_some_and(|line| response_is_error(line)) {
                        UploadFileOutcome::Error
                    } else {
                        UploadFileOutcome::Ok
                    };
                    end_upload_file_log(&mut upload_log, outcome);
                    lines
                }
            } else {
                lines
            };
            if let Some(url) = navigated_url {
                let errored = lines.last().is_some_and(|last| response_is_error(last));
                if !errored {
                    record_session_page(
                        sessions,
                        session_id,
                        page_id,
                        session_page_created_by_daemon(sessions, session_id),
                        Some(url),
                    )?;
                }
            }
            if produces_snapshot {
                rewrite_uid_responses(lines, sessions, session_id, page_id)
            } else {
                Ok(lines)
            }
        }
        _ => forward_line(mcp, &raw, timeout),
    }
}

pub(super) fn mark_page_ids_listed(
    sessions: &SharedSessions,
    session_id: Option<&str>,
    lines: &[String],
) {
    let Some(session_id) = session_id else {
        return;
    };
    if lines.last().is_some_and(|last| !response_is_error(last)) {
        if let Ok(mut registry) = sessions.0.lock() {
            registry.page_ids_listed(session_id);
        }
    }
}

/// The tool error for a page id that a replaced MCP process handed out, if this is one.
pub(super) fn stale_page_id_response(
    sessions: &SharedSessions,
    session_id: Option<&str>,
    value: &serde_json::Value,
) -> Option<Vec<String>> {
    let message = sessions.0.lock().ok()?.check_page_ids(session_id?).err()?;
    let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
    Some(native_tool_response(id, message, true))
}

pub(super) fn annotate_session_page(mut lines: Vec<String>, page_id: Option<u64>) -> Vec<String> {
    if let (Some(last), Some(page_id)) = (lines.last_mut(), page_id) {
        *last = rewrite_selected_page(last, page_id);
    }
    lines
}

#[allow(clippy::too_many_arguments)]
pub(super) fn route_new_page(
    mcp: &McpConnection,
    profile: &Profile,
    sessions: &SharedSessions,
    session_id: Option<&str>,
    value: serde_json::Value,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let mut forwarded = value;
    let url = forwarded
        .get("params")
        .and_then(|params| params.get("arguments"))
        .and_then(|arguments| arguments.get("url"))
        .and_then(|url| url.as_str())
        .map(|url| url.to_string());
    if let Some(arguments) = forwarded
        .get_mut("params")
        .and_then(|params| params.as_object_mut())
        .map(|params| {
            params
                .entry("arguments")
                .or_insert_with(|| serde_json::json!({}))
        })
        .and_then(|arguments| arguments.as_object_mut())
    {
        arguments
            .entry("background".to_string())
            .or_insert_with(|| serde_json::json!(true));
    }
    let port = current_port(profile);
    let _tabs = tab_changes();
    let before = port
        .and_then(|port| cdp::page_target_ids(port).ok())
        .unwrap_or_default();
    let lines = forward_line(mcp, &forwarded.to_string(), timeout)?;
    mark_page_ids_listed(sessions, session_id, &lines);
    if let (Some(session_id), Some(last)) = (session_id, lines.last()) {
        if !response_is_error(last) {
            if let Ok(response) = serde_json::from_str::<serde_json::Value>(last) {
                if let Some(page_id) = selected_page_id(&response) {
                    record_session_page(sessions, session_id, page_id, true, url.clone())?;
                    if let Some(port) = port {
                        let target_id = added_target_id(port, &before)
                            .or_else(|| pin_page_target(mcp, port, page_id, url.as_deref()).ok());
                        if let Some(target_id) = target_id {
                            set_session_target_id(sessions, session_id, Some(target_id.clone()));
                            attach_dialog_watcher(sessions, session_id, port, &target_id);
                        }
                    }
                }
            }
        }
    }
    Ok(lines)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn route_select_page(
    mcp: &McpConnection,
    profile: &Profile,
    sessions: &SharedSessions,
    session_id: Option<&str>,
    value: &serde_json::Value,
    line: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let requested = value
        .get("params")
        .and_then(|params| params.get("arguments"))
        .and_then(|arguments| arguments.get("pageId"))
        .and_then(|page_id| page_id.as_u64());
    if let Some(refused) = stale_page_id_response(sessions, session_id, value) {
        return Ok(refused);
    }
    let _tabs = tab_changes();
    let lines = forward_line(mcp, line, timeout)?;
    if let (Some(session_id), Some(page_id)) = (session_id, requested) {
        let errored = lines.last().is_none_or(|last| response_is_error(last));
        if !errored {
            let response = lines
                .last()
                .and_then(|last| serde_json::from_str::<serde_json::Value>(last).ok());
            let url = response
                .as_ref()
                .map(response_page_entries)
                .and_then(|entries| {
                    entries
                        .into_iter()
                        .find(|entry| entry.id == page_id)
                        .map(|entry| entry.url)
                })
                .filter(|url| !url.is_empty());
            record_session_page(sessions, session_id, page_id, false, url)?;
            if let Err(error) = ensure_session_target(mcp, profile, sessions, session_id) {
                eprintln!(
                    "warning: failed to resolve session target after select_page session={session_id} page={page_id}: {}",
                    log_escape(&error)
                );
            }
        }
    }
    Ok(lines)
}

pub(super) fn route_close_page(
    mcp: &McpConnection,
    sessions: &SharedSessions,
    session_id: Option<&str>,
    value: &serde_json::Value,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let mut forwarded = value.clone();
    let requested = forwarded
        .get("params")
        .and_then(|params| params.get("arguments"))
        .and_then(|arguments| arguments.get("pageId"))
        .and_then(|page_id| page_id.as_u64());
    if requested.is_some() {
        if let Some(refused) = stale_page_id_response(sessions, session_id, value) {
            return Ok(refused);
        }
    }
    let page_id = match (session_id, requested) {
        (_, Some(page_id)) => Some(page_id),
        (Some(session_id), None) => {
            let page_id = ensure_session_page(mcp, sessions, session_id, None)?;
            inject_page_id(&mut forwarded, page_id);
            Some(page_id)
        }
        _ => None,
    };
    let _tabs = tab_changes();
    if let Some(page_id) = page_id {
        let checked = sessions
            .0
            .lock()
            .map_err(|_| "session registry poisoned".to_string())?
            .check_page_closable(session_id, page_id);
        if let Err(message) = checked {
            let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
            return Ok(native_tool_response(id, message, true));
        }
    }
    let lines = forward_line(mcp, &forwarded.to_string(), timeout)?;
    if let (Some(session_id), Some(page_id)) = (session_id, page_id) {
        if session_page(sessions, session_id) == Some(page_id) {
            let (lock, _) = &**sessions;
            if let Ok(mut registry) = lock.lock() {
                registry.clear_page(session_id);
            }
        }
    }
    Ok(lines)
}
