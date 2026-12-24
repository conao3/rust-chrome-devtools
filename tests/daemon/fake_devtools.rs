//! A fake Chrome DevTools HTTP and WebSocket endpoint.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

pub(crate) struct FakeDevTools {
    pub(crate) port: u16,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) handle: Option<JoinHandle<()>>,
    pub(crate) state: Arc<Mutex<FakeState>>,
}

pub(crate) struct FakeTarget {
    pub(crate) id: String,
    pub(crate) url: String,
    pub(crate) history: Vec<String>,
    pub(crate) history_index: usize,
    pub(crate) nav_marker: Option<String>,
}

impl FakeTarget {
    pub(crate) fn new(id: String, url: String) -> Self {
        Self {
            id,
            history: vec![url.clone()],
            url,
            history_index: 0,
            nav_marker: None,
        }
    }
}

pub(crate) struct FakeState {
    pub(crate) targets: Vec<FakeTarget>,
    pub(crate) markers: HashMap<String, String>,
    pub(crate) file_input_calls: Vec<(String, Vec<String>)>,
    pub(crate) dialog_watchers: usize,
    pub(crate) pending_dialogs: Vec<(String, String)>,
    pub(crate) handled_dialogs: Vec<(String, bool)>,
    pub(crate) init_scripts: Vec<String>,
    pub(crate) removed_init_scripts: Vec<String>,
    pub(crate) reloads: Vec<bool>,
    pub(crate) mouse_clicks: Vec<(String, f64, f64)>,
}

impl FakeDevTools {
    pub(crate) fn navigate(&self, id: &str, url: &str) {
        let mut state = self.state.lock().unwrap();
        let target = state
            .targets
            .iter_mut()
            .find(|target| target.id == id)
            .unwrap();
        target.url = url.to_string();
    }

    pub(crate) fn remove_target(&self, id: &str) {
        let mut state = self.state.lock().unwrap();
        state.targets.retain(|target| target.id != id);
    }

    pub(crate) fn target_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|target| target.id.clone())
            .collect()
    }

    pub(crate) fn file_input_calls(&self) -> Vec<(String, Vec<String>)> {
        self.state.lock().unwrap().file_input_calls.clone()
    }

    pub(crate) fn dialog_watcher_count(&self) -> usize {
        self.state.lock().unwrap().dialog_watchers
    }

    pub(crate) fn queue_dialog(&self, target_id: &str, dialog_type: &str) {
        self.state
            .lock()
            .unwrap()
            .pending_dialogs
            .push((target_id.to_string(), dialog_type.to_string()));
    }

    pub(crate) fn handled_dialogs(&self) -> Vec<(String, bool)> {
        self.state.lock().unwrap().handled_dialogs.clone()
    }
}

