//! The session registry: session lifetime, page ownership and snapshot uid isolation.

use super::*;
use crate::cdp;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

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

pub(super) fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 90 {
        format!("{secs}s")
    } else if secs < 90 * 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{:02}m", secs / 3600, secs % 3600 / 60)
    }
}

pub(super) fn unknown_session_message(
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

    /// Refuses to close a page that belongs to another session. A page belongs to the session that
    /// opened it; a page no session opened belongs to every session that selected it.
    pub(crate) fn check_page_closable(&self, id: Option<&str>, page_id: u64) -> Result<(), String> {
        let holds = |session: &&SessionState| session.page_id == Some(page_id);
        let caller = id.and_then(|id| self.sessions.get(id)).filter(holds);
        let owner = self.sessions.values().filter(holds).find(|session| {
            Some(session.id.as_str()) != id
                && caller.is_none_or(|caller| {
                    session.page_created_by_daemon && !caller.page_created_by_daemon
                })
        });
        match owner {
            Some(owner) => Err(format!(
                "page {page_id} belongs to session {}; a session closes only its own pages and pages of no session (session close-session ends a session and closes the tab it opened)",
                owner.id
            )),
            None => Ok(()),
        }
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

pub(super) fn session_in_use_message(session: &SessionState) -> String {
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

pub(super) fn page_cleanup_for_session(session: SessionState) -> Option<PageCleanup> {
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

pub(super) fn log_session_removed(reason: &str, session: &SessionState) {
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

pub(super) fn clear_sessions(sessions: &SharedSessions, reason: &str) {
    let (lock, cvar) = &**sessions;
    if let Ok(mut registry) = lock.lock() {
        registry.clear_sessions(reason);
        cvar.notify_all();
    }
}

pub(super) fn daemon_page_cleanups(sessions: &SharedSessions) -> Vec<PageCleanup> {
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
