use crate::cdp;
use crate::config::Profile;
use crate::daemon::{
    current_port, daemon_mcp_command, ensure_chrome, initialize_daemon_mcp, is_devtools_ready,
    record_daemon_recycle, record_daemon_respawn, terminate_child,
};
use crate::mcp::{self, McpConnection};
use crate::tool_filter::{
    DisabledTools, INTERNAL_TOOLS, called_tool, internal_call_error, tool_names,
};
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::Child;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

#[cfg(target_os = "macos")]
type Nfds = std::ffi::c_uint;
#[cfg(not(target_os = "macos"))]
type Nfds = std::ffi::c_ulong;

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: Nfds, timeout: std::ffi::c_int) -> std::ffi::c_int;
    #[cfg(unix)]
    fn geteuid() -> u32;
    #[cfg(target_os = "linux")]
    fn getsockopt(
        sockfd: std::ffi::c_int,
        level: std::ffi::c_int,
        optname: std::ffi::c_int,
        optval: *mut std::ffi::c_void,
        optlen: *mut u32,
    ) -> std::ffi::c_int;
    #[cfg(target_os = "macos")]
    fn getpeereid(sockfd: std::ffi::c_int, euid: *mut u32, egid: *mut u32) -> std::ffi::c_int;
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct LinuxUcred {
    pid: i32,
    uid: u32,
    gid: u32,
}

const POLLERR: i16 = 0x08;
const POLLHUP: i16 = 0x10;
const POLLNVAL: i16 = 0x20;

pub(crate) const SESSION_IDLE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// A session that owns no tab costs nothing to keep, so it outlives `SESSION_IDLE_TTL`.
pub(crate) const PAGELESS_SESSION_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const REMOVED_SESSION_HISTORY: usize = 256;

pub(crate) const SESSION_REAPER_INTERVAL: Duration = Duration::from_secs(60);
/// Half of the default Node heap limit, so an MCP that keeps growing is replaced while the profile
/// is quiet instead of running out of heap during a request.
pub(crate) const MCP_RECYCLE_MB: u64 = 1024;

const STALE_PAGE_IDS_MESSAGE: &str = "page ids changed because the daemon replaced chrome-devtools-mcp to free its memory; run list_pages in this session and use the ids it returns";

