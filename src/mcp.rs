//! A multiplexed JSON-RPC connection to one chrome-devtools-mcp process.
//!
//! Every caller writes its request under a short stdin lock and waits on its own channel; one
//! reader thread routes each response to the caller whose id it carries.
//!
//! chrome-devtools-mcp runs page tools (`concurrency: 'page'`) on a queue per page, so they run
//! concurrently across pages, and every other tool on its context queue, which waits for all page
//! queues. The connection mirrors that with a read-write gate (page tools read, the rest write)
//! and starts a request's timeout once the gate admits it, so time spent waiting behind another
//! session's tool never counts against a request.

use crate::router::{
    MAX_MCP_LINE_BYTES, extract_jsonrpc_id, extract_jsonrpc_id_value, json_has_method,
    json_method_starts_with, read_bounded_line, rewrite_jsonrpc_id, roots_list_response,
    write_json_line,
};
use std::collections::HashMap;
use std::io::BufRead;
use std::io::Write;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(crate) const TIMEOUT_MESSAGE: &str = "MCP request timed out";
pub(crate) const GATE_TIMEOUT_MESSAGE: &str = "MCP queue wait timed out";
pub(crate) const STALLED_MESSAGE: &str = "chrome-devtools-mcp queue stalled";
pub(crate) const CLOSED_MESSAGE: &str = "chrome-devtools-mcp closed stdout before responding";
#[cfg(test)]
pub(crate) const DEFAULT_GATE_TIMEOUT: Duration = Duration::from_secs(310);
#[cfg(test)]
pub(crate) const DEFAULT_ABANDONED_TIMEOUT: Duration = Duration::from_secs(300);

/// Tool the nix build of chrome-devtools-mcp adds: the page id MCP gave the tab with a CDP target
/// id. It reads MCP's page registry outside every queue.
pub(crate) const PAGE_ID_FOR_TARGET: &str = "page_id_for_target";

/// The queue of each chrome-devtools-mcp tool, generated from the pinned package by
/// `nix/mcp-tool-queues.mjs`. The Nix build of chrome-devtools-mcp fails when the file does not
/// match the package.
const TOOL_QUEUES_JSON: &str = include_str!("../nix/mcp-tool-queues.json");

struct ToolQueues {
    /// Tools declared with `concurrency: 'page'`.
    page: Vec<String>,
    /// Tools declared with `concurrency: 'none'`.
    none: Vec<String>,
}

fn tool_queues() -> &'static ToolQueues {
    static QUEUES: OnceLock<ToolQueues> = OnceLock::new();
    QUEUES.get_or_init(|| {
        let value: serde_json::Value =
            serde_json::from_str(TOOL_QUEUES_JSON).expect("nix/mcp-tool-queues.json is JSON");
        let names = |key: &str| -> Vec<String> {
            value[key]
                .as_array()
                .unwrap_or_else(|| panic!("nix/mcp-tool-queues.json has no {key} list"))
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect()
        };
        ToolQueues {
            page: names("page"),
            none: names("none"),
        }
    })
}

/// A tool from chrome-devtools-mcp's `tools/list`.
pub(crate) struct ToolInfo {
    pub(crate) name: String,
    /// Whether the input schema has a `pageId` property.
    pub(crate) takes_page_id: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Queue {
    /// Protocol requests such as tools/list and unqueued tools.
    None,
    Page,
    Context,
}

pub(crate) fn queue_for(request: &serde_json::Value) -> Queue {
    if request.get("method").and_then(|method| method.as_str()) != Some("tools/call") {
        return Queue::None;
    }
    let name = request
        .pointer("/params/name")
        .and_then(|name| name.as_str())
        .unwrap_or("");
    let queues = tool_queues();
    let listed = |names: &[String]| names.iter().any(|listed| listed == name);
    if name == PAGE_ID_FOR_TARGET || listed(&queues.none) {
        Queue::None
    } else if listed(&queues.page) && request.pointer("/params/arguments/pageId").is_some() {
        // Without a pageId, chrome-devtools-mcp runs a page tool on its context queue.
        Queue::Page
    } else {
        Queue::Context
    }
}

/// Admits requests the way chrome-devtools-mcp's task runner starts them: page requests together,
/// a context request alone, and a waiting context request ahead of later page requests.
#[derive(Default)]
pub(crate) struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    readers: usize,
    writer: bool,
    waiting_writers: usize,
    closed: bool,
}

