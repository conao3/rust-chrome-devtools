//! Session tabs: creation, target lookup, cleanup and the order of tab operations.

use super::*;
use crate::cdp;
use crate::config::Profile;
use crate::daemon::current_port;
use crate::mcp;
use crate::mcp::McpConnection;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use std::time::Instant;

/// Tab creation through `new_page`, selection, listing and closing compare the tab list before and
/// after an MCP call, so they take turns, in the order they asked. A session tab opened over CDP
/// knows its target id and takes no turn; a diff that then finds two new tabs falls back to pinning. A turn can be taken without waiting
/// (`take_tab_turn`) and waited for later, which lets `close-session` keep its place ahead of the
/// tab operations requested after it answers. Wait for a turn only after the MCP connection was
/// taken from the runtime.
pub(super) struct TabTurns {
    state: Mutex<(u64, u64)>,
    changed: Condvar,
}

pub(super) static TAB_TURNS: TabTurns = TabTurns {
    state: Mutex::new((0, 0)),
    changed: Condvar::new(),
};

/// A place in the tab-operation order. Dropping it waits for its turn if it has not yet, then
/// passes the turn on.
pub(super) struct TabTurn {
    ticket: u64,
    serving: bool,
}

pub(super) fn take_tab_turn() -> TabTurn {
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
    pub(super) fn wait(mut self) -> Self {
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

pub(super) fn tab_changes() -> TabTurn {
    take_tab_turn().wait()
}

/// Tools whose `pageId` argument names the page to act on, not the page to run on.
pub(super) const PAGE_ID_ARGUMENT_TOOLS: &[&str] = &["close_page", "select_page"];

/// Whether a tool runs on the session's page. chrome-devtools-mcp started with `--pageIdRouting`
/// gives every tool that runs on a page a `pageId` argument, and the daemon fills it in.
pub(super) fn runs_on_session_page(name: &str, takes_page_id: bool) -> bool {
    takes_page_id && !PAGE_ID_ARGUMENT_TOOLS.contains(&name)
}

pub(super) fn page_scoped_tool(mcp: &McpConnection, name: &str) -> Result<bool, String> {
    Ok(mcp
        .tools(mcp_probe_timeout())
        .map_err(|error| format!("could not read the MCP tool list: {error}"))?
        .iter()
        .any(|tool| tool.name == name && runs_on_session_page(name, tool.takes_page_id)))
}

pub(super) fn forward_line(
    mcp: &McpConnection,
    line: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    mcp.forward(line, timeout)
}

pub(super) fn mcp_call(
    mcp: &McpConnection,
    request: serde_json::Value,
) -> Result<serde_json::Value, String> {
    mcp.call(request, mcp_request_timeout())
}

pub(super) fn selected_page_id(response: &serde_json::Value) -> Option<u64> {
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

pub(super) fn response_page_ids(response: &serde_json::Value) -> Vec<u64> {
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
pub(super) struct PageEntry {
    pub(super) id: u64,
    pub(super) url: String,
}

pub(super) fn response_page_entries(response: &serde_json::Value) -> Vec<PageEntry> {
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

pub(super) fn list_page_ids(mcp: &McpConnection) -> Result<Vec<u64>, String> {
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

pub(super) fn try_close_mcp_page(
    mcp: &McpConnection,
    page_id: u64,
    timeout: Duration,
) -> Result<(), String> {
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
pub(super) fn close_daemon_pages(
    mcp: &McpConnection,
    pages: Vec<PageCleanup>,
) -> Result<(), String> {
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

pub(super) fn ensure_session_page(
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
pub(super) fn open_session_tab(mcp: &McpConnection, port: u16) -> Option<(u64, String)> {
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
pub(super) const PAGE_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one `page_id_for_target` call may take. The lookup only reads MCP's page registry,
/// after MCP has connected to the browser.
pub(super) const PAGE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) enum PageLookup {
    /// MCP has not registered the tab yet.
    NotYet(String),
    Failed(String),
}

pub(super) fn page_id_for_target(mcp: &McpConnection, target_id: &str) -> Result<u64, PageLookup> {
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

pub(super) fn added_target_id(port: u16, before: &[String]) -> Option<String> {
    let after = cdp::page_target_ids(port).ok()?;
    let mut added = after.into_iter().filter(|id| !before.contains(id));
    let first = added.next()?;
    added.next().is_none().then_some(first)
}

pub(super) fn pin_page_target(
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

pub(super) fn ensure_session_target(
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
pub(super) fn attach_dialog_watcher(
    sessions: &SharedSessions,
    session_id: &str,
    port: u16,
    target_id: &str,
) {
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

pub(super) fn session_page(sessions: &SharedSessions, session_id: &str) -> Option<u64> {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.page_id(session_id))
}

pub(super) fn session_page_created_by_daemon(sessions: &SharedSessions, session_id: &str) -> bool {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.sessions.get(session_id).cloned())
        .map(|session| session.page_created_by_daemon)
        .unwrap_or(false)
}

pub(super) fn session_page_url(sessions: &SharedSessions, session_id: &str) -> Option<String> {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.sessions.get(session_id).cloned())
        .and_then(|session| session.page_url)
}

pub(super) fn session_target_id(sessions: &SharedSessions, session_id: &str) -> Option<String> {
    let (lock, _) = &**sessions;
    lock.lock()
        .ok()
        .and_then(|registry| registry.sessions.get(session_id).cloned())
        .and_then(|session| session.target_id)
}

pub(super) fn set_session_target_id(
    sessions: &SharedSessions,
    session_id: &str,
    target_id: Option<String>,
) {
    let (lock, _) = &**sessions;
    if let Ok(mut registry) = lock.lock() {
        registry.set_target_id(session_id, target_id);
    }
}

pub(super) fn record_session_page(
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

pub(super) fn inject_page_id(value: &mut serde_json::Value, page_id: u64) {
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