pub(crate) const MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn mcp_request_timeout() -> Duration {
    env::var("CHROME_DEVTOOLS_MCP_REQUEST_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(MCP_REQUEST_TIMEOUT)
}

pub(crate) const MCP_HEAVY_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn mcp_heavy_request_timeout() -> Duration {
    env::var("CHROME_DEVTOOLS_MCP_HEAVY_REQUEST_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(MCP_HEAVY_REQUEST_TIMEOUT)
}

// Chrome's Accessibility.getFullAXTree is superlinear (~O(n^2)) in the number of DOM nodes and
// takes minutes on huge pages. Giving up on a timeout does not make MCP abort the work (it keeps
// holding its place in MCP's queues too), so waiting on a long deadline costs less for these tools.
pub(crate) fn is_heavy_mcp_tool(tool: &str) -> bool {
    matches!(
        tool,
        "take_snapshot"
            | "take_screenshot"
            | "performance_start_trace"
            | "performance_stop_trace"
            | "performance_analyze_insight"
    )
}

#[cfg(test)]
pub(crate) fn request_timeout_for_line(line: &str) -> Duration {
    IncomingRequest::parse(line).timeout()
}

pub(crate) const MCP_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn mcp_probe_timeout() -> Duration {
    env::var("CHROME_DEVTOOLS_MCP_PROBE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(MCP_PROBE_TIMEOUT)
}

pub(crate) fn mcp_gate_timeout() -> Duration {
    env::var("CHROME_DEVTOOLS_MCP_GATE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| {
            mcp_heavy_request_timeout()
                .max(mcp_request_timeout())
                .saturating_add(mcp_probe_timeout())
        })
}

pub(crate) fn mcp_abandoned_timeout() -> Duration {
    env::var("CHROME_DEVTOOLS_MCP_ABANDONED_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| {
            mcp_heavy_request_timeout()
                .max(mcp_request_timeout())
                .saturating_mul(2)
                .max(mcp_probe_timeout())
        })
}

pub(crate) const DIAGNOSTIC_WINDOW: Duration = Duration::from_secs(10 * 60);

pub(crate) fn diagnostic_window() -> Duration {
    env::var("CHROME_DEVTOOLS_DIAGNOSTIC_WINDOW_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DIAGNOSTIC_WINDOW)
}

pub(crate) const CONTROL_WARN_LATENCY: Duration = Duration::from_secs(1);

pub(crate) fn control_warn_latency() -> Duration {
    env::var("CHROME_DEVTOOLS_CONTROL_WARN_LATENCY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(CONTROL_WARN_LATENCY)
}

pub(crate) const FORWARD_WARN_LATENCY: Duration = Duration::from_secs(30);

pub(crate) fn forward_warn_latency() -> Duration {
    env::var("CHROME_DEVTOOLS_FORWARD_WARN_LATENCY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(FORWARD_WARN_LATENCY)
}

pub(crate) fn session_idle_ttl() -> Duration {
    env::var("CHROME_DEVTOOLS_SESSION_IDLE_TTL_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(SESSION_IDLE_TTL)
}

pub(crate) fn session_reaper_interval() -> Duration {
    env::var("CHROME_DEVTOOLS_SESSION_REAPER_INTERVAL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(SESSION_REAPER_INTERVAL)
}

/// The MCP memory size in MiB from which a quiet daemon replaces the process. 0 turns it off.
pub(crate) fn mcp_recycle_mb() -> u64 {
    env::var("CHROME_DEVTOOLS_MCP_RECYCLE_MB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(MCP_RECYCLE_MB)
}

/// Resident plus swapped memory in MiB. A leaked heap is rarely touched, so on a host with swap most
/// of it leaves the resident size while it still counts against the Node heap limit.
pub(crate) fn parse_memory_mb(status: &str) -> Option<u64> {
    let kib = |key: &str| {
        status.lines().find_map(|line| {
            line.strip_prefix(key)?
                .trim()
                .strip_suffix("kB")?
                .trim()
                .parse::<u64>()
                .ok()
        })
    };
    Some((kib("VmRSS:")? + kib("VmSwap:").unwrap_or(0)) / 1024)
}

/// The memory size of a process in MiB, or `None` where `/proc` does not exist.
fn process_memory_mb(pid: u32) -> Option<u64> {
    parse_memory_mb(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
}

pub(crate) fn upload_file_cdp_fallback_enabled() -> bool {
    env::var("CHROME_DEVTOOLS_UPLOAD_FILE_CDP_FALLBACK")
        .ok()
        .as_deref()
        == Some("1")
}

#[derive(Clone, Debug)]
pub(crate) struct PageCleanup {
    pub(crate) page_id: u64,
    pub(crate) page_url: Option<String>,
    pub(crate) target_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct UidBinding {
    pub(crate) page_id: u64,
    pub(crate) snapshot_epoch: u64,
    pub(crate) raw_uid: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionState {
    pub(crate) id: String,
    pub(crate) created_at: SystemTime,
    pub(crate) last_used_at: SystemTime,
    pub(crate) owned: bool,
    pub(crate) owner_pid: Option<u32>,
    pub(crate) owned_since: Option<SystemTime>,
    pub(crate) page_id: Option<u64>,
    pub(crate) page_created_by_daemon: bool,
    pub(crate) page_url: Option<String>,
    /// The CDP target id. It stays the same for the lifetime of the tab, so daemon-native tools
    /// pick their connection target by this rather than by URL (URLs change on navigation and
    /// collide with other tabs).
    pub(crate) target_id: Option<String>,
    /// Persistent CDP connection attached to the tab that dismisses JavaScript dialogs. Dropping it
    /// stops it when the session goes away or the tab changes.
    pub(crate) dialog_watcher: Option<Arc<cdp::DialogWatcher>>,
    pub(crate) snapshot_epoch: u64,
    pub(crate) uid_bindings: HashMap<String, UidBinding>,
    /// MCP was replaced after this session last listed pages. The new process numbers pages anew,
    /// so a page id the client still holds may name another tab.
    pub(crate) page_ids_stale: bool,
}

/// What is left of a session after the daemon dropped it, so a later call with its id can say why
/// it is gone.
#[derive(Clone, Debug)]
pub(crate) struct RemovedSession {
    id: String,
    reason: String,
    removed_at: SystemTime,
    last_used_at: SystemTime,
}

pub(crate) struct SessionRegistry {
    pub(crate) sessions: HashMap<String, SessionState>,
    removed: VecDeque<RemovedSession>,
    started_at: SystemTime,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            removed: VecDeque::new(),
            started_at: SystemTime::now(),
        }
    }
}

fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 90 {
        format!("{secs}s")
    } else if secs < 90 * 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{:02}m", secs / 3600, secs % 3600 / 60)
    }
}

fn unknown_session_message(
    removed: &VecDeque<RemovedSession>,
    started_at: SystemTime,
    id: &str,
) -> String {
    let now = SystemTime::now();
    let ago = |time: SystemTime| format_elapsed(now.duration_since(time).unwrap_or_default());
    let Some(entry) = removed.iter().rev().find(|entry| entry.id == id) else {
        return format!(
            "unknown session: {id} (this daemon has no record of it; the daemon started {} ago, so the id comes from an earlier daemon or another profile)",
            ago(started_at)
        );
    };
    let cause = match entry.reason.as_str() {
        "idle_reap" => format!(
            "reaped after {} idle; idle sessions that own a tab are reaped after {} (CHROME_DEVTOOLS_SESSION_IDLE_TTL_SECS on the daemon)",
            format_elapsed(
                entry
                    .removed_at
                    .duration_since(entry.last_used_at)
                    .unwrap_or_default()
            ),
            format_elapsed(session_idle_ttl())
        ),
        "session_close" => "closed by session close-session".to_string(),
        reason => format!(
            "dropped when the daemon recovered from `{reason}`; every in-memory session is dropped on an MCP respawn"
        ),
    };
    format!(
        "unknown session: {id} (removed {} ago: {cause})",
        ago(entry.removed_at)
    )
}

impl SessionRegistry {
    pub(crate) fn unknown_session_message(&self, id: &str) -> String {
        unknown_session_message(&self.removed, self.started_at, id)
    }

    fn remember_removed(&mut self, reason: &str, session: &SessionState) {
        if self.removed.len() == REMOVED_SESSION_HISTORY {
            self.removed.pop_front();
        }
        self.removed.push_back(RemovedSession {
            id: session.id.clone(),
            reason: reason.to_string(),
            removed_at: SystemTime::now(),
            last_used_at: session.last_used_at,
        });
    }

    pub(crate) fn create(&mut self) -> SessionState {
        let now = SystemTime::now();
        let id = generate_session_id();
        let state = SessionState {
            id: id.clone(),
            created_at: now,
            last_used_at: now,
            owned: false,
            owner_pid: None,
            owned_since: None,
            page_id: None,
            page_created_by_daemon: false,
            page_url: None,
            target_id: None,
            dialog_watcher: None,
            snapshot_epoch: 0,
            uid_bindings: HashMap::new(),
            page_ids_stale: false,
        };
        self.sessions.insert(id.clone(), state.clone());
        state
    }

    pub(crate) fn list(&self) -> Vec<SessionState> {
        let mut sessions = self.sessions.values().cloned().collect::<Vec<_>>();
        sessions.sort_by_key(|session| session.created_at);
        sessions
    }

    pub(crate) fn close(&mut self, id: &str) -> Result<Option<PageCleanup>, String> {
        let Some(session) = self.sessions.get(id) else {
            return Err(self.unknown_session_message(id));
        };
        if session.owned {
            return Err(session_in_use_message(session));
        }
        let session = self
            .sessions
            .remove(id)
            .ok_or_else(|| unknown_session_message(&self.removed, self.started_at, id))?;
        log_session_removed("session_close", &session);
        self.remember_removed("session_close", &session);
        Ok(page_cleanup_for_session(session))
    }

    pub(crate) fn bind(&mut self, id: &str, owner_pid: Option<u32>) -> Result<(), String> {
        let session = self
            .sessions
            .get_mut(id)
            .ok_or_else(|| unknown_session_message(&self.removed, self.started_at, id))?;
        if session.owned {
            return Err(session_in_use_message(session));
        }
        let now = SystemTime::now();
        session.owned = true;
        session.owner_pid = owner_pid;
        session.owned_since = Some(now);
        session.last_used_at = now;
        Ok(())
    }

    pub(crate) fn unbind(&mut self, id: &str) {
        if let Some(session) = self.sessions.get_mut(id) {
            session.owned = false;
            session.owner_pid = None;
            session.owned_since = None;
            session.last_used_at = SystemTime::now();
        }
    }

    pub(crate) fn touch(&mut self, id: &str) {
        if let Some(session) = self.sessions.get_mut(id) {
            session.last_used_at = SystemTime::now();
        }
    }

    pub(crate) fn reap_expired(&mut self, ttl: Duration) -> Vec<PageCleanup> {
        let now = SystemTime::now();
        let mut cleanup = Vec::new();
        let mut reaped = Vec::new();
        self.sessions.retain(|_, session| {
            if session.owned {
                return true;
            }
            let limit = if session.page_id.is_some() {
                ttl
            } else {
                ttl.max(PAGELESS_SESSION_IDLE_TTL)
            };
            let keep = match now.duration_since(session.last_used_at) {
                Ok(elapsed) => elapsed < limit,
                Err(_) => true,
            };
            if !keep {
                log_session_removed("idle_reap", session);
                reaped.push(session.clone());
                if let Some(page) = page_cleanup_for_session(session.clone()) {
                    cleanup.push(page);
                }
            }
            keep
        });
        for session in &reaped {
            self.remember_removed("idle_reap", session);
        }
        cleanup
    }

    pub(crate) fn page_id(&self, id: &str) -> Option<u64> {
        self.sessions.get(id).and_then(|session| session.page_id)
    }

    pub(crate) fn set_page(
        &mut self,
        id: &str,
        page_id: u64,
        page_created_by_daemon: bool,
        page_url: Option<String>,
    ) -> Result<(), String> {
        let session = self
            .sessions
            .get_mut(id)
            .ok_or_else(|| unknown_session_message(&self.removed, self.started_at, id))?;
        if session.page_id != Some(page_id) {
            session.snapshot_epoch = session.snapshot_epoch.wrapping_add(1);
            session.uid_bindings.clear();
            // Moving to another page invalidates the target id. The next native call resolves it
            // again.
            session.target_id = None;
            session.dialog_watcher = None;
        }
        session.page_id = Some(page_id);
        session.page_created_by_daemon = page_created_by_daemon;
        session.page_url = page_url;
        session.last_used_at = SystemTime::now();
        Ok(())
    }

    pub(crate) fn set_target_id(&mut self, id: &str, target_id: Option<String>) {
        if let Some(session) = self.sessions.get_mut(id) {
            if session.target_id.as_deref() != target_id.as_deref() {
                session.dialog_watcher = None;
            }
            session.target_id = target_id;
        }
    }

    /// Gives the session a connection watching the tab. If one is already watching the same tab,
    /// keep it as is rather than reconnecting.
    pub(crate) fn set_dialog_watcher(&mut self, id: &str, watcher: Arc<cdp::DialogWatcher>) {
        if let Some(session) = self.sessions.get_mut(id) {
            session.dialog_watcher = Some(watcher);
        }
    }

    pub(crate) fn watches_dialogs(&self, id: &str, target_id: &str) -> bool {
        self.sessions
            .get(id)
            .and_then(|session| session.dialog_watcher.as_ref())
            .is_some_and(|watcher| watcher.target_id() == target_id)
    }

    pub(crate) fn clear_page(&mut self, id: &str) {
        if let Some(session) = self.sessions.get_mut(id) {
            session.page_id = None;
            session.page_created_by_daemon = false;
            session.page_url = None;
            session.target_id = None;
            session.dialog_watcher = None;
            session.snapshot_epoch = session.snapshot_epoch.wrapping_add(1);
            session.uid_bindings.clear();
            session.last_used_at = SystemTime::now();
        }
    }

    /// Marks the page ids every session has seen as belonging to a replaced MCP process.
    pub(crate) fn expire_page_ids(&mut self) {
        for session in self.sessions.values_mut() {
            session.page_ids_stale = true;
        }
    }

    pub(crate) fn page_ids_listed(&mut self, id: &str) {
        if let Some(session) = self.sessions.get_mut(id) {
            session.page_ids_stale = false;
        }
    }

    /// Refuses a page id chosen by the client until the session lists the pages of the new MCP.
    pub(crate) fn check_page_ids(&self, id: &str) -> Result<(), String> {
        if self
            .sessions
            .get(id)
            .is_some_and(|session| session.page_ids_stale)
        {
            return Err(STALE_PAGE_IDS_MESSAGE.to_string());
        }
        Ok(())
    }

    pub(crate) fn clear_sessions(&mut self, reason: &str) {
        let dropped = self
            .sessions
            .drain()
            .map(|(_, session)| session)
            .collect::<Vec<_>>();
        for session in &dropped {
            log_session_removed(reason, session);
            self.remember_removed(reason, session);
        }
    }

    pub(crate) fn record_snapshot_uids(
        &mut self,
        id: &str,
        page_id: u64,
        raw_uids: &[String],
    ) -> Result<HashMap<String, String>, String> {
        let session = self
            .sessions
            .get_mut(id)
            .ok_or_else(|| unknown_session_message(&self.removed, self.started_at, id))?;
        session.snapshot_epoch = session.snapshot_epoch.wrapping_add(1);
        session.uid_bindings.clear();
        let mut replacements = HashMap::new();
        for raw_uid in raw_uids {
            let token = format!(
                "u:{}:{}:{}",
                session_short_id(id),
                session.snapshot_epoch,
                raw_uid
            );
            replacements.insert(raw_uid.clone(), token.clone());
            session.uid_bindings.insert(
                token,
                UidBinding {
                    page_id,
                    snapshot_epoch: session.snapshot_epoch,
                    raw_uid: raw_uid.clone(),
                },
            );
        }
        session.last_used_at = SystemTime::now();
        Ok(replacements)
    }

    pub(crate) fn translate_uid_token(
        &self,
        id: &str,
        page_id: u64,
        token: &str,
    ) -> Result<String, String> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| unknown_session_message(&self.removed, self.started_at, id))?;
        let Some(rest) = token.strip_prefix("u:") else {
            return Err("session uid token is required".to_string());
        };
        let parts = rest.splitn(3, ':').collect::<Vec<_>>();
        if parts.len() != 3 {
            return Err("invalid session uid token".to_string());
        }
        if parts[0] != session_short_id(id) {
            return Err("uid token belongs to another session".to_string());
        }
        let epoch = parts[1]
            .parse::<u64>()
            .map_err(|_| "invalid session uid token epoch".to_string())?;
        if epoch != session.snapshot_epoch {
            return Err("stale uid token".to_string());
        }
        let binding = session
            .uid_bindings
            .get(token)
            .ok_or_else(|| "unknown uid token".to_string())?;
        if binding.page_id != page_id {
            return Err("uid token belongs to another page".to_string());
        }
        if binding.snapshot_epoch != session.snapshot_epoch {
            return Err("stale uid token".to_string());
        }
        Ok(binding.raw_uid.clone())
    }
}

fn session_in_use_message(session: &SessionState) -> String {
    let holder = session
        .owner_pid
        .map(|pid| format!("pid {pid}"))
        .unwrap_or_else(|| "an unknown client".to_string());
    let held = session
        .owned_since
        .and_then(|since| SystemTime::now().duration_since(since).ok())
        .map(|elapsed| format!(" for {}s", elapsed.as_secs()))
        .unwrap_or_default();
    // A client that died mid-request keeps the session bound until MCP answers that request, so
    // nothing else works on the tab meanwhile.
    let exited = if session
        .owner_pid
        .is_some_and(|pid| !crate::lock::process_exists(pid))
    {
        "; that client has exited and its last MCP request is still running"
    } else {
        ""
    };
    format!(
        "session in use: {} (held by {holder}{held}{exited})",
        session.id
    )
}

fn page_cleanup_for_session(session: SessionState) -> Option<PageCleanup> {
    if session.page_created_by_daemon {
        session.page_id.map(|page_id| PageCleanup {
            page_id,
            page_url: session.page_url,
            target_id: session.target_id,
        })
    } else {
        None
    }
}

fn log_session_removed(reason: &str, session: &SessionState) {
    eprintln!(
        "session_removed reason={reason} session={} owned={} page={} page_created_by_daemon={} last_used={}",
        session.id,
        session.owned,
        session
            .page_id
            .map(|page_id| page_id.to_string())
            .unwrap_or_default(),
        session.page_created_by_daemon,
        unix_secs(session.last_used_at)
    );
}

pub(crate) fn generate_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mix = nanos
        .wrapping_mul(0x9E3779B97F4A7C15)
        .wrapping_add(pid.wrapping_mul(0xBF58476D1CE4E5B9))
        .wrapping_add(counter.wrapping_mul(0x94D049BB133111EB));
    format!("sess-{mix:016x}")
}

pub(crate) fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub(crate) fn session_short_id(id: &str) -> &str {
    id.strip_prefix("sess-").unwrap_or(id)
}

#[derive(Debug)]
pub(crate) enum DaemonError {
    Client(String),
    Fatal(String),
}

pub(crate) type SharedSessions = Arc<(Mutex<SessionRegistry>, Condvar)>;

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

pub(crate) fn start_mcp_runtime(profile: &Profile, generation: u64) -> Result<McpRuntime, String> {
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
        .map_err(|error| format!("failed to run chrome-devtools-mcp: {error}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open chrome-devtools-mcp stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to open chrome-devtools-mcp stdout".to_string())?;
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

fn clear_sessions(sessions: &SharedSessions, reason: &str) {
    let (lock, cvar) = &**sessions;
    if let Ok(mut registry) = lock.lock() {
        registry.clear_sessions(reason);
        cvar.notify_all();
    }
}

fn daemon_page_cleanups(sessions: &SharedSessions) -> Vec<PageCleanup> {
    let (lock, _) = &**sessions;
    lock.lock()
        .map(|registry| {
            registry
                .list()
                .into_iter()
                .filter_map(page_cleanup_for_session)
                .collect()
        })
        .unwrap_or_default()
}

/// Tab creation through `new_page`, selection, listing and closing compare the tab list before and
/// after an MCP call, so they take turns, in the order they asked. A session tab opened over CDP
/// knows its target id and takes no turn; a diff that then finds two new tabs falls back to pinning. A turn can be taken without waiting
/// (`take_tab_turn`) and waited for later, which lets `close-session` keep its place ahead of the
/// tab operations requested after it answers. Wait for a turn only after the MCP connection was
/// taken from the runtime.
struct TabTurns {
    state: Mutex<(u64, u64)>,
    changed: Condvar,
}

static TAB_TURNS: TabTurns = TabTurns {
    state: Mutex::new((0, 0)),
    changed: Condvar::new(),
};

/// A place in the tab-operation order. Dropping it waits for its turn if it has not yet, then
/// passes the turn on.
struct TabTurn {
    ticket: u64,
    serving: bool,
}

fn take_tab_turn() -> TabTurn {
    let mut state = TAB_TURNS
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let ticket = state.0;
    state.0 += 1;
    TabTurn {
        ticket,
        serving: false,
    }
}

impl TabTurn {
    fn wait(mut self) -> Self {
        self.wait_in_place();
        self
    }

    fn wait_in_place(&mut self) {
        let mut state = TAB_TURNS
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.1 != self.ticket {
            state = TAB_TURNS
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        self.serving = true;
    }
}

impl Drop for TabTurn {
    fn drop(&mut self) {
        if !self.serving {
            self.wait_in_place();
        }
        let mut state = TAB_TURNS
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.1 += 1;
        TAB_TURNS.changed.notify_all();
    }
}

fn tab_changes() -> TabTurn {
    take_tab_turn().wait()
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

#[derive(Default)]
struct Diagnostics {
    control: VecDeque<(Instant, Duration)>,
    forward: VecDeque<(Instant, Duration)>,
}

#[derive(Clone, Copy)]
pub(crate) struct DiagnosticsSnapshot {
    pub(crate) window_secs: u64,
    pub(crate) max_control_latency_ms: u128,
    pub(crate) max_forward_latency_ms: u128,
}

impl Diagnostics {
    fn record_control(&mut self, elapsed: Duration, window: Duration) -> u128 {
        self.control.push_back((Instant::now(), elapsed));
        self.prune(window);
        self.max_control_latency_ms(window)
    }

    fn record_forward(&mut self, elapsed: Duration, window: Duration) -> u128 {
        self.forward.push_back((Instant::now(), elapsed));
        self.prune(window);
        self.max_forward_latency_ms(window)
    }

    fn snapshot(&mut self, window: Duration) -> DiagnosticsSnapshot {
        self.prune(window);
        DiagnosticsSnapshot {
            window_secs: window.as_secs(),
            max_control_latency_ms: self.max_control_latency_ms(window),
            max_forward_latency_ms: self.max_forward_latency_ms(window),
        }
    }

    fn prune(&mut self, window: Duration) {
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);
        while self
            .control
            .front()
            .map(|(recorded_at, _)| *recorded_at < cutoff)
            == Some(true)
        {
            self.control.pop_front();
        }
        while self
            .forward
            .front()
            .map(|(recorded_at, _)| *recorded_at < cutoff)
            == Some(true)
        {
            self.forward.pop_front();
        }
    }

    fn max_control_latency_ms(&self, window: Duration) -> u128 {
        Self::max_latency_ms(&self.control, window)
    }

    fn max_forward_latency_ms(&self, window: Duration) -> u128 {
        Self::max_latency_ms(&self.forward, window)
    }

    fn max_latency_ms(records: &VecDeque<(Instant, Duration)>, window: Duration) -> u128 {
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);
        records
            .iter()
            .filter(|(recorded_at, _)| *recorded_at >= cutoff)
            .map(|(_, elapsed)| elapsed.as_millis())
            .max()
            .unwrap_or(0)
    }
}

fn record_forward_diagnostic(
    diagnostics: &Mutex<Diagnostics>,
    session_id: Option<&str>,
    method: &str,
    tool: &str,
    total: Duration,
    in_flight_at_start: usize,
) {
    let max_ms = diagnostics
        .lock()
        .map(|mut diagnostics| diagnostics.record_forward(total, diagnostic_window()))
        .unwrap_or(0);
    if total >= forward_warn_latency() {
        eprintln!(
            "warning: slow forward method={} tool={} session={} total_ms={} in_flight_at_start={in_flight_at_start} max_forward_latency_ms={max_ms}",
            log_escape(method),
            log_escape(tool),
            session_id.unwrap_or(""),
            total.as_millis()
        );
    }
}

pub(crate) struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightGuard {
    pub(crate) fn enter(counter: &Arc<AtomicUsize>) -> (Self, usize) {
        let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
        (
            Self {
                counter: Arc::clone(counter),
            },
            count,
        )
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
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
fn wait_close_pages(response_rx: mpsc::Receiver<Result<(), String>>) -> Result<(), DaemonError> {
    match response_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("warning: failed to close daemon-created pages: {error}"),
        Err(error) => eprintln!("warning: page cleanup ended without an answer: {error}"),
    }
    Ok(())
}

/// Tools whose `pageId` argument names the page to act on, not the page to run on.
const PAGE_ID_ARGUMENT_TOOLS: &[&str] = &["close_page", "select_page"];

/// Whether a tool runs on the session's page. chrome-devtools-mcp started with `--pageIdRouting`
/// gives every tool that runs on a page a `pageId` argument, and the daemon fills it in.
fn runs_on_session_page(name: &str, takes_page_id: bool) -> bool {
    takes_page_id && !PAGE_ID_ARGUMENT_TOOLS.contains(&name)
}

fn page_scoped_tool(mcp: &McpConnection, name: &str) -> Result<bool, String> {
    Ok(mcp
        .tools(mcp_probe_timeout())
        .map_err(|error| format!("could not read the MCP tool list: {error}"))?
        .iter()
        .any(|tool| tool.name == name && runs_on_session_page(name, tool.takes_page_id)))
}

fn forward_line(mcp: &McpConnection, line: &str, timeout: Duration) -> Result<Vec<String>, String> {
    mcp.forward(line, timeout)
}

fn mcp_call(mcp: &McpConnection, request: serde_json::Value) -> Result<serde_json::Value, String> {
    mcp.call(request, mcp_request_timeout())
}

fn selected_page_id(response: &serde_json::Value) -> Option<u64> {
    let pages = response
        .get("result")?
        .get("structuredContent")?
        .get("pages")?
        .as_array()?;
    pages
        .iter()
        .find(|page| page.get("selected").and_then(|value| value.as_bool()) == Some(true))
        .and_then(|page| page.get("id"))
        .and_then(|id| id.as_u64())
}

fn response_page_ids(response: &serde_json::Value) -> Vec<u64> {
    response
        .get("result")
        .and_then(|result| result.get("structuredContent"))
        .and_then(|structured| structured.get("pages"))
        .and_then(|pages| pages.as_array())
        .map(|pages| {
            pages
                .iter()
                .filter_map(|page| page.get("id").and_then(|id| id.as_u64()))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
struct PageEntry {
    id: u64,
    url: String,
}

fn response_page_entries(response: &serde_json::Value) -> Vec<PageEntry> {
    response
        .get("result")
        .and_then(|result| result.get("structuredContent"))
        .and_then(|structured| structured.get("pages"))
        .and_then(|pages| pages.as_array())
        .map(|pages| {
            pages
                .iter()
                .filter_map(|page| {
                    Some(PageEntry {
                        id: page.get("id").and_then(|id| id.as_u64())?,
                        url: page
                            .get("url")
                            .and_then(|url| url.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn list_page_ids(mcp: &McpConnection) -> Result<Vec<u64>, String> {
    let response = mcp_call(
        mcp,
        serde_json::json!({
            "method": "tools/call",
            "params": {
                "name": "list_pages",
                "arguments": {}
            }
        }),
    )?;
    Ok(response_page_ids(&response))
}

fn try_close_mcp_page(mcp: &McpConnection, page_id: u64, timeout: Duration) -> Result<(), String> {
    let response = mcp.call(
        serde_json::json!({
            "method": "tools/call",
            "params": {
                "name": "close_page",
                "arguments": { "pageId": page_id }
            }
        }),
        timeout,
    )?;
    if response.get("error").is_some()
        || response
            .pointer("/result/isError")
            .and_then(|value| value.as_bool())
            == Some(true)
    {
        return Err(format!("close_page {page_id} failed: {response}"));
    }
    Ok(())
}

pub(crate) fn close_respawned_daemon_pages(
    mcp: &McpConnection,
    pages: Vec<PageCleanup>,
) -> Result<(), String> {
    if pages.is_empty() {
        return Ok(());
    }
    let timeout = mcp_probe_timeout();
    let response = mcp.call(
        serde_json::json!({
            "method": "tools/call",
            "params": {
                "name": "list_pages",
                "arguments": {}
            }
        }),
        timeout,
    )?;
    let entries = response_page_entries(&response);
    let mut open_count = entries.len();
    if open_count <= 1 {
        return Ok(());
    }
    let has_target_lookup = mcp
        .has_tool(mcp::PAGE_ID_FOR_TARGET, timeout)
        .unwrap_or(false);
    let mut closed_ids = HashSet::new();
    let mut errors = Vec::new();

    for page in &pages {
        if open_count <= 1 {
            break;
        }
        if has_target_lookup {
            if let Some(target_id) = page.target_id.as_deref() {
                match page_id_for_target(mcp, target_id) {
                    Ok(resolved_id) => {
                        if closed_ids.contains(&resolved_id) {
                            continue;
                        }
                        match try_close_mcp_page(mcp, resolved_id, timeout) {
                            Ok(()) => {
                                closed_ids.insert(resolved_id);
                                open_count -= 1;
                            }
                            Err(error) => {
                                eprintln!(
                                    "warning: failed to close respawned page {resolved_id} (target {target_id}): {}",
                                    log_escape(&error)
                                );
                                errors.push(error);
                            }
                        }
                    }
                    Err(PageLookup::NotYet(_)) => {}
                    Err(PageLookup::Failed(error)) => {
                        eprintln!(
                            "warning: failed to resolve respawned target {target_id}: {}",
                            log_escape(&error)
                        );
                        errors.push(error);
                    }
                }
                continue;
            }
        }

        let Some(url) = page
            .page_url
            .as_deref()
            .filter(|url| !url.is_empty() && *url != "about:blank")
        else {
            continue;
        };
        let candidate = entries
            .iter()
            .find(|entry| {
                !closed_ids.contains(&entry.id) && entry.id == page.page_id && entry.url == url
            })
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| !closed_ids.contains(&entry.id) && entry.url == url)
            });
        let Some(entry) = candidate else {
            continue;
        };
        match try_close_mcp_page(mcp, entry.id, timeout) {
            Ok(()) => {
                closed_ids.insert(entry.id);
                open_count -= 1;
            }
            Err(error) => {
                eprintln!(
                    "warning: failed to close respawned page {}: {}",
                    entry.id,
                    log_escape(&error)
                );
                errors.push(error);
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Closes the pages; the caller holds the tab lock.
fn close_daemon_pages(mcp: &McpConnection, pages: Vec<PageCleanup>) -> Result<(), String> {
    let mut errors = Vec::new();
    for page in pages {
        let current = match list_page_ids(mcp) {
            Ok(current) => current,
            Err(error) => {
                errors.push(error);
                break;
            }
        };
        if current.len() <= 1 || !current.contains(&page.page_id) {
            continue;
        }
        if let Err(error) = try_close_mcp_page(mcp, page.page_id, mcp_request_timeout()) {
            eprintln!(
                "warning: failed to close daemon page {}: {}",
                page.page_id,
                log_escape(&error)
            );
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn ensure_session_page(
    mcp: &McpConnection,
    sessions: &SharedSessions,
    session_id: &str,
    port: Option<u16>,
) -> Result<u64, String> {
    {
        let (lock, _) = &**sessions;
        let registry = lock
            .lock()
            .map_err(|_| "session registry poisoned".to_string())?;
        if !registry.sessions.contains_key(session_id) {
            return Err(registry.unknown_session_message(session_id));
        }
        if let Some(page_id) = registry.page_id(session_id) {
            return Ok(page_id);
        }
    }
    // A tab opened over CDP names its own target id, so it needs no tab-list diff and no tab turn.
    if let Some(port) = port {
        if let Some((page_id, target_id)) = open_session_tab(mcp, port) {
            {
                let (lock, _) = &**sessions;
                let mut registry = lock
                    .lock()
                    .map_err(|_| "session registry poisoned".to_string())?;
                registry.set_page(session_id, page_id, true, Some("about:blank".to_string()))?;
                registry.set_target_id(session_id, Some(target_id.clone()));
            }
            attach_dialog_watcher(sessions, session_id, port, &target_id);
            return Ok(page_id);
        }
    }
    let _tabs = tab_changes();
    // Diff the CDP targets before and after new_page to pin down the target id of the assigned tab.
    // Several about:blank tabs can coexist, so matching by URL cannot identify it.
    let before = port
        .and_then(|port| cdp::page_target_ids(port).ok())
        .unwrap_or_default();
    let response = mcp_call(
        mcp,
        serde_json::json!({
            "method": "tools/call",
            "params": {
                "name": "new_page",
                "arguments": { "url": "about:blank", "background": true }
            }
        }),
    )?;
    let page_id = selected_page_id(&response)
        .ok_or_else(|| "failed to determine the allocated page id".to_string())?;
    let target_id = port.and_then(|port| {
        added_target_id(port, &before)
            .or_else(|| pin_page_target(mcp, port, page_id, Some("about:blank")).ok())
    });
    {
        let (lock, _) = &**sessions;
        let mut registry = lock
            .lock()
            .map_err(|_| "session registry poisoned".to_string())?;
        registry.set_page(session_id, page_id, true, Some("about:blank".to_string()))?;
        registry.set_target_id(session_id, target_id.clone());
    }
    if let (Some(port), Some(target_id)) = (port, target_id.as_deref()) {
        attach_dialog_watcher(sessions, session_id, port, target_id);
    }
    Ok(page_id)
}

/// Opens the session's tab over CDP and asks MCP (`page_id_for_target`) for its page id, so a new
/// session does not wait behind whole-browser tools the way `new_page` does. Returns `None` when
/// MCP lacks the tool (chrome-devtools-mcp from npm) or when the tab could not be opened or
/// registered; the caller then opens the tab with `new_page`.
fn open_session_tab(mcp: &McpConnection, port: u16) -> Option<(u64, String)> {
    match mcp.has_tool(mcp::PAGE_ID_FOR_TARGET, mcp_probe_timeout()) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            eprintln!("native_tab_skipped reason=tools_list_failed error={error}");
            return None;
        }
    }
    let target_id = match cdp::create_background_target(port, "about:blank") {
        Ok(target_id) => target_id,
        Err(error) => {
            eprintln!("native_tab_skipped reason=create_target_failed error={error}");
            return None;
        }
    };
    let deadline = Instant::now() + PAGE_REGISTRATION_TIMEOUT;
    let outcome = loop {
        match page_id_for_target(mcp, &target_id) {
            Ok(page_id) => break Ok(page_id),
            Err(PageLookup::NotYet(_)) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(25))
            }
            Err(PageLookup::NotYet(error) | PageLookup::Failed(error)) => break Err(error),
        }
    };
    match outcome {
        Ok(page_id) => Some((page_id, target_id)),
        Err(error) => {
            eprintln!(
                "native_tab_skipped reason=page_lookup_failed target={target_id} error={error}"
            );
            if let Err(error) = cdp::close_target(port, &target_id) {
                eprintln!("native_tab_close_failed target={target_id} error={error}");
            }
            None
        }
    }
}

/// How long a tab opened over CDP may take to show up in MCP's page registry.
const PAGE_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one `page_id_for_target` call may take. The lookup only reads MCP's page registry,
/// after MCP has connected to the browser.
const PAGE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

enum PageLookup {
    /// MCP has not registered the tab yet.
    NotYet(String),
    Failed(String),
}

fn page_id_for_target(mcp: &McpConnection, target_id: &str) -> Result<u64, PageLookup> {
    let response = mcp
        .call(
            serde_json::json!({
                "method": "tools/call",
                "params": {
                    "name": mcp::PAGE_ID_FOR_TARGET,
                    "arguments": { "targetId": target_id }
                }
            }),
            PAGE_LOOKUP_TIMEOUT,
        )
        .map_err(PageLookup::Failed)?;
    let text = response
        .pointer("/result/content")
        .and_then(|content| content.as_array())
        .map(|content| {
            content
                .iter()
                .filter_map(|item| item.get("text").and_then(|text| text.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let is_error = response
        .pointer("/result/isError")
        .and_then(|value| value.as_bool())
        == Some(true);
    if is_error || response.get("error").is_some() {
        if text.contains("No page with target ID") {
            return Err(PageLookup::NotYet(text));
        }
        return Err(PageLookup::Failed(format!("{response}")));
    }
    text.lines()
        .find_map(|line| line.trim().strip_prefix("Page ID: "))
        .and_then(|id| id.trim().parse().ok())
        .ok_or_else(|| {
            PageLookup::Failed(format!(
                "unexpected {} response: {response}",
                mcp::PAGE_ID_FOR_TARGET
            ))
        })
}

fn added_target_id(port: u16, before: &[String]) -> Option<String> {
    let after = cdp::page_target_ids(port).ok()?;
    let mut added = after.into_iter().filter(|id| !before.contains(id));
    let first = added.next()?;
    added.next().is_none().then_some(first)
}

fn pin_page_target(
    mcp: &McpConnection,
    port: u16,
    page_id: u64,
    url: Option<&str>,
) -> Result<String, String> {
    let candidates = cdp::candidate_target_ids(port, url)?;
    match candidates.as_slice() {
        [] => return Err("no page targets are open".to_string()),
        [only] => return Ok(only.clone()),
        _ => {}
    }
    let token = generate_session_id();
    let response = mcp_call(
        mcp,
        serde_json::json!({
            "method": "tools/call",
            "params": {
                "name": "evaluate_script",
                "arguments": {
                    "pageId": page_id,
                    "function": format!("() => {{ window.__cdt_pin = '{token}'; return true; }}")
                }
            }
        }),
    )?;
    if response.get("error").is_some()
        || response
            .get("result")
            .and_then(|result| result.get("isError"))
            .and_then(|is_error| is_error.as_bool())
            == Some(true)
    {
        return Err(format!(
            "could not place a pin marker on MCP page {page_id}: {response}"
        ));
    }
    for candidate in &candidates {
        if let Ok(Some(found)) = cdp::take_pin_marker(port, candidate) {
            if found == token {
                return Ok(candidate.clone());
            }
        }
    }
    Err(format!(
        "none of the {} candidate tabs carries the pin marker of MCP page {page_id}",
        candidates.len()
    ))
}

fn ensure_session_target(
    mcp: &McpConnection,
    profile: &Profile,
    sessions: &SharedSessions,
    session_id: &str,
) -> Result<String, String> {
    if let Some(target_id) = session_target_id(sessions, session_id) {
        return Ok(target_id);
    }
    let port = current_port(profile).ok_or_else(|| "missing DevTools port".to_string())?;
    let page_id =
        session_page(sessions, session_id).ok_or_else(|| "session has no page".to_string())?;
    let url = session_page_url(sessions, session_id);
    let target_id = pin_page_target(
        mcp,
        port,
        page_id,
        url.as_deref(),
    )
    .map_err(|error| {
        format!(
            "could not tell which tab is the session page (MCP page {page_id}); run select_page again or create a new session: {error}"
        )
    })?;
    set_session_target_id(sessions, session_id, Some(target_id.clone()));
    attach_dialog_watcher(sessions, session_id, port, &target_id);
    Ok(target_id)
}

/// Attaches a JavaScript dialog watcher to the tab. The tool should still run even if attaching
/// fails, so failures are only recorded in the daemon log.
fn attach_dialog_watcher(sessions: &SharedSessions, session_id: &str, port: u16, target_id: &str) {
    {
        let (lock, _) = &**sessions;
        let Ok(registry) = lock.lock() else {
            return;
        };
        if registry.watches_dialogs(session_id, target_id) {
            return;
        }
    }
    match cdp::DialogWatcher::spawn(port, target_id, session_id) {
        Ok(watcher) => {
            let (lock, _) = &**sessions;
            if let Ok(mut registry) = lock.lock() {
                registry.set_dialog_watcher(session_id, Arc::new(watcher));
            }
        }
        Err(error) => {
            eprintln!("dialog_watch_failed session={session_id} target={target_id} error={error}")
        }
    }
}

fn session_page(sessions: &SharedSessions, session_id: &str) -> Option<u64> {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.page_id(session_id))
}

fn session_page_created_by_daemon(sessions: &SharedSessions, session_id: &str) -> bool {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.sessions.get(session_id).cloned())
        .map(|session| session.page_created_by_daemon)
        .unwrap_or(false)
}

fn session_page_url(sessions: &SharedSessions, session_id: &str) -> Option<String> {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.sessions.get(session_id).cloned())
        .and_then(|session| session.page_url)
}

fn session_target_id(sessions: &SharedSessions, session_id: &str) -> Option<String> {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.sessions.get(session_id).cloned())
        .and_then(|session| session.target_id)
}

fn set_session_target_id(sessions: &SharedSessions, session_id: &str, target_id: Option<String>) {
    let (lock, _) = &**sessions;
    if let Ok(mut registry) = lock.lock() {
        registry.set_target_id(session_id, target_id);
    }
}

fn record_session_page(
    sessions: &SharedSessions,
    session_id: &str,
    page_id: u64,
    created_by_daemon: bool,
    url: Option<String>,
) -> Result<(), String> {
    let (lock, _) = &**sessions;
    let mut registry = lock
        .lock()
        .map_err(|_| "session registry poisoned".to_string())?;
    registry.set_page(session_id, page_id, created_by_daemon, url)
}

fn inject_page_id(value: &mut serde_json::Value, page_id: u64) {
    let params = value
        .as_object_mut()
        .and_then(|object| object.get_mut("params"))
        .and_then(|params| params.as_object_mut());
    let Some(params) = params else {
        return;
    };
    let arguments = params
        .entry("arguments")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(arguments) = arguments.as_object_mut() {
        arguments.insert("pageId".to_string(), serde_json::json!(page_id));
    }
}

pub(crate) fn is_native_tool(name: &str) -> bool {
    matches!(
        name,
        "goto"
            | "screenshot_quiet"
            | "wait_for_js"
            | "click_at"
            | "click_selector"
            | "click_text"
            | "list_clickables"
            | "dispatch_key"
            | "set_file_input"
            | "type_into"
            | "close_page_quiet"
            | "print_pdf_quiet"
            | "evaluate_script"
            | "navigate_page"
    )
}

/// Whether the daemon runs this call itself. `evaluate_script` with element uids in `args` needs
/// chrome-devtools-mcp's snapshot, so that call goes to MCP.
pub(crate) fn runs_natively(name: &str, arguments: Option<&serde_json::Value>) -> bool {
    if !is_native_tool(name) {
        return false;
    }
    match name {
        "evaluate_script" => !arguments
            .and_then(|arguments| arguments.get("args"))
            .and_then(|args| args.as_array())
            .is_some_and(|args| !args.is_empty()),
        _ => true,
    }
}

fn native_tool_defs() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "goto",
            "description": "Daemon-native: navigate the session page with CDP without bringing Chrome to the front, then wait for page readiness, a selector, or a JavaScript expression.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "waitSelector": {"type": "string", "description": "CSS selector to wait for after navigation"},
                    "waitExpression": {"type": "string", "description": "JS expression to wait for after navigation; mutually exclusive with waitSelector"},
                    "timeout": {"type": "number", "description": "max wait in ms (default 30000, max 120000)"},
                    "interval": {"type": "number", "description": "poll interval in ms (default 250)"}
                },
                "required": ["url"]
            }
        }),
        serde_json::json!({
            "name": "screenshot_quiet",
            "description": "Daemon-native: capture the session page directly with CDP (the visible viewport by default, the whole page with fullPage, or one element with selector), without selecting or foregrounding the page and without entering chrome-devtools-mcp's queues.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filePath": {"type": "string", "description": "absolute output path under HOME or the OS temp directory"},
                    "format": {"type": "string", "enum": ["png", "jpeg", "webp"], "description": "default png"},
                    "quality": {"type": "number", "description": "JPEG/WebP quality from 0 to 100"},
                    "fullPage": {"type": "boolean", "description": "capture the whole scrollable page instead of the viewport"},
                    "selector": {"type": "string", "description": "CSS selector (top document) of the element to capture; mutually exclusive with fullPage"}
                },
                "required": ["filePath"]
            }
        }),
        serde_json::json!({
            "name": "wait_for_js",
            "description": "Daemon-native: poll a JavaScript expression (or CSS selector) on the session page until it becomes truthy. Lightweight (no snapshot). Prefer this over fixed sleeps for SPA rendering waits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expression": {"type": "string", "description": "JS expression evaluated on the page; resolves when truthy"},
                    "selector": {"type": "string", "description": "CSS selector; resolves when it matches an element (alternative to expression)"},
                    "timeout": {"type": "number", "description": "max wait in ms (default 30000, max 120000)"},
                    "interval": {"type": "number", "description": "poll interval in ms (default 500)"}
                }
            }
        }),
        serde_json::json!({
            "name": "click_at",
            "description": "Daemon-native: dispatch a raw left click at viewport coordinates via CDP Input.dispatchMouseEvent. Works without a snapshot (use on pages too large for take_snapshot).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number"}
                },
                "required": ["x", "y"]
            }
        }),
        serde_json::json!({
            "name": "click_selector",
            "description": "Daemon-native: scroll the first element matching a CSS selector into view and click its center via CDP. Works without a snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS selector; prefix iframe selectors with >>> to reach inside iframes, e.g. iframe#a >>> input"}
                },
                "required": ["selector"]
            }
        }),
        serde_json::json!({
            "name": "click_text",
            "description": "Daemon-native: click a visible clickable element (link, button, input, ...) chosen by its visible text or aria-label, resolved in the page at call time, so no snapshot uid is needed. Top frame only; for elements inside iframes use click_selector. If several elements match, the error lists them with the numbers list_clickables shows; pass index to pick one.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "visible text or aria-label to match; case and whitespace are normalized"},
                    "exact": {"type": "boolean", "description": "match the whole label instead of a substring (default false)"},
                    "index": {"type": "number", "description": "1-based number from list_clickables, to disambiguate when text matches several elements"}
                },
                "required": ["text"]
            }
        }),
        serde_json::json!({
            "name": "list_clickables",
            "description": "Daemon-native: list the visible clickable elements of the top frame (links, buttons, inputs, ...) as compact numbered lines, without a full snapshot. The numbers are the index values click_text accepts. Top frame only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filter": {"type": "string", "description": "only list elements whose label contains this text"}
                },
                "required": []
            }
        }),
        serde_json::json!({
            "name": "dispatch_key",
            "description": "Daemon-native: dispatch a single key press (e.g. Escape, Enter, ArrowDown, Tab, or a single character) via CDP Input.dispatchKeyEvent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "modifiers": {"type": "number", "description": "bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8"}
                },
                "required": ["key"]
            }
        }),
        serde_json::json!({
            "name": "set_file_input",
            "description": "Daemon-native: attach files to the input[type=file] matched by a CSS selector via CDP DOM.setFileInputFiles. No snapshot and no file chooser, so it stays inside the session page and picks the exact input on pages that have several.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS selector for an input[type=file] on the session page; prefix iframe selectors with >>> to reach inside iframes, e.g. iframe#a >>> input[type=file]"},
                    "filePaths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "absolute paths under $HOME or the OS temp directory"
                    }
                },
                "required": ["selector", "filePaths"]
            }
        }),
        serde_json::json!({
            "name": "print_pdf_quiet",
            "description": "Daemon-native: save the session page as a PDF with Page.printToPDF, without foregrounding the tab or entering chrome-devtools-mcp's queues. Use it to keep invoices, receipts and emails as they were rendered. filePath must be absolute and under $HOME or the OS temp directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filePath": {"type": "string"},
                    "landscape": {"type": "boolean", "description": "default false"},
                    "printBackground": {"type": "boolean", "description": "default true"},
                    "scale": {"type": "number", "description": "0.1 to 2.0"}
                },
                "required": ["filePath"]
            }
        }),
        serde_json::json!({
            "name": "close_page_quiet",
            "description": "Daemon-native: close the session's own tab through the DevTools HTTP endpoint. The MCP close_page is a whole-browser call that waits for every running page call, including one stuck on the tab (a JavaScript dialog, a tool that never returns); closing the tab ends that call. The session picks up a fresh tab on its next call.",
            "inputSchema": {"type": "object", "properties": {}}
        }),
        serde_json::json!({
            "name": "type_into",
            "description": "Daemon-native: focus the element matched by a CSS selector and insert text with CDP Input.insertText. Use when a native value setter plus an input event does not reach the framework state (some React-based ATS forms).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS selector; prefix iframe selectors with >>> to reach inside iframes, e.g. iframe#a >>> input"},
                    "text": {"type": "string"},
                    "clear": {"type": "boolean", "description": "select all and delete before inserting (default false)"}
                },
                "required": ["selector", "text"]
            }
        }),
        serde_json::json!({
            "name": "evaluate_script",
            "description": "Daemon-native (same arguments and output as chrome-devtools-mcp): evaluate JavaScript in the session page with CDP Runtime.evaluate, on its own connection, outside chrome-devtools-mcp, where evaluate_script is a whole-browser call that waits for and holds up every session. Returns the result as JSON, so returned values have to be JSON-serializable. Calls with element uids in args are passed to chrome-devtools-mcp. JavaScript dialogs follow the daemon's policy (alert and beforeunload accepted, confirm and prompt dismissed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "function": {"type": "string", "description": "JavaScript source to execute in the page. Provide either this or sourcePath. With format \"function\" (default) it is a function declaration, called with no arguments and awaited, e.g. `() => document.title` or `async () => (await fetch(\"/api\")).status`."},
                    "sourcePath": {"type": "string", "description": "Absolute path of a JavaScript file under HOME or the OS temp directory; provide either this or function."},
                    "format": {"type": "string", "enum": ["function", "script"], "description": "\"function\" (default) treats the source as a function declaration; \"script\" evaluates it as classic JavaScript (a promise result is awaited) and does not take args."},
                    "args": {"type": "array", "items": {"type": "string", "description": "The uid of an element on the page from the page content snapshot"}, "description": "Element uids from take_snapshot to pass to the function; such a call is run by chrome-devtools-mcp."},
                    "filePath": {"type": "string", "description": "Absolute path under HOME or the OS temp directory to save the output to (its extension becomes .json); omit to return the output inline."},
                    "waitForStableDom": {"type": "boolean", "description": "Wait, after the script, until the DOM has not changed for 100ms (at most 3s). Pass false if the script only reads data. Defaults to true."},
                    "timeout": {"type": "number", "description": "max time for the script in ms (default 120000, max 300000)"}
                }
            }
        }),
        serde_json::json!({
            "name": "navigate_page",
            "description": "Daemon-native (same arguments and output as chrome-devtools-mcp): go to a URL, or back, forward, or reload, in the session page with CDP, then wait until the new document has loaded. Runs on its own connection, outside chrome-devtools-mcp's queues.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": {"type": "string", "enum": ["url", "back", "forward", "reload"], "description": "Navigate the page by URL, back or forward in history, or reload (default url when url is given)."},
                    "url": {"type": "string", "description": "Target URL (only type=url)"},
                    "ignoreCache": {"type": "boolean", "description": "Whether to ignore cache on reload."},
                    "timeout": {"type": "integer", "description": "Maximum wait time in milliseconds (default 30000, max 120000; 0 means the default)."},
                    "initScript": {"type": "string", "description": "A JavaScript script to be executed on each new document before any other scripts for the next navigation."},
                    "handleBeforeUnload": {"type": "string", "enum": ["accept"], "description": "beforeunload dialogs are accepted; \"dismiss\" is refused."}
                }
            }
        }),
    ]
}