/// Holds a place in the gate until it is dropped, which happens when MCP answers the request (or
/// the connection closes), not when the caller stops waiting.
pub(crate) struct GateTicket {
    gate: Arc<Gate>,
    queue: Queue,
}

impl Gate {
    pub(crate) fn enter(
        gate: &Arc<Gate>,
        queue: Queue,
        timeout: Duration,
    ) -> Result<GateTicket, &'static str> {
        let mut state = gate.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return Err(CLOSED_MESSAGE);
        }
        match queue {
            Queue::None => {}
            Queue::Page => {
                let deadline = Instant::now() + timeout;
                while !state.closed && (state.writer || state.waiting_writers > 0) {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(GATE_TIMEOUT_MESSAGE);
                    };
                    let (next_state, wait_result) = gate
                        .changed
                        .wait_timeout_while(state, remaining, |s| {
                            !s.closed && (s.writer || s.waiting_writers > 0)
                        })
                        .unwrap_or_else(|p| p.into_inner());
                    state = next_state;
                    if wait_result.timed_out()
                        && !state.closed
                        && (state.writer || state.waiting_writers > 0)
                    {
                        return Err(GATE_TIMEOUT_MESSAGE);
                    }
                }
                if state.closed {
                    return Err(CLOSED_MESSAGE);
                }
                state.readers += 1;
            }
            Queue::Context => {
                state.waiting_writers += 1;
                let deadline = Instant::now() + timeout;
                while !state.closed && (state.writer || state.readers > 0) {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        state.waiting_writers -= 1;
                        gate.changed.notify_all();
                        return Err(GATE_TIMEOUT_MESSAGE);
                    };
                    let (next_state, wait_result) = gate
                        .changed
                        .wait_timeout_while(state, remaining, |s| {
                            !s.closed && (s.writer || s.readers > 0)
                        })
                        .unwrap_or_else(|p| p.into_inner());
                    state = next_state;
                    if wait_result.timed_out()
                        && !state.closed
                        && (state.writer || state.readers > 0)
                    {
                        state.waiting_writers -= 1;
                        gate.changed.notify_all();
                        return Err(GATE_TIMEOUT_MESSAGE);
                    }
                }
                state.waiting_writers -= 1;
                if state.closed {
                    gate.changed.notify_all();
                    return Err(CLOSED_MESSAGE);
                }
                state.writer = true;
            }
        }
        Ok(GateTicket {
            gate: Arc::clone(gate),
            queue,
        })
    }

    pub(crate) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        self.changed.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn snapshot_state(&self) -> (usize, bool, usize, bool) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.readers,
            state.writer,
            state.waiting_writers,
            state.closed,
        )
    }
}

impl Drop for GateTicket {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap_or_else(|p| p.into_inner());
        match self.queue {
            Queue::None => return,
            Queue::Page => state.readers -= 1,
            Queue::Context => state.writer = false,
        }
        self.gate.changed.notify_all();
    }
}

pub(crate) struct McpConnection {
    self_weak: Weak<Self>,
    stdin: Mutex<Box<dyn Write + Send>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<String>>>,
    next_id: AtomicU64,
    closed: AtomicBool,
    stalled: AtomicBool,
    generation: u64,
    gate: Arc<Gate>,
    gate_timeout: Duration,
    abandoned_timeout: Duration,
    tools: OnceLock<Vec<ToolInfo>>,
}

impl McpConnection {
    /// Takes over an initialized MCP stdio pair and starts the reader thread.
    #[cfg(test)]
    pub(crate) fn start(
        stdin: Box<dyn Write + Send>,
        reader: Box<dyn BufRead + Send>,
        generation: u64,
    ) -> Arc<Self> {
        Self::start_with_timeouts(
            stdin,
            reader,
            generation,
            DEFAULT_GATE_TIMEOUT,
            DEFAULT_ABANDONED_TIMEOUT,
        )
    }

