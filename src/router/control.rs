//! The daemon control protocol.

use super::*;
use crate::config::Profile;
use crate::daemon::current_port;
use crate::daemon::is_devtools_ready;
use crate::tool_filter::DisabledTools;
use std::env;
use std::io::Write;
use std::os::unix::net::UnixStream;

pub(crate) enum ControlOutcome {
    Continue,
    CloseConnection,
    StopDaemon,
}

pub(super) fn control_label(command: &str) -> String {
    command.split_whitespace().next().unwrap_or("").to_string()
}

pub(crate) fn handle_control_command(
    stream: &mut UnixStream,
    router: &RouterHandle,
    sessions: &SharedSessions,
    bound: &mut BoundSessionGuard,
    command: &str,
    profile: &Profile,
) -> Result<ControlOutcome, DaemonError> {
    let (head, rest) = match command.split_once(' ') {
        Some((head, rest)) => (head, rest.trim()),
        None => (command, ""),
    };
    match head {
        "status" => {
            let disabled = DisabledTools::for_profile(profile);
            let snapshot = lock_sessions(sessions)?.list();
            let diagnostics = router.diagnostics_snapshot();
            let count = snapshot.len();
            let active = snapshot.iter().filter(|session| session.owned).count();
            let pages = snapshot
                .iter()
                .filter_map(|session| session.page_id.map(|page| page.to_string()))
                .collect::<Vec<_>>()
                .join(",");
            write_control_line(
                stream,
                &format!(
                    "daemon=ready version={} sessions={count} active_sessions={active} pages={pages} mcp_requests_in_flight={} max_control_latency_ms={} max_forward_latency_ms={} diagnostic_window_secs={} mcp_port={mcp_port} disabled_tools_source={} disabled_tools={}",
                    env!("CARGO_PKG_VERSION"),
                    router.requests_in_flight(),
                    diagnostics.max_control_latency_ms,
                    diagnostics.max_forward_latency_ms,
                    diagnostics.window_secs,
                    disabled.source.label(),
                    disabled.joined(),
                    mcp_port = current_port(profile).unwrap_or_default()
                ),
            )?;
            Ok(ControlOutcome::CloseConnection)
        }
        "stop" => {
            if rest != "force" {
                let count = lock_sessions(sessions)?.list().len();
                if count > 0 {
                    write_control_line(
                        stream,
                        &format_control_error_line(&format!(
                            "{count} active session(s); other agents may be using this daemon, pass --force to stop anyway"
                        )),
                    )?;
                    return Ok(ControlOutcome::CloseConnection);
                }
            }
            write_control_line(stream, "daemon=stopping")?;
            Ok(ControlOutcome::StopDaemon)
        }
        "session_create" => {
            // Chrome may be gone (e.g. the user closed its window). Restart it before minting the
            // session, so the respawn does not drop the new session on its first request.
            if !current_port(profile).is_some_and(is_devtools_ready) {
                if let Err(error) = router.ensure_ready() {
                    write_control_line(
                        stream,
                        &format_control_error_line(&format!("Chrome is unavailable: {error}")),
                    )?;
                    return Ok(ControlOutcome::CloseConnection);
                }
            }
            let state = lock_sessions(sessions)?.create();
            write_control_line(stream, &format_session_line(&state))?;
            Ok(ControlOutcome::CloseConnection)
        }
        "ensure_chrome" => {
            match router.ensure_ready() {
                Ok(port) => write_control_line(stream, &format!("chrome=ready port={port}"))?,
                Err(error) => write_control_line(stream, &format_control_error_line(&error))?,
            }
            Ok(ControlOutcome::CloseConnection)
        }
        "session_list" => {
            let snapshot = lock_sessions(sessions)?.list();
            for state in &snapshot {
                write_control_line(stream, &format_session_line(state))?;
            }
            Ok(ControlOutcome::CloseConnection)
        }
        "session_close" => {
            let id = parse_session_arg(rest).map_err(DaemonError::Client)?;
            let result = lock_sessions(sessions)?.close(&id);
            match result {
                Ok(cleanup) => {
                    let pending = cleanup
                        .map(|cleanup| router.queue_close_pages(vec![cleanup]))
                        .transpose()?;
                    write_control_line(stream, &format!("closed={id}"))?;
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    if let Some(pending) = pending {
                        wait_close_pages(pending)?;
                    }
                }
                Err(message) => write_control_line(stream, &format_control_error_line(&message))?,
            }
            Ok(ControlOutcome::CloseConnection)
        }
        "session_page" => {
            let id = parse_session_arg(rest).map_err(DaemonError::Client)?;
            let snapshot = lock_sessions(sessions)?;
            let page = snapshot
                .sessions
                .get(&id)
                .ok_or_else(|| DaemonError::Client(snapshot.unknown_session_message(&id)))?
                .page_id
                .map(|page_id| page_id.to_string())
                .unwrap_or_default();
            write_control_line(stream, &format!("session={id} page={page}"))?;
            Ok(ControlOutcome::CloseConnection)
        }
        "session_attach" => {
            let id = parse_session_arg(rest).map_err(DaemonError::Client)?;
            let page_id = parse_page_arg(rest).map_err(DaemonError::Client)?;
            let result = {
                let mut registry = lock_sessions(sessions)?;
                registry
                    .check_page_ids(&id)
                    .and_then(|()| registry.set_page(&id, page_id, false, None))
            };
            match result {
                Ok(()) => write_control_line(stream, &format!("session={id} page={page_id}"))?,
                Err(message) => write_control_line(stream, &format_control_error_line(&message))?,
            }
            Ok(ControlOutcome::CloseConnection)
        }
        "bind" => {
            let id = parse_session_arg(rest).map_err(DaemonError::Client)?;
            let result = bind_session_in_registry(sessions, &id, parse_pid_arg(rest));
            match result {
                Ok(()) => {
                    bound.mark_bound(id.clone());
                    write_control_line(stream, &format!("bound={id}"))?;
                    Ok(ControlOutcome::Continue)
                }
                Err(message) => {
                    write_control_line(stream, &format_control_error_line(&message))?;
                    Ok(ControlOutcome::CloseConnection)
                }
            }
        }
        other => {
            write_control_line(
                stream,
                &format_control_error_line(&format!("unknown command: {other}")),
            )?;
            Ok(ControlOutcome::CloseConnection)
        }
    }
}

