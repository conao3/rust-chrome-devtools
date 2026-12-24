//! The background connection that answers JavaScript dialogs of a session tab.

use super::*;
use std::thread;
use std::time::Duration;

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

pub(super) fn watch_dialogs(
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