    pub(crate) fn start_with_timeouts(
        stdin: Box<dyn Write + Send>,
        reader: Box<dyn BufRead + Send>,
        generation: u64,
        gate_timeout: Duration,
        abandoned_timeout: Duration,
    ) -> Arc<Self> {
        let connection = Arc::new_cyclic(|weak| Self {
            self_weak: weak.clone(),
            stdin: Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(10_000),
            closed: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            generation,
            gate: Arc::default(),
            gate_timeout,
            abandoned_timeout,
            tools: OnceLock::new(),
        });
        let for_reader = Arc::clone(&connection);
        thread::spawn(move || for_reader.read_loop(reader));
        connection
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_stalled(&self) {
        self.stalled.store(true, Ordering::SeqCst);
        self.close_internal();
    }

    fn close_internal(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.gate.close();
        // Dropping the senders wakes every waiting caller with a closed channel.
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }

    /// The tools this MCP process offers. The list is read once per process; a failed read is
    /// retried on the next call.
    pub(crate) fn tools(&self, timeout: Duration) -> Result<&[ToolInfo], String> {
        if let Some(tools) = self.tools.get() {
            return Ok(tools);
        }
        let response = self.call(
            serde_json::json!({"jsonrpc": "2.0", "method": "tools/list", "params": {}}),
            timeout,
        )?;
        let listed = response
            .pointer("/result/tools")
            .and_then(|tools| tools.as_array())
            .ok_or_else(|| format!("unexpected tools/list response: {response}"))?;
        let tools = listed
            .iter()
            .filter_map(|tool| {
                Some(ToolInfo {
                    name: tool.get("name")?.as_str()?.to_string(),
                    takes_page_id: tool.pointer("/inputSchema/properties/pageId").is_some(),
                })
            })
            .collect();
        Ok(self.tools.get_or_init(|| tools))
    }

    pub(crate) fn has_tool(&self, tool: &str, timeout: Duration) -> Result<bool, String> {
        Ok(self.tools(timeout)?.iter().any(|info| info.name == tool))
    }

    fn read_loop(&self, mut reader: Box<dyn BufRead + Send>) {
        let mut buffer = String::new();
        loop {
            buffer.clear();
            match read_bounded_line(&mut *reader, &mut buffer, MAX_MCP_LINE_BYTES, "MCP output") {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    eprintln!("warning: failed to read MCP output: {error}");
                    break;
                }
            }
            let line = buffer.trim_end();
            if line.is_empty() {
                continue;
            }
            self.dispatch(line);
        }
        self.close_internal();
    }