impl Drop for FakeDevTools {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn spawn_fake_devtools() -> FakeDevTools {
    spawn_fake_devtools_on(TcpListener::bind("127.0.0.1:0").unwrap())
}

pub(crate) fn spawn_fake_devtools_on(listener: TcpListener) -> FakeDevTools {
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let state = Arc::new(Mutex::new(FakeState {
        targets: vec![FakeTarget::new(
            "FAKETARGET1".to_string(),
            "about:blank".to_string(),
        )],
        markers: HashMap::new(),
        file_input_calls: Vec::new(),
        dialog_watchers: 0,
        pending_dialogs: Vec::new(),
        handled_dialogs: Vec::new(),
        init_scripts: Vec::new(),
        removed_init_scripts: Vec::new(),
        reloads: Vec::new(),
        mouse_clicks: Vec::new(),
    }));
    let state_for_thread = Arc::clone(&state);
    let handle = thread::spawn(move || {
        while !stop_for_thread.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            let mut buffer = [0u8; 1024];
            let bytes = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..bytes]).to_string();
            let request_line = request.lines().next().unwrap_or("").to_string();
            let path = request_line.split_whitespace().nth(1).unwrap_or("");
            if request.starts_with("GET /json/version ") {
                let body = format!(
                    r#"{{"Browser":"fake","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/fake"}}"#
                );
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if request.starts_with("GET /json ") {
                let items = state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .iter()
                    .map(|target| {
                        format!(
                            r#"{{"id":"{id}","type":"page","url":"{url}","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/{id}"}}"#,
                            id = target.id,
                            url = target.url
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let body = format!("[{items}]");
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if request.contains("Upgrade: websocket") {
                let target_id = path
                    .strip_prefix("/devtools/page/")
                    .unwrap_or("")
                    .to_string();
                let _ = stream.write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: fake\r\n\r\n",
                );
                // The dialog watcher keeps a persistent connection per tab, so blocking the accept
                // loop on a single connection would leave subsequent /json requests unread.
                let state = Arc::clone(&state_for_thread);
                thread::spawn(move || handle_fake_cdp(stream, state, target_id));
            } else if let Some(close_id) = path.strip_prefix("/json/close/") {
                state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .retain(|target| target.id != close_id);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nTarget is closing",
                );
            } else if let Some(url) = request
                .strip_prefix("PUT /json/new?")
                .and_then(|rest| rest.split_whitespace().next())
            {
                let id = format!(
                    "FAKENEW{}",
                    state_for_thread.lock().unwrap().targets.len() + 1
                );
                state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .push(FakeTarget::new(id.clone(), url.to_string()));
                let body = format!(r#"{{"id":"{id}","type":"page","url":"{url}","title":""}}"#);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if let Some(query) = path.strip_prefix("/__fake/add?") {
                let (id, url) = fake_query_pair(query, "id", "url");
                state_for_thread
                    .lock()
                    .unwrap()
                    .targets
                    .push(FakeTarget::new(id, url));
                respond_fake_ok(&mut stream);
            } else if let Some(query) = path.strip_prefix("/__fake/marker?") {
                let (id, value) = fake_query_pair(query, "id", "value");
                state_for_thread.lock().unwrap().markers.insert(id, value);
                respond_fake_ok(&mut stream);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"Browser\":\"fake\"}",
                );
            }
        }
    });
    FakeDevTools {
        port,
        stop,
        handle: Some(handle),
        state,
    }
}

pub(crate) fn fake_query_pair(query: &str, first: &str, second: &str) -> (String, String) {
    let rest = query.strip_prefix(&format!("{first}=")).unwrap();
    let (first_value, rest) = rest.split_once(&format!("&{second}=")).unwrap();
    (first_value.to_string(), rest.to_string())
}

pub(crate) fn respond_fake_ok(stream: &mut TcpStream) {
    let _ =
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
}

pub(crate) fn pop_next_dialog(state: &Arc<Mutex<FakeState>>, target_id: &str) -> Option<String> {
    let mut guard = state.lock().unwrap();
    let pos = guard
        .pending_dialogs
        .iter()
        .position(|(tid, _)| tid == target_id)?;
    Some(guard.pending_dialogs.remove(pos).1)
}

pub(crate) fn send_dialog_event(stream: &mut TcpStream, dialog_type: &str) -> bool {
    let event = serde_json::json!({
        "method": "Page.javascriptDialogOpening",
        "params": {
            "type": dialog_type,
            "message": format!("fake {dialog_type}")
        }
    })
    .to_string();
    write_fake_ws_text(stream, &event).is_ok()
}

pub(crate) fn handle_fake_cdp(
    mut stream: TcpStream,
    state: Arc<Mutex<FakeState>>,
    target_id: String,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
    let mut is_dialog_watcher = false;
    let mut dialog_open = false;
    loop {
        if is_dialog_watcher && !dialog_open {
            if let Some(dialog_type) = pop_next_dialog(&state, &target_id) {
                if !send_dialog_event(&mut stream, &dialog_type) {
                    break;
                }
                dialog_open = true;
            }
        }
        let text = match read_fake_ws_text(&mut stream) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(_) => break,
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let id = value["id"].clone();
        let response = match value["method"].as_str().unwrap_or("") {
            "DOM.getDocument" => serde_json::json!({
                "id": id,
                "result": {
                    "root": {
                        "nodeId": 1
                    }
                }
            }),
            "DOM.querySelector" => serde_json::json!({
                "id": id,
                "result": {
                    "nodeId": 7
                }
            }),
            "DOM.setFileInputFiles" => {
                let files = value["params"]["files"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                state
                    .lock()
                    .unwrap()
                    .file_input_calls
                    .push((target_id.clone(), files));
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Runtime.evaluate" if value["params"]["returnByValue"] == serde_json::json!(false) => {
                // Evaluation that grabs an element. Real Chrome returns a remote object, and the
                // caller passes its objectId to DOM.setFileInputFiles.
                serde_json::json!({
                    "id": id,
                    "result": {
                        "result": {
                            "objectId": "fake-object-1"
                        }
                    }
                })
            }
            "Page.enable" => {
                if value.get("params").is_none() {
                    is_dialog_watcher = true;
                    state.lock().unwrap().dialog_watchers += 1;
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.handleJavaScriptDialog" => {
                let accept = value["params"]["accept"].as_bool().unwrap_or(false);
                dialog_open = false;
                state
                    .lock()
                    .unwrap()
                    .handled_dialogs
                    .push((target_id.clone(), accept));
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                let src = value["params"]["source"].as_str().unwrap_or("").to_string();
                state.lock().unwrap().init_scripts.push(src);
                serde_json::json!({
                    "id": id,
                    "result": {"identifier": "fake-init-1"}
                })
            }
            "Page.removeScriptToEvaluateOnNewDocument" => {
                let ident = value["params"]["identifier"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                state.lock().unwrap().removed_init_scripts.push(ident);
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.reload" => {
                let ignore_cache = value["params"]["ignoreCache"].as_bool().unwrap_or(false);
                let mut state = state.lock().unwrap();
                state.reloads.push(ignore_cache);
                if let Some(target) = state.targets.iter_mut().find(|t| t.id == target_id) {
                    target.nav_marker = None;
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.getNavigationHistory" => {
                let state = state.lock().unwrap();
                let (current_index, entries) = state
                    .targets
                    .iter()
                    .find(|t| t.id == target_id)
                    .map(|t| {
                        let entries: Vec<serde_json::Value> = t
                            .history
                            .iter()
                            .enumerate()
                            .map(|(idx, u)| serde_json::json!({"id": (idx + 1) as i64, "url": u}))
                            .collect();
                        (t.history_index as i64, entries)
                    })
                    .unwrap_or((0, Vec::new()));
                serde_json::json!({
                    "id": id,
                    "result": {
                        "currentIndex": current_index,
                        "entries": entries
                    }
                })
            }
            "Page.navigateToHistoryEntry" => {
                let entry_id = value["params"]["entryId"].as_i64().unwrap_or(1);
                let idx = (entry_id - 1).max(0) as usize;
                let mut state = state.lock().unwrap();
                if let Some(target) = state.targets.iter_mut().find(|t| t.id == target_id) {
                    if let Some(url) = target.history.get(idx).cloned() {
                        target.history_index = idx;
                        target.url = url;
                        target.nav_marker = None;
                    }
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Page.printToPDF" => {
                use base64::Engine;
                serde_json::json!({
                    "id": id,
                    "result": {
                        "data": base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fake-pdf\n")
                    }
                })
            }
            "Input.dispatchMouseEvent" => {
                if value["params"]["type"] == "mousePressed" {
                    let x = value["params"]["x"].as_f64().unwrap_or(0.0);
                    let y = value["params"]["y"].as_f64().unwrap_or(0.0);
                    state
                        .lock()
                        .unwrap()
                        .mouse_clicks
                        .push((target_id.clone(), x, y));
                }
                serde_json::json!({
                    "id": id,
                    "result": {}
                })
            }
            "Runtime.evaluate" => {
                let expression = value["params"]["expression"].as_str().unwrap_or("");
                let result_value = if let Some(token) = expression
                    .strip_prefix("window.__cdtNavigation = '")
                    .and_then(|rest| rest.strip_suffix('\''))
                {
                    if let Some(target) = state
                        .lock()
                        .unwrap()
                        .targets
                        .iter_mut()
                        .find(|t| t.id == target_id)
                    {
                        target.nav_marker = Some(token.to_string());
                    }
                    serde_json::Value::Null
                } else if expression
                    .contains("document.readyState === 'complete' ? location.href : null")
                {
                    let state = state.lock().unwrap();
                    match state.targets.iter().find(|t| t.id == target_id) {
                        Some(target)
                            if !expression.contains("window.__cdtNavigation")
                                || target.nav_marker.is_none() =>
                        {
                            serde_json::json!(target.url)
                        }
                        _ => serde_json::Value::Null,
                    }
                } else if expression.contains("const els = (")
                    && expression.contains("scrollIntoView")
                {
                    let label = if expression.contains("els[1]") {
                        "Read Docs"
                    } else {
                        "Place Order"
                    };
                    serde_json::json!({"x": 42.0, "y": 84.0, "label": label, "disabled": false})
                } else if expression.contains("querySelectorAll('a, button, input") {
                    serde_json::json!([
                        {"tag": "button", "type": "", "label": "Place Order", "href": "", "disabled": false},
                        {"tag": "a", "type": "", "label": "Read Docs", "href": "https://example.test/docs", "disabled": false}
                    ])
                } else if expression.contains("getBoundingClientRect") {
                    serde_json::json!({"x": 100.0, "y": 200.0})
                } else if expression.contains("__cdt_pin") {
                    match state.lock().unwrap().markers.remove(&target_id) {
                        Some(marker) => serde_json::json!(marker),
                        None => serde_json::Value::Null,
                    }
                } else if expression.contains("readyState: document.readyState") {
                    let state = state.lock().unwrap();
                    let url = state
                        .targets
                        .iter()
                        .find(|target| target.id == target_id)
                        .map(|target| target.url.clone())
                        .unwrap_or_default();
                    serde_json::json!({"url": url, "title": "Fake Title", "readyState": "loading"})
                } else if expression.contains("JSON.stringify") {
                    serde_json::json!("false")
                } else if expression == "location.href" {
                    let state = state.lock().unwrap();
                    state
                        .targets
                        .iter()
                        .find(|target| target.id == target_id)
                        .map(|target| serde_json::json!(target.url))
                        .unwrap_or(serde_json::Value::Null)
                } else if expression.contains("__ready") {
                    serde_json::json!(true)
                } else {
                    serde_json::json!(false)
                };
                serde_json::json!({
                    "id": id,
                    "result": {
                        "result": {
                            "value": result_value
                        }
                    }
                })
            }
            "Runtime.callFunctionOn" => {
                let declaration = value["params"]["functionDeclaration"]
                    .as_str()
                    .unwrap_or("");
                let result_value = if declaration.contains("JSON.stringify(this)") {
                    serde_json::json!("{\"scriptMode\":true,\"answer\":42}")
                } else if declaration.contains("getBoundingClientRect") {
                    serde_json::json!({"x": 100.0, "y": 200.0})
                } else {
                    serde_json::json!(true)
                };
                serde_json::json!({
                    "id": id,
                    "result": {
                        "result": {
                            "value": result_value
                        }
                    }
                })
            }
            "Page.navigate" => {
                let url = value["params"]["url"].as_str().unwrap_or("").to_string();
                if let Some(target) = state
                    .lock()
                    .unwrap()
                    .targets
                    .iter_mut()
                    .find(|target| target.id == target_id)
                {
                    let next_idx = target.history_index + 1;
                    target.history.truncate(next_idx);
                    target.history.push(url.clone());
                    target.history_index = next_idx;
                    target.url = url;
                    target.nav_marker = None;
                }
                serde_json::json!({
                    "id": id,
                    "result": {"frameId": "fake-frame", "loaderId": "fake-loader"}
                })
            }
            "Target.createTarget" => {
                let url = value["params"]["url"].as_str().unwrap_or("").to_string();
                let mut state = state.lock().unwrap();
                let new_id = format!("FAKENATIVE{}", state.targets.len() + 1);
                state.targets.push(FakeTarget::new(new_id.clone(), url));
                serde_json::json!({
                    "id": id,
                    "result": {"targetId": new_id}
                })
            }
            "Page.captureScreenshot" => {
                use base64::Engine;
                serde_json::json!({
                    "id": id,
                    "result": {"data": base64::engine::general_purpose::STANDARD.encode(&target_id)}
                })
            }
            _ => serde_json::json!({
                "id": id,
                "result": {}
            }),
        };
        let _ = write_fake_ws_text(&mut stream, &response.to_string());
    }
}

pub(crate) fn read_fake_ws_text(stream: &mut TcpStream) -> Result<Option<String>, String> {
    let mut head = [0_u8; 2];
    match stream.read_exact(&mut head) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    }
    let opcode = head[0] & 0x0f;
    if opcode == 0x8 {
        return Err("closed".to_string());
    }
    let masked = head[1] & 0x80 != 0;
    let mut len = (head[1] & 0x7f) as u64;
    if len == 126 {
        let mut extended = [0_u8; 2];
        stream
            .read_exact(&mut extended)
            .map_err(|error| error.to_string())?;
        len = u16::from_be_bytes(extended) as u64;
    } else if len == 127 {
        let mut extended = [0_u8; 8];
        stream
            .read_exact(&mut extended)
            .map_err(|error| error.to_string())?;
        len = u64::from_be_bytes(extended);
    }
    let mut mask = [0_u8; 4];
    if masked {
        stream
            .read_exact(&mut mask)
            .map_err(|error| error.to_string())?;
    }
    let mut payload = vec![0_u8; len as usize];
    stream
        .read_exact(&mut payload)
        .map_err(|error| error.to_string())?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    String::from_utf8(payload)
        .map(Some)
        .map_err(|error| error.to_string())
}

pub(crate) fn write_fake_ws_text(stream: &mut TcpStream, text: &str) -> Result<(), String> {
    let payload = text.as_bytes();
    let mut frame = Vec::new();
    frame.push(0x81);
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame).map_err(|error| error.to_string())
}
