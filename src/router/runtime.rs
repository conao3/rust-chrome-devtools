//! The MCP process, its self-healing and the threads that run requests on it.

use super::*;
use crate::config::Profile;
use crate::daemon::daemon_mcp_command;
use crate::daemon::ensure_chrome;
use crate::daemon::initialize_daemon_mcp;
use crate::daemon::is_devtools_ready;
use crate::daemon::record_daemon_recycle;
use crate::daemon::record_daemon_respawn;
use crate::daemon::terminate_child;
use crate::error::Error;
use crate::mcp;
use crate::mcp::McpConnection;
use std::env;
use std::io::BufReader;
use std::process::Child;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(crate) struct McpRuntime {
    child: Child,
    connection: Arc<McpConnection>,
    port: u16,
}

#[cfg(test)]
impl McpRuntime {
    pub(crate) fn for_test(child: Child, connection: Arc<McpConnection>, port: u16) -> Self {
        Self {
            child,
            connection,
            port,
        }
    }
}

pub(crate) fn start_mcp_runtime(
    profile: &Profile,
    generation: u64,
) -> crate::error::Result<McpRuntime> {
    let port = ensure_chrome(profile)?;
    let mut command = daemon_mcp_command(profile)?;
    eprintln!(
        "chrome-devtools {} daemon starting MCP: {:?}",
        env!("CARGO_PKG_VERSION"),
        command
    );
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| Error::Other(format!("failed to run chrome-devtools-mcp: {error}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::Other("failed to open chrome-devtools-mcp stdin".to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Other("failed to open chrome-devtools-mcp stdout".to_string()))?;
    let mut reader = BufReader::new(stdout);
    initialize_daemon_mcp(&mut stdin, &mut reader)?;
    Ok(McpRuntime {
        child,
        connection: McpConnection::start_with_timeouts(
            Box::new(stdin),
            Box::new(reader),
            generation,
            mcp_gate_timeout(),
            mcp_abandoned_timeout(),
        ),
        port,
    })
}

impl Drop for McpRuntime {
    fn drop(&mut self) {
        terminate_child(&mut self.child);
    }
}

/// State the connection threads share: the MCP process, which a respawn replaces, and the counters
/// that `status` reports.
pub(crate) struct RouterShared {
    profile: Profile,
    sessions: SharedSessions,
    runtime: Mutex<McpRuntime>,
    in_flight: Arc<AtomicUsize>,
    diagnostics: Mutex<Diagnostics>,
    upload_file_cdp_fallback: bool,
}

impl RouterShared {
    /// Returns the live MCP connection and Chrome port, restarting Chrome and MCP first when
    /// either is gone.
    fn connection(&self) -> Result<(Arc<McpConnection>, u16), String> {
        let (candidate, port, generation) = {
            let mut runtime = self
                .runtime
                .lock()
                .map_err(|_| "MCP runtime lock poisoned".to_string())?;
            let child_exited = runtime
                .child
                .try_wait()
                .map_err(|error| format!("failed to poll chrome-devtools-mcp: {error}"))?
                .is_some();
            if child_exited || runtime.connection.is_closed() {
                let reason = if runtime.connection.is_stalled() {
                    "mcp queue stalled"
                } else {
                    "mcp exited"
                };
                self.respawn(&mut runtime, reason)?;
                return Ok((Arc::clone(&runtime.connection), runtime.port));
            }
            (
                Arc::clone(&runtime.connection),
                runtime.port,
                runtime.connection.generation(),
            )
        };
        if is_devtools_ready(port) {
            return Ok((candidate, port));
        }
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| "MCP runtime lock poisoned".to_string())?;
        if runtime.connection.generation() == generation {
            self.respawn(&mut runtime, "devtools unreachable")?;
        }
        Ok((Arc::clone(&runtime.connection), runtime.port))
    }

    /// Restarts MCP unless another thread already replaced the connection of `generation`.
    fn respawn_generation(&self, generation: u64, reason: &str) {
        let Ok(mut runtime) = self.runtime.lock() else {
            return;
        };
        if runtime.connection.generation() != generation {
            return;
        }
        if let Err(error) = self.respawn(&mut runtime, reason) {
            eprintln!("warning: failed to respawn MCP ({reason}): {error}");
        }
    }

    fn respawn(&self, runtime: &mut McpRuntime, reason: &str) -> Result<(), String> {
        let pages = daemon_page_cleanups(&self.sessions);
        let generation = runtime.connection.generation() + 1;
        terminate_child(&mut runtime.child);
        ensure_chrome(&self.profile)?;
        *runtime = start_mcp_runtime(&self.profile, generation)?;
        if let Err(error) = close_respawned_daemon_pages(&runtime.connection, pages) {
            eprintln!("warning: failed to clean daemon-created pages after MCP respawn: {error}");
        }
        clear_sessions(&self.sessions, reason);
        record_daemon_respawn(&self.profile, reason);
        Ok(())
    }

    /// Replaces an MCP process that grew to `limit_mb` while nothing depends on it: no request is
    /// running and no session owns a tab. Sessions without a tab stay, but must list pages again
    /// before they name one, because the new process numbers pages anew. Requests count as in flight before they take the runtime
    /// lock, so one that arrives during the replacement waits for it and uses the new process.
    fn recycle_grown_mcp(&self, limit_mb: u64) -> Result<(), String> {
        if limit_mb == 0 {
            return Ok(());
        }
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| "MCP runtime lock poisoned".to_string())?;
        let Some(size_mb) = process_memory_mb(runtime.child.id()).filter(|size| *size >= limit_mb)
        else {
            return Ok(());
        };
        if self.in_flight.load(Ordering::SeqCst) > 0 || !is_devtools_ready(runtime.port) {
            return Ok(());
        }
        {
            let mut registry = self
                .sessions
                .0
                .lock()
                .map_err(|_| "session registry poisoned".to_string())?;
            if registry
                .sessions
                .values()
                .any(|session| session.page_id.is_some())
            {
                return Ok(());
            }
            // Expire the ids before the replacement starts: `session_attach` does not wait for the
            // runtime lock.
            registry.expire_page_ids();
        }
        let generation = runtime.connection.generation() + 1;
        *runtime = start_mcp_runtime(&self.profile, generation)?;
        let reason = format!("mcp memory size {size_mb} MiB reached {limit_mb} MiB");
        eprintln!("mcp_recycled {reason}");
        record_daemon_recycle(&self.profile, &reason);
        Ok(())
    }

    /// `client_gone` turns true when the client disconnects while the request runs.
    fn forward(
        &self,
        session_id: Option<&str>,
        request: IncomingRequest,
        client_gone: &AtomicBool,
    ) -> Vec<String> {
        let id = request.id();
        let (mcp, _) = match self.connection() {
            Ok(connection) => connection,
            Err(error) => {
                eprintln!("warning: failed to self-heal MCP runtime: {error}");
                return error_response_for_id(id, &error);
            }
        };
        match route_request(
            &mcp,
            &self.profile,
            &self.sessions,
            session_id,
            request,
            self.upload_file_cdp_fallback,
        ) {
            Ok(lines) => lines,
            Err(message)
                if mcp.is_stalled()
                    || message.contains(mcp::GATE_TIMEOUT_MESSAGE)
                    || message.contains(mcp::STALLED_MESSAGE) =>
            {
                eprintln!("warning: MCP queue stalled ({message}); respawning runtime");
                self.respawn_generation(mcp.generation(), "mcp queue stalled");
                error_response_for_id(id, &message)
            }
            Err(message) if message == mcp::TIMEOUT_MESSAGE => {
                // A request that outlived its timeout may be a slow tool or a hung MCP. A quick
                // tools/list tells them apart; only a hung MCP is restarted. A request whose client
                // is gone is not worth a restart.
                if client_gone.load(Ordering::SeqCst) {
                    eprintln!("warning: skipped MCP timeout probe because client disconnected");
                } else if let Err(error) = mcp.call(
                    serde_json::json!({ "method": "tools/list", "params": {} }),
                    mcp_probe_timeout(),
                ) {
                    eprintln!("warning: MCP probe failed after request timeout: {error}");
                    self.respawn_generation(
                        mcp.generation(),
                        "mcp probe failed after request timeout",
                    );
                }
                error_response_for_id(
                    id,
                    &format!(
                        "{message}; the tool may still have completed in the background (e.g. screenshot files may still be written); its late result is discarded"
                    ),
                )
            }
            Err(message) => error_response_for_id(id, &message),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RouterHandle {
    shared: Arc<RouterShared>,
}

impl RouterHandle {
    pub(crate) fn start(profile: Profile, runtime: McpRuntime, sessions: SharedSessions) -> Self {
        Self {
            shared: Arc::new(RouterShared {
                profile,
                sessions,
                runtime: Mutex::new(runtime),
                in_flight: Arc::new(AtomicUsize::new(0)),
                diagnostics: Mutex::new(Diagnostics::default()),
                upload_file_cdp_fallback: upload_file_cdp_fallback_enabled(),
            }),
        }
    }

    /// Runs the request on its own thread and returns where its response arrives, so the caller
    /// can watch its client while MCP works.
    pub(crate) fn enqueue_forward(
        &self,
        session_id: Option<&str>,
        request: IncomingRequest,
    ) -> Result<ForwardResponse, DaemonError> {
        let (response_tx, response_rx) = mpsc::channel();
        let client_gone = Arc::new(AtomicBool::new(false));
        let client_gone_for_thread = Arc::clone(&client_gone);
        let shared = Arc::clone(&self.shared);
        let disconnect_grace = request
            .timeout()
            .saturating_add(mcp_probe_timeout())
            .max(mcp_gate_timeout());
        let (method_label, tool_label) = request.label();
        let session_id = session_id.map(|id| id.to_string());
        let started_at = Instant::now();
        let (in_flight_guard, in_flight_at_start) = InFlightGuard::enter(&shared.in_flight);
        thread::Builder::new()
            .name("mcp-forward".to_string())
            .spawn(move || {
                let in_flight = in_flight_guard;
                let lines = shared.forward(session_id.as_deref(), request, &client_gone_for_thread);
                let _ = response_tx.send(Ok(lines));
                drop(in_flight);
                record_forward_diagnostic(
                    &shared.diagnostics,
                    session_id.as_deref(),
                    &method_label,
                    &tool_label,
                    started_at.elapsed(),
                    in_flight_at_start,
                );
            })
            .map_err(|error| {
                DaemonError::Fatal(format!("failed to start MCP request thread: {error}"))
            })?;
        Ok(ForwardResponse {
            lines: response_rx,
            client_gone,
            disconnect_grace,
        })
    }

    pub(crate) fn close_pages(&self, pages: Vec<PageCleanup>) -> Result<(), DaemonError> {
        if pages.is_empty() {
            return Ok(());
        }
        let response_rx = self.queue_close_pages(pages)?;
        wait_close_pages(response_rx)
    }

    pub(crate) fn queue_close_pages(
        &self,
        pages: Vec<PageCleanup>,
    ) -> Result<mpsc::Receiver<Result<(), String>>, DaemonError> {
        let (response_tx, response_rx) = mpsc::channel();
        // The turn is taken now, so tab operations requested after this returns run after the
        // cleanup and see the pages closed.
        let turn = take_tab_turn();
        let shared = Arc::clone(&self.shared);
        let (in_flight_guard, _) = InFlightGuard::enter(&shared.in_flight);
        thread::Builder::new()
            .name("mcp-close-pages".to_string())
            .spawn(move || {
                let _in_flight = in_flight_guard;
                let connection = shared.connection();
                let _turn = turn.wait();
                let result = connection.and_then(|(mcp, _)| close_daemon_pages(&mcp, pages));
                let _ = response_tx.send(result);
            })
            .map_err(|error| {
                DaemonError::Fatal(format!("failed to start MCP page cleanup thread: {error}"))
            })?;
        Ok(response_rx)
    }

    /// Restarts Chrome and the MCP process when Chrome is gone, and answers the Chrome port.
    pub(crate) fn ensure_ready(&self) -> Result<u16, String> {
        self.shared.connection().map(|(_, port)| port)
    }

    /// Called while the profile is quiet; see `RouterShared::recycle_grown_mcp`.
    pub(crate) fn recycle_grown_mcp(&self) {
        if let Err(error) = self.shared.recycle_grown_mcp(mcp_recycle_mb()) {
            eprintln!("warning: failed to recycle MCP: {error}");
        }
    }

    pub(crate) fn requests_in_flight(&self) -> usize {
        self.shared.in_flight.load(Ordering::SeqCst)
    }

    pub(crate) fn record_control_latency(&self, name: &str, elapsed: Duration) {
        let max_ms = self
            .shared
            .diagnostics
            .lock()
            .map(|mut diagnostics| diagnostics.record_control(elapsed, diagnostic_window()))
            .unwrap_or(0);
        if elapsed >= control_warn_latency() {
            eprintln!(
                "warning: slow control command={} elapsed_ms={} max_control_latency_ms={max_ms}",
                log_escape(name),
                elapsed.as_millis()
            );
        }
    }

    pub(crate) fn diagnostics_snapshot(&self) -> DiagnosticsSnapshot {
        self.shared
            .diagnostics
            .lock()
            .map(|mut diagnostics| diagnostics.snapshot(diagnostic_window()))
            .unwrap_or(DiagnosticsSnapshot {
                window_secs: diagnostic_window().as_secs(),
                max_control_latency_ms: 0,
                max_forward_latency_ms: 0,
            })
    }
}

/// Waits for a page cleanup. A failed cleanup (MCP or Chrome went away meanwhile) only leaves a tab
/// open, so it is logged rather than stopping the daemon.
pub(super) fn wait_close_pages(
    response_rx: mpsc::Receiver<Result<(), String>>,
) -> Result<(), DaemonError> {
    match response_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("warning: failed to close daemon-created pages: {error}"),
        Err(error) => eprintln!("warning: page cleanup ended without an answer: {error}"),
    }
    Ok(())
}