    fn dispatch(&self, line: &str) {
        if json_has_method(line, "roots/list") {
            if let Some(id) = extract_jsonrpc_id(line) {
                if let Err(error) = self.write_line(&roots_list_response(id)) {
                    eprintln!("warning: failed to answer MCP roots/list: {error}");
                }
            }
            return;
        }
        if json_method_starts_with(line, "notifications/") {
            eprintln!("mcp_notification dropped={line}");
            return;
        }
        let Some(id) = extract_jsonrpc_id(line) else {
            eprintln!("mcp_unrouted_line dropped={line}");
            return;
        };
        let sender = self
            .pending
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(&id));
        match sender {
            Some(sender) => {
                let _ = sender.send(line.to_string());
            }
            None => eprintln!(
                "abandoned_response internal_id={id} is_error={}",
                line.contains("\"isError\":true") || line.contains("\"error\"")
            ),
        }
    }

    fn write_line(&self, line: &str) -> Result<(), String> {
        let mut stdin = self
            .stdin
            .lock()
            .map_err(|_| "MCP stdin lock poisoned".to_string())?;
        write_json_line(&mut *stdin, line)
    }

    /// Sends a request whose id is replaced by an internal one and waits for its response line.
    /// The timeout starts once the gate admits the request; a response that arrives after it is
    /// logged and dropped, and frees the request's place in the gate.
    fn exchange(
        &self,
        mut request: serde_json::Value,
        timeout: Duration,
    ) -> Result<String, String> {
        let ticket = match Gate::enter(&self.gate, queue_for(&request), self.gate_timeout) {
            Ok(ticket) => ticket,
            Err(GATE_TIMEOUT_MESSAGE) => {
                self.mark_stalled();
                return Err(GATE_TIMEOUT_MESSAGE.to_string());
            }
            Err(reason) => {
                if self.is_stalled() {
                    return Err(STALLED_MESSAGE.to_string());
                }
                return Err(reason.to_string());
            }
        };
        if self.is_closed() {
            if self.is_stalled() {
                return Err(STALLED_MESSAGE.to_string());
            }
            return Err(CLOSED_MESSAGE.to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        request["jsonrpc"] = serde_json::json!("2.0");
        request["id"] = serde_json::json!(id);
        let (sender, receiver) = mpsc::channel();
        self.pending
            .lock()
            .map_err(|_| "MCP pending map poisoned".to_string())?
            .insert(id, sender);
        if let Err(error) = self.write_line(&request.to_string()) {
            self.forget(id);
            return Err(error);
        }
        match receiver.recv_timeout(timeout) {
            Ok(line) => Ok(line),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // MCP keeps running the tool. Keep its place in the gate until it answers or
                // exceeds the abandoned-request grace timeout, after which the generation is
                // closed as stalled so waiting callers unblock.
                let timed_out_at = Instant::now();
                let abandoned_timeout = self.abandoned_timeout;
                let weak = self.self_weak.clone();
                thread::spawn(move || {
                    match receiver.recv_timeout(abandoned_timeout) {
                        Ok(_) => {
                            eprintln!(
                                "abandoned_response internal_id={id} arrived_after_timeout_ms={} answered=true",
                                timed_out_at.elapsed().as_millis(),
                            );
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            eprintln!(
                                "abandoned_response internal_id={id} arrived_after_timeout_ms={} answered=false",
                                timed_out_at.elapsed().as_millis(),
                            );
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            eprintln!(
                                "warning: abandoned MCP request internal_id={id} still unanswered after {}ms; closing stalled generation",
                                timed_out_at.elapsed().as_millis(),
                            );
                            if let Some(connection) = weak.upgrade() {
                                connection.mark_stalled();
                            }
                        }
                    }
                    drop(ticket);
                });
                Err(TIMEOUT_MESSAGE.to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if self.is_stalled() {
                    Err(STALLED_MESSAGE.to_string())
                } else {
                    Err(CLOSED_MESSAGE.to_string())
                }
            }
        }
    }

    fn forget(&self, id: u64) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&id);
        }
    }

    /// Calls MCP and returns the parsed response.
    pub(crate) fn call(
        &self,
        request: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let line = self.exchange(request, timeout)?;
        serde_json::from_str(&line)
            .map_err(|error| format!("failed to parse MCP response: {error}"))
    }

    /// Forwards a client's JSON-RPC line and returns the response with the client's id restored.
    /// A notification (no id) is written and answers nothing.
    pub(crate) fn forward(&self, line: &str, timeout: Duration) -> Result<Vec<String>, String> {
        let Some(original_id) = extract_jsonrpc_id_value(line) else {
            self.write_line(line)?;
            return Ok(Vec::new());
        };
        let request: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("failed to parse client request: {error}"))?;
        let response = self.exchange(request, timeout)?;
        Ok(vec![rewrite_jsonrpc_id(&response, original_id)?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    /// Starts a connection over a socket pair and returns the far end, which plays the MCP server.
    fn connection() -> (Arc<McpConnection>, BufReader<UnixStream>, UnixStream) {
        let (near, far) = UnixStream::pair().unwrap();
        let connection = McpConnection::start(
            Box::new(near.try_clone().unwrap()),
            Box::new(BufReader::new(near)),
            3,
        );
        (connection, BufReader::new(far.try_clone().unwrap()), far)
    }

    fn read_request(server: &mut BufReader<UnixStream>) -> serde_json::Value {
        let mut line = String::new();
        server.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn deadline() -> Duration {
        Duration::from_secs(5)
    }

    #[test]
    fn responses_reach_their_callers_out_of_order() {
        let (mcp, mut server, mut server_out) = connection();
        let first = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.forward(
                    r#"{"jsonrpc":"2.0","id":"a","method":"tools/call","params":{"name":"take_snapshot","arguments":{"pageId":1}}}"#,
                    deadline(),
                )
            })
        };
        let first_request = read_request(&mut server);
        let second = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.forward(
                    r#"{"jsonrpc":"2.0","id":"b","method":"tools/call","params":{"name":"take_snapshot","arguments":{"pageId":2}}}"#,
                    deadline(),
                )
            })
        };
        let second_request = read_request(&mut server);
        assert_eq!(second_request["params"]["arguments"]["pageId"], 2);
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","method":"notifications/message","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"n":2}}}}"#,
            second_request["id"]
        )
        .unwrap();
        let second = second.join().unwrap().unwrap();
        assert_eq!(second.len(), 1);
        assert!(second[0].contains(r#""id":"b""#) && second[0].contains(r#""n":2"#));
        assert!(!first.is_finished());
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"n":1}}}}"#,
            first_request["id"]
        )
        .unwrap();
        let first = first.join().unwrap().unwrap();
        assert!(first[0].contains(r#""id":"a""#) && first[0].contains(r#""n":1"#));
    }

    #[test]
    fn requests_map_to_chrome_devtools_mcp_queues() {
        let call = |name: &str, arguments: serde_json::Value| {
            queue_for(&serde_json::json!({
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }))
        };
        assert_eq!(
            queue_for(&serde_json::json!({"method": "tools/list"})),
            Queue::None
        );
        assert_eq!(
            call("take_snapshot", serde_json::json!({"pageId": 2})),
            Queue::Page
        );
        assert_eq!(call("take_snapshot", serde_json::json!({})), Queue::Context);
        assert_eq!(
            call("evaluate_script", serde_json::json!({"pageId": 2})),
            Queue::Context
        );
        assert_eq!(call("new_page", serde_json::json!({})), Queue::Context);
        assert_eq!(
            call("get_devtools_comments", serde_json::json!({})),
            Queue::None
        );
        assert_eq!(
            call(PAGE_ID_FOR_TARGET, serde_json::json!({"targetId": "T"})),
            Queue::None
        );
        assert_eq!(
            call("mock_network", serde_json::json!({"pageId": 2})),
            Queue::Page
        );
        assert_eq!(
            call("get_heapsnapshot_summary", serde_json::json!({})),
            Queue::None
        );
    }

    #[test]
    fn a_page_tool_waits_for_a_context_tool_without_losing_its_timeout() {
        let (mcp, mut server, mut server_out) = connection();
        let context = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.call(
                    serde_json::json!({"method": "tools/call", "params": {"name": "evaluate_script", "arguments": {"pageId": 1}}}),
                    deadline(),
                )
            })
        };
        let context_request = read_request(&mut server);
        let page = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.call(
                    serde_json::json!({"method": "tools/call", "params": {"name": "click", "arguments": {"pageId": 2}}}),
                    Duration::from_millis(300),
                )
            })
        };
        // The click waits in the gate longer than its own timeout without being sent.
        thread::sleep(Duration::from_millis(600));
        assert!(!page.is_finished());
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#,
            context_request["id"]
        )
        .unwrap();
        context.join().unwrap().unwrap();
        let page_request = read_request(&mut server);
        assert_eq!(page_request["params"]["name"], "click");
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"clicked":true}}}}"#,
            page_request["id"]
        )
        .unwrap();
        assert_eq!(page.join().unwrap().unwrap()["result"]["clicked"], true);
    }

    #[test]
    fn a_timed_out_context_tool_holds_the_gate_until_mcp_answers() {
        let (mcp, mut server, mut server_out) = connection();
        let error = mcp
            .call(
                serde_json::json!({"method": "tools/call", "params": {"name": "evaluate_script", "arguments": {}}}),
                Duration::from_millis(50),
            )
            .unwrap_err();
        assert_eq!(error, TIMEOUT_MESSAGE);
        let late = read_request(&mut server);
        let page = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.call(
                    serde_json::json!({"method": "tools/call", "params": {"name": "click", "arguments": {"pageId": 2}}}),
                    Duration::from_millis(300),
                )
            })
        };
        thread::sleep(Duration::from_millis(500));
        assert!(!page.is_finished());
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#,
            late["id"]
        )
        .unwrap();
        let page_request = read_request(&mut server);
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"clicked":true}}}}"#,
            page_request["id"]
        )
        .unwrap();
        assert_eq!(page.join().unwrap().unwrap()["result"]["clicked"], true);
    }

    #[test]
    fn roots_list_is_answered_by_the_reader() {
        let (_mcp, mut server, mut server_out) = connection();
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":9,"method":"roots/list"}}"#
        )
        .unwrap();
        let answer = read_request(&mut server);
        assert_eq!(answer["id"], 9);
        assert!(answer["result"]["roots"].is_array());
    }

    #[test]
    fn a_late_response_is_dropped_after_the_timeout() {
        let (mcp, mut server, mut server_out) = connection();
        let error = mcp
            .call(
                serde_json::json!({"method": "tools/list"}),
                Duration::from_millis(50),
            )
            .unwrap_err();
        assert_eq!(error, TIMEOUT_MESSAGE);
        let late = read_request(&mut server);
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#,
            late["id"]
        )
        .unwrap();
        let next = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || mcp.call(serde_json::json!({"method": "tools/list"}), deadline()))
        };
        let request = read_request(&mut server);
        assert_ne!(request["id"], late["id"]);
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"ok":true}}}}"#,
            request["id"]
        )
        .unwrap();
        assert_eq!(next.join().unwrap().unwrap()["result"]["ok"], true);
    }

    #[test]
    fn closing_stdout_fails_waiting_callers() {
        let (mcp, mut server, server_out) = connection();
        let waiting = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || mcp.call(serde_json::json!({"method": "tools/list"}), deadline()))
        };
        read_request(&mut server);
        server_out.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(waiting.join().unwrap().unwrap_err(), CLOSED_MESSAGE);
        assert!(mcp.is_closed());
        assert_eq!(mcp.generation(), 3);
    }

    #[test]
    fn gate_enter_timeout_restores_waiting_writers_count() {
        let gate = Arc::new(Gate::default());
        let page_ticket = Gate::enter(&gate, Queue::Page, Duration::from_secs(1)).unwrap();
        assert_eq!(gate.snapshot_state(), (1, false, 0, false));

        let context_waiter = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || Gate::enter(&gate, Queue::Context, Duration::from_millis(80)))
        };
        thread::sleep(Duration::from_millis(20));
        let page_waiter = {
            let gate = Arc::clone(&gate);
            thread::spawn(move || Gate::enter(&gate, Queue::Page, Duration::from_millis(400)))
        };

        assert_eq!(
            context_waiter.join().unwrap().err(),
            Some(GATE_TIMEOUT_MESSAGE)
        );
        let second_page_ticket = page_waiter.join().unwrap().unwrap();
        assert_eq!(gate.snapshot_state(), (2, false, 0, false));
        drop(second_page_ticket);
        drop(page_ticket);
        assert_eq!(gate.snapshot_state(), (0, false, 0, false));
    }

    #[test]
    fn abandoned_unanswered_tool_closes_stalled_generation_and_wakes_queued_callers() {
        let (near, far) = UnixStream::pair().unwrap();
        let mcp = McpConnection::start_with_timeouts(
            Box::new(near.try_clone().unwrap()),
            Box::new(BufReader::new(near)),
            7,
            Duration::from_secs(2),
            Duration::from_millis(120),
        );
        let mut server = BufReader::new(far.try_clone().unwrap());
        let mut server_out = far;

        let err = mcp
            .call(
                serde_json::json!({
                    "method": "tools/call",
                    "params": {"name": "click", "arguments": {"pageId": 1, "uid": "1_0"}}
                }),
                Duration::from_millis(50),
            )
            .unwrap_err();
        assert_eq!(err, TIMEOUT_MESSAGE);
        let _hung_click = read_request(&mut server);

        // Unqueued probe still succeeds immediately while the page tool remains hung.
        let probe = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || mcp.call(serde_json::json!({"method": "tools/list"}), deadline()))
        };
        let probe_req = read_request(&mut server);
        assert_eq!(probe_req["method"], "tools/list");
        writeln!(
            server_out,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"tools":[]}}}}"#,
            probe_req["id"]
        )
        .unwrap();
        assert!(probe.join().unwrap().is_ok());

        let context_call = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.call(
                    serde_json::json!({
                        "method": "tools/call",
                        "params": {"name": "list_pages", "arguments": {}}
                    }),
                    deadline(),
                )
            })
        };
        let page_call = {
            let mcp = Arc::clone(&mcp);
            thread::spawn(move || {
                mcp.call(
                    serde_json::json!({
                        "method": "tools/call",
                        "params": {"name": "click", "arguments": {"pageId": 2, "uid": "2_0"}}
                    }),
                    deadline(),
                )
            })
        };

        let ctx_err = context_call.join().unwrap().unwrap_err();
        let page_err = page_call.join().unwrap().unwrap_err();
        assert_eq!(ctx_err, STALLED_MESSAGE);
        assert_eq!(page_err, STALLED_MESSAGE);
        assert!(mcp.is_stalled());
        assert!(mcp.is_closed());
    }
}
