//! The connection loop of one daemon client.

use super::*;
use crate::config::Profile;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

pub(crate) struct BoundSessionGuard<'a> {
    sessions: &'a SharedSessions,
    id: Option<String>,
    bound_at: Instant,
}

impl<'a> BoundSessionGuard<'a> {
    fn new(sessions: &'a SharedSessions) -> Self {
        Self {
            sessions,
            id: None,
            bound_at: Instant::now(),
        }
    }

    pub(super) fn mark_bound(&mut self, id: String) {
        self.id = Some(id);
        self.bound_at = Instant::now();
    }
}

impl Drop for BoundSessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            eprintln!(
                "bind session={id} held_ms={}",
                self.bound_at.elapsed().as_millis()
            );
            let (lock, cvar) = &**self.sessions;
            if let Ok(mut registry) = lock.lock() {
                registry.unbind(&id);
                cvar.notify_all();
            }
        }
    }
}

/// Where a forwarded request's response arrives, and how its thread learns the client is gone.
pub(crate) struct ForwardResponse {
    pub(crate) lines: mpsc::Receiver<Result<Vec<String>, String>>,
    pub(crate) client_gone: Arc<AtomicBool>,
    pub(crate) disconnect_grace: Duration,
}

pub(crate) fn wait_forward_response(
    stream: &UnixStream,
    response: ForwardResponse,
) -> Result<Vec<String>, DaemonError> {
    loop {
        match response.lines.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => return result.map_err(DaemonError::Fatal),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if client_disconnected(stream)? {
                    // The request keeps running in MCP. Keep the session bound until it ends or
                    // exceeds the bounded grace timeout, so no other binder works on the same
                    // session meanwhile without leaking BoundSessionGuard forever.
                    response.client_gone.store(true, Ordering::SeqCst);
                    if response
                        .lines
                        .recv_timeout(response.disconnect_grace)
                        .is_err()
                    {
                        eprintln!(
                            "warning: releasing bound session after disconnected forward exceeded {}ms",
                            response.disconnect_grace.as_millis()
                        );
                    }
                    return Err(DaemonError::Client(
                        "daemon client disconnected during MCP forward".to_string(),
                    ));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(DaemonError::Fatal(
                    "failed to receive MCP response: channel disconnected".to_string(),
                ));
            }
        }
    }
}

pub(crate) const MAX_DAEMON_CLIENT_LINE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_MCP_LINE_BYTES: usize = 128 * 1024 * 1024;