pub(crate) fn inject_native_tool_defs(line: &str) -> String {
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
    let native = native_tool_defs();
    // A tool the daemon serves under chrome-devtools-mcp's name (evaluate_script, navigate_page)
    // replaces MCP's definition instead of appearing twice.
    tools.retain(|tool| {
        let name = tool.get("name").and_then(|name| name.as_str());
        !native
            .iter()
            .any(|def| def.get("name").and_then(|name| name.as_str()) == name)
    });
    tools.extend(native);
    value.to_string()
}

/// Logs, once per daemon, the `disabled_tools` patterns that match no tool in `tools/list`.
fn log_unmatched_disabled_tools(disabled: &DisabledTools, tools_list_line: &str) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let names = tool_names(tools_list_line);
    if names.is_empty() {
        return;
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let unmatched = disabled.unmatched(&names);
    if unmatched.is_empty() {
        return;
    }
    LOGGED.call_once(|| {
        eprintln!(
            "warning: disabled_tools entries match no tool: {}",
            unmatched.join(",")
        );
    });
}

/// The daemon's answer to a client `tools/call` of a disabled tool, or `None` when `value` is not
/// one.
fn disabled_tool_response_for_value(
    profile: &Profile,
    value: &serde_json::Value,
) -> Option<Vec<String>> {
    let tool = called_tool(value)?;
    let message = if INTERNAL_TOOLS.contains(&tool) {
        internal_call_error(tool)
    } else {
        let disabled = DisabledTools::for_profile(profile);
        if !disabled.is_disabled(tool) {
            return None;
        }
        disabled.call_error(tool, &profile.name)
    };
    eprintln!("disabled_tool_call tool={tool}");
    // A call without an id is a notification: refuse it without an answer.
    let Some(id) = value.get("id").cloned() else {
        return Some(Vec::new());
    };
    Some(native_tool_response(id, message, true))
}