pub(crate) fn lock_sessions<'a>(
    sessions: &'a SharedSessions,
) -> Result<std::sync::MutexGuard<'a, SessionRegistry>, DaemonError> {
    let (lock, _) = &**sessions;
    lock.lock()
        .map_err(|_| DaemonError::Fatal("session registry poisoned".to_string()))
}

pub(crate) fn bind_session_in_registry(
    sessions: &SharedSessions,
    id: &str,
    owner_pid: Option<u32>,
) -> Result<(), String> {
    let (lock, _) = &**sessions;
    let mut registry = lock
        .lock()
        .map_err(|_| "session registry poisoned".to_string())?;
    registry.bind(id, owner_pid)
}

pub(crate) fn write_control_line(stream: &mut UnixStream, body: &str) -> Result<(), DaemonError> {
    stream
        .write_all(body.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|error| DaemonError::Client(format!("failed to write daemon response: {error}")))
}

pub(crate) fn encode_control_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut buf = [0_u8; 4];
    for ch in value.chars() {
        if ch == '%' || ch == '=' || ch.is_whitespace() || ch.is_control() {
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn decode_control_field(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

pub(crate) fn encode_control_error(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut buf = [0_u8; 4];
    for ch in message.chars() {
        if ch == '%' || ch == '\n' || ch == '\r' || ch.is_control() {
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn format_control_error_line(message: &str) -> String {
    format!("error={}", encode_control_error(message))
}

pub(crate) fn decode_control_error(line: &str) -> Option<String> {
    let encoded = line.strip_prefix("error=")?;
    Some(decode_control_field(encoded))
}

pub(crate) fn format_session_line(state: &SessionState) -> String {
    let page = state
        .page_id
        .map(|page_id| page_id.to_string())
        .unwrap_or_default();
    let page_url = state
        .page_url
        .as_deref()
        .map(encode_control_field)
        .unwrap_or_default();
    let target_id = state
        .target_id
        .as_deref()
        .map(encode_control_field)
        .unwrap_or_default();
    format!(
        "session={} created={} last_used={} owned={} owner_pid={} page={} page_created_by_daemon={} page_url={} target_id={} snapshot_epoch={}",
        state.id,
        unix_secs(state.created_at),
        unix_secs(state.last_used_at),
        state.owned,
        state
            .owner_pid
            .map(|pid| pid.to_string())
            .unwrap_or_default(),
        page,
        state.page_created_by_daemon,
        page_url,
        target_id,
        state.snapshot_epoch
    )
}

pub(crate) fn validate_session_id(session_id: &str) -> Result<(), String> {
    if session_id.is_empty() {
        return Err("session id must not be empty".to_string());
    }
    if !session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(format!(
            "invalid session id {session_id:?}; expected ASCII letters, digits, or '-'"
        ));
    }
    Ok(())
}

pub(crate) fn parse_session_arg(args: &str) -> Result<String, String> {
    if args.chars().any(char::is_control) {
        return Err("session arguments must not contain control characters".to_string());
    }
    for part in args.split_whitespace() {
        if let Some(value) = part.strip_prefix("session=") {
            validate_session_id(value)?;
            return Ok(value.to_string());
        }
    }
    Err("missing session=<id> argument".to_string())
}

pub(crate) fn parse_pid_arg(args: &str) -> Option<u32> {
    args.split_whitespace()
        .find_map(|part| part.strip_prefix("pid="))
        .and_then(|value| value.parse::<u32>().ok())
}

pub(crate) fn parse_page_arg(args: &str) -> Result<u64, String> {
    for part in args.split_whitespace() {
        if let Some(value) = part.strip_prefix("page=") {
            return value
                .parse::<u64>()
                .map_err(|_| "page id must be an integer".to_string());
        }
    }
    Err("missing page=<id> argument".to_string())
}