pub(crate) fn read_bounded_line<R: BufRead + ?Sized>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
    what: &str,
) -> std::io::Result<usize> {
    let limit = (max_bytes as u64).saturating_add(1);
    let bytes = std::io::Read::take(&mut *reader, limit).read_line(out)?;
    if bytes > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{what} exceeds maximum line length of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

pub(crate) fn handle_daemon_client(
    mut stream: UnixStream,
    router: RouterHandle,
    sessions: &SharedSessions,
    profile: &Profile,
) -> Result<bool, DaemonError> {
    verify_peer_uid(&stream)?;
    let mut client_reader = BufReader::new(stream.try_clone().map_err(|error| {
        DaemonError::Client(format!("failed to clone daemon client stream: {error}"))
    })?);
    let mut line = String::new();
    let mut bound = BoundSessionGuard::new(sessions);

    loop {
        line.clear();
        let bytes = read_bounded_line(
            &mut client_reader,
            &mut line,
            MAX_DAEMON_CLIENT_LINE_BYTES,
            "daemon client request",
        )
        .map_err(|error| {
            DaemonError::Client(format!("failed to read daemon client request: {error}"))
        })?;
        if bytes == 0 {
            return Ok(false);
        }

        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }

        if let Some(command) = line.strip_prefix("__chrome_devtools_daemon__:") {
            let started_at = Instant::now();
            let name = control_label(command);
            let outcome = handle_control_command(
                &mut stream,
                &router,
                sessions,
                &mut bound,
                command,
                profile,
            );
            router.record_control_latency(&name, started_at.elapsed());
            match outcome? {
                ControlOutcome::Continue => continue,
                ControlOutcome::CloseConnection => return Ok(false),
                ControlOutcome::StopDaemon => return Ok(true),
            }
        }

        let request = IncomingRequest::parse(line);

        if request.has_method("initialize") {
            if let Some(id) = request.id() {
                let response = daemon_initialize_response(id);
                stream
                    .write_all(response.as_bytes())
                    .and_then(|_| stream.write_all(b"\n"))
                    .and_then(|_| stream.flush())
                    .map_err(|error| {
                        DaemonError::Client(format!(
                            "failed to write daemon initialize response: {error}"
                        ))
                    })?;
            }
            continue;
        }
        if request.has_method("notifications/initialized") {
            continue;
        }

        // A disabled tool is refused before anything else, so it never reaches MCP or the
        // daemon-native path, whichever session (if any) the client has bound.
        if request.has_method("tools/call") {
            if let Some(value) = request.value() {
                if let Some(lines) = disabled_tool_response_for_value(profile, value) {
                    drop(upload_file_log_for_value(Some(value), bound.id.as_deref()));
                    for response_line in lines {
                        stream
                            .write_all(response_line.as_bytes())
                            .and_then(|_| stream.write_all(b"\n"))
                            .and_then(|_| stream.flush())
                            .map_err(|error| {
                                DaemonError::Client(format!(
                                    "failed to write daemon client response: {error}"
                                ))
                            })?;
                    }
                    continue;
                }
            }
        }
        if bound.id.is_none() && !request.has_method("tools/list") {
            // An upload_file refused here still gets its start and end lines.
            drop(upload_file_log_for_value(request.value(), None));
            if let Some(id) = request.id() {
                let response =
                    jsonrpc_error_response(id, -32000, "session bind required for MCP forwarding");
                stream
                    .write_all(response.as_bytes())
                    .and_then(|_| stream.write_all(b"\n"))
                    .and_then(|_| stream.flush())
                    .map_err(|error| {
                        DaemonError::Client(format!(
                            "failed to write daemon client response: {error}"
                        ))
                    })?;
            }
            continue;
        }
        // Daemon-native tools bypass MCP and run CDP directly on the connection thread, so they run
        // concurrently even while a heavy tool is blocking MCP's serial queue.
        if let Some(lines) = request
            .value()
            .and_then(|value| try_native_tool_value(profile, sessions, bound.id.as_deref(), value))
        {
            for response_line in lines {
                stream
                    .write_all(response_line.as_bytes())
                    .and_then(|_| stream.write_all(b"\n"))
                    .and_then(|_| stream.flush())
                    .map_err(|error| {
                        DaemonError::Client(format!(
                            "failed to write daemon client response: {error}"
                        ))
                    })?;
            }
            if let Some(id) = bound.id.as_ref() {
                let (lock, _) = &**sessions;
                if let Ok(mut registry) = lock.lock() {
                    registry.touch(id);
                }
            }
            continue;
        }

        let upload_value = request.value().cloned();
        let response = match router.enqueue_forward(bound.id.as_deref(), request) {
            Ok(response) => response,
            Err(error) => {
                // The router is gone; an upload_file that never reaches it still gets its lines.
                drop(upload_file_log_for_value(
                    upload_value.as_ref(),
                    bound.id.as_deref(),
                ));
                return Err(error);
            }
        };
        for response_line in wait_forward_response(&stream, response)? {
            stream
                .write_all(response_line.as_bytes())
                .and_then(|_| stream.write_all(b"\n"))
                .and_then(|_| stream.flush())
                .map_err(|error| {
                    DaemonError::Client(format!("failed to write daemon client response: {error}"))
                })?;
            if let Some(id) = bound.id.as_ref() {
                let (lock, _) = &**sessions;
                if let Ok(mut registry) = lock.lock() {
                    registry.touch(id);
                }
            }
        }
    }
}