fn native_tool_response(id: serde_json::Value, text: String, is_error: bool) -> Vec<String> {
    let mut result = serde_json::json!({
        "content": [{"type": "text", "text": text}]
    });
    if is_error {
        result["isError"] = serde_json::json!(true);
    }
    vec![
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        })
        .to_string(),
    ]
}

fn run_native_tool(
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

fn strip_page_id_schema(line: &str) -> String {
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

fn rewrite_selected_page(line: &str, page_id: u64) -> String {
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

fn collect_raw_uids(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if key == "uid" {
                    if let Some(raw_uid) = value.as_str() {
                        push_unique(out, raw_uid);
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

fn push_unique(out: &mut Vec<String>, value: &str) {
    if !out.iter().any(|item| item == value) {
        out.push(value.to_string());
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

enum SnapshotTextPart<'a> {
    Segment(&'a str),
    Uid(&'a str),
}

fn scan_snapshot_text_uids<'a>(text: &'a str, mut on_part: impl FnMut(SnapshotTextPart<'a>)) {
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

pub(crate) fn collect_text_uids(text: &str, out: &mut Vec<String>) {
    scan_snapshot_text_uids(text, |part| {
        if let SnapshotTextPart::Uid(raw_uid) = part {
            push_unique(out, raw_uid);
        }
    });
}

fn replace_raw_uids(value: &mut serde_json::Value, replacements: &HashMap<String, String>) {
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

fn rewrite_uid_response(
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
    let mut raw_uids = Vec::new();
    collect_raw_uids(&value, &mut raw_uids);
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

fn rewrite_uid_responses(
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

fn translate_uid_fields(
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

fn translate_uid_key(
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

fn request_error_line(value: &serde_json::Value, message: &str) -> Vec<String> {
    value
        .get("id")
        .cloned()
        .map(|id| vec![jsonrpc_error_response(id, -32000, message)])
        .unwrap_or_default()
}

fn error_response_for_id(id: Option<serde_json::Value>, message: &str) -> Vec<String> {
    id.map(|id| vec![jsonrpc_error_response(id, -32000, message)])
        .unwrap_or_default()
}

const UPLOAD_FILE_HINT: &str = "Hint: use set_file_input with a CSS selector.";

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

fn end_upload_file_log(log: &mut Option<UploadFileLog>, outcome: UploadFileOutcome) {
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

fn response_is_error(line: &str) -> bool {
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

fn upload_file_needs_fallback(line: &str) -> bool {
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

fn upload_file_paths(arguments: &serde_json::Value) -> Vec<String> {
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

fn upload_file_fallback_response(line: &str) -> Vec<String> {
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

#[allow(clippy::too_many_arguments)]
fn route_request(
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

fn mark_page_ids_listed(sessions: &SharedSessions, session_id: Option<&str>, lines: &[String]) {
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
fn stale_page_id_response(
    sessions: &SharedSessions,
    session_id: Option<&str>,
    value: &serde_json::Value,
) -> Option<Vec<String>> {
    let message = sessions.0.lock().ok()?.check_page_ids(session_id?).err()?;
    let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
    Some(native_tool_response(id, message, true))
}

fn annotate_session_page(mut lines: Vec<String>, page_id: Option<u64>) -> Vec<String> {
    if let (Some(last), Some(page_id)) = (lines.last_mut(), page_id) {
        *last = rewrite_selected_page(last, page_id);
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn route_new_page(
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
fn route_select_page(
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

fn route_close_page(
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

    fn mark_bound(&mut self, id: String) {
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

pub(crate) fn client_disconnected(stream: &UnixStream) -> Result<bool, DaemonError> {
    loop {
        let mut fd = PollFd {
            fd: stream.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        let ready = unsafe { poll(&mut fd, 1, 0) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(DaemonError::Client(format!(
                "failed to inspect daemon client connection: {error}"
            )));
        }
        return Ok(fd.revents & (POLLHUP | POLLERR | POLLNVAL) != 0);
    }
}

#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    unsafe { geteuid() }
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_uid_from_stream(stream: &UnixStream) -> Result<u32, String> {
    const SOL_SOCKET: std::ffi::c_int = 1;
    const SO_PEERCRED: std::ffi::c_int = 17;
    let mut cred = LinuxUcred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<LinuxUcred>() as u32;
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            (&raw mut cred).cast::<std::ffi::c_void>(),
            &raw mut len,
        )
    };
    if rc != 0 || len != std::mem::size_of::<LinuxUcred>() as u32 {
        return Err(format!(
            "failed to inspect peer credentials: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(cred.uid)
}

#[cfg(target_os = "macos")]
pub(crate) fn peer_uid_from_stream(stream: &UnixStream) -> Result<u32, String> {
    let mut euid: u32 = u32::MAX;
    let mut egid: u32 = u32::MAX;
    let rc = unsafe { getpeereid(stream.as_raw_fd(), &raw mut euid, &raw mut egid) };
    if rc != 0 {
        return Err(format!(
            "failed to inspect peer credentials: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(euid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn peer_uid_from_stream(_stream: &UnixStream) -> Result<u32, String> {
    Ok(current_euid())
}

pub(crate) fn check_peer_uid(peer_uid: u32, expected_uid: u32) -> Result<(), DaemonError> {
    if peer_uid != expected_uid {
        return Err(DaemonError::Client(format!(
            "rejected daemon client from uid {peer_uid} (expected uid {expected_uid})"
        )));
    }
    Ok(())
}

fn verify_peer_uid(stream: &UnixStream) -> Result<(), DaemonError> {
    let peer_uid = peer_uid_from_stream(stream).map_err(DaemonError::Client)?;
    check_peer_uid(peer_uid, current_euid())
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

pub(crate) enum ControlOutcome {
    Continue,
    CloseConnection,
    StopDaemon,
}

fn control_label(command: &str) -> String {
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

pub(crate) fn write_json_line(stdin: &mut impl Write, json: &str) -> Result<(), String> {
    stdin
        .write_all(json.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|error| format!("failed to write MCP request: {error}"))
}

pub(crate) fn read_response(
    reader: &mut impl BufRead,
    stdin: &mut impl Write,
    target_id: u64,
) -> Result<String, String> {
    loop {
        let mut line = String::new();
        let bytes = read_bounded_line(reader, &mut line, MAX_MCP_LINE_BYTES, "MCP response")
            .map_err(|error| format!("failed to read MCP response: {error}"))?;
        if bytes == 0 {
            return Err("chrome-devtools-mcp closed stdout before responding".to_string());
        }

        let line = line.trim_end().to_string();
        if json_has_method(&line, "roots/list") {
            if let Some(id) = extract_jsonrpc_id(&line) {
                write_json_line(stdin, &roots_list_response(id))?;
            }
            continue;
        }

        if extract_jsonrpc_id(&line) == Some(target_id) {
            return Ok(line);
        }
    }
}

pub(crate) fn roots_list_response(id: impl Into<serde_json::Value>) -> String {
    let home = env::var("HOME").unwrap_or_default();
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id.into(),
        "result": {
            "roots": [
                {
                    "uri": format!("file://{home}"),
                    "name": "home"
                },
                {
                    "uri": "file:///tmp",
                    "name": "tmp"
                }
            ]
        }
    })
    .to_string()
}

pub(crate) fn mcp_initialize_request(client_name: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {
                "roots": {
                    "listChanged": false
                }
            },
            "clientInfo": {
                "name": client_name,
                "version": env!("CARGO_PKG_VERSION")
            }
        }
    })
    .to_string()
}

pub(crate) fn daemon_initialize_response(id: impl Into<serde_json::Value>) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id.into(),
        "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "serverInfo": {
                "name": "chrome-devtools-daemon",
                "version": env!("CARGO_PKG_VERSION")
            }
        }
    })
    .to_string()
}

pub(crate) fn jsonrpc_error_response(
    id: impl Into<serde_json::Value>,
    code: i64,
    message: &str,
) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id.into(),
        "error": {
            "code": code,
            "message": message
        }
    })
    .to_string()
}

pub(crate) struct IncomingRequest {
    raw: String,
    value: Option<serde_json::Value>,
}

impl IncomingRequest {
    pub(crate) fn parse(line: &str) -> Self {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
            return Self {
                raw: line.to_string(),
                value: None,
            };
        };
        let stripped = value
            .as_object_mut()
            .filter(|obj| obj.get("method").and_then(|m| m.as_str()) == Some("tools/call"))
            .and_then(|obj| obj.get_mut("params"))
            .and_then(|p| p.as_object_mut())
            .filter(|params| params.get("name").and_then(|n| n.as_str()) == Some("new_page"))
            .and_then(|params| params.get_mut("arguments"))
            .and_then(|a| a.as_object_mut())
            .and_then(|args| args.remove("isolatedContext"))
            .is_some();
        let raw = if stripped {
            eprintln!(
                "warning: stripped 'isolatedContext' from new_page; isolated browser contexts disable extensions"
            );
            serde_json::to_string(&value).unwrap_or_else(|_| line.to_string())
        } else {
            line.to_string()
        };
        Self {
            raw,
            value: Some(value),
        }
    }

    #[cfg(test)]
    pub(crate) fn into_raw(self) -> String {
        self.raw
    }

    pub(crate) fn value(&self) -> Option<&serde_json::Value> {
        self.value.as_ref()
    }

    pub(crate) fn method(&self) -> Option<&str> {
        self.value.as_ref()?.get("method")?.as_str()
    }

    pub(crate) fn has_method(&self, expected: &str) -> bool {
        self.method() == Some(expected)
    }

    pub(crate) fn id(&self) -> Option<serde_json::Value> {
        self.value.as_ref()?.get("id").cloned()
    }

    pub(crate) fn tool_name(&self) -> Option<&str> {
        called_tool(self.value.as_ref()?)
    }

    pub(crate) fn label(&self) -> (String, String) {
        if self.value.is_none() {
            return ("invalid".to_string(), String::new());
        }
        (
            self.method().unwrap_or("").to_string(),
            self.tool_name().unwrap_or("").to_string(),
        )
    }

    pub(crate) fn timeout(&self) -> Duration {
        if self.tool_name().is_some_and(is_heavy_mcp_tool) {
            mcp_heavy_request_timeout().max(mcp_request_timeout())
        } else {
            mcp_request_timeout()
        }
    }
}

#[cfg(test)]
pub(crate) fn sanitize_outgoing_request(line: &str) -> String {
    IncomingRequest::parse(line).into_raw()
}

pub(crate) fn json_method_starts_with(line: &str, prefix: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| {
            value
                .get("method")
                .and_then(|found| found.as_str())
                .map(|found| found.starts_with(prefix))
        })
        .unwrap_or(false)
}

pub(crate) fn json_has_method(line: &str, method: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| {
            value
                .get("method")
                .and_then(|found| found.as_str())
                .map(|found| found == method)
        })
        .unwrap_or(false)
}

pub(crate) fn extract_jsonrpc_id(line: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()?
        .get("id")?
        .as_u64()
}

pub(crate) fn extract_jsonrpc_id_value(line: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()?
        .get("id")
        .cloned()
}

pub(crate) fn rewrite_jsonrpc_id(line: &str, id: serde_json::Value) -> Result<String, String> {
    let mut value = serde_json::from_str::<serde_json::Value>(line)
        .map_err(|error| format!("failed to parse JSON-RPC message: {error}"))?;
    let Some(object) = value.as_object_mut() else {
        return Err("JSON-RPC message must be an object".to_string());
    };
    object.insert("id".to_string(), id);
    Ok(value.to_string())
}
