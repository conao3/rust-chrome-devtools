//! Iframe traversal in a real Chrome, when one is installed.

use crate::client::*;
use crate::harness::*;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

pub(crate) struct RealChrome {
    pub(crate) child: Child,
    pub(crate) port: u16,
    pub(crate) profile_dir: PathBuf,
}

impl RealChrome {
    pub(crate) fn find_binary() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("CHROME_DEVTOOLS_TEST_CHROME") {
            return Some(PathBuf::from(path));
        }
        let path_var = std::env::var_os("PATH")?;
        [
            "google-chrome-stable",
            "google-chrome",
            "chromium",
            "chromium-browser",
        ]
        .iter()
        .flat_map(|name| std::env::split_paths(&path_var).map(move |dir| dir.join(name)))
        .find(|candidate| candidate.is_file())
    }

    pub(crate) fn launch(binary: &Path, tag: &str) -> Self {
        let profile_dir = std::env::temp_dir().join(format!(
            "cdt-chrome-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEST_ENV_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&profile_dir);
        fs::create_dir_all(&profile_dir).unwrap();
        let child = Command::new(binary)
            .args([
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--no-first-run",
                "--site-per-process",
                "--no-proxy-server",
                "--host-resolver-rules=MAP crossorigin.test 127.0.0.1",
                "--remote-debugging-port=0",
            ])
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(profile_dir.join("chrome.stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut chrome = Self {
            child,
            port: 0,
            profile_dir,
        };
        let active_port = chrome.profile_dir.join("DevToolsActivePort");
        let stderr_path = chrome.profile_dir.join("chrome.stderr");
        chrome.port = wait_for(
            Duration::from_secs(30),
            || {
                format!(
                    "Chrome did not publish DevToolsActivePort: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                )
            },
            || {
                chrome.assert_alive("publishing DevToolsActivePort");
                fs::read_to_string(&active_port)
                    .ok()?
                    .lines()
                    .next()?
                    .parse::<u16>()
                    .ok()
            },
        );
        let port = chrome.port;
        wait_until(
            Duration::from_secs(60),
            || {
                format!(
                    "Chrome DevTools HTTP did not become ready on port {port}: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                )
            },
            || {
                chrome.assert_alive("serving DevTools HTTP");
                http_get_body(port, "/json/version").contains("200 OK")
                    && http_get_body(port, "/json").contains("\"type\": \"page\"")
            },
        );
        chrome
    }

    pub(crate) fn assert_alive(&mut self, phase: &str) {
        if let Ok(Some(status)) = self.child.try_wait() {
            panic!(
                "Chrome exited with {status} while {phase}: {}",
                self.diagnostics()
            );
        }
    }

    pub(crate) fn diagnostics(&self) -> String {
        let stderr = fs::read_to_string(self.profile_dir.join("chrome.stderr")).unwrap_or_default();
        let version = http_get_body(self.port, "/json/version");
        format!(
            "port={} /json/version={version:?} stderr={stderr}",
            self.port
        )
    }
}

pub(crate) fn http_get_body(port: u16, path: &str) -> String {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return String::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return String::new();
    }
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(bytes) = stream.read(&mut chunk) {
        if bytes == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..bytes]);
    }
    String::from_utf8_lossy(&response).to_string()
}

impl Drop for RealChrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.profile_dir);
    }
}

pub(crate) struct FrameFixtureServer {
    pub(crate) port: u16,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) handle: Option<JoinHandle<()>>,
}

impl FrameFixtureServer {
    pub(crate) fn start(
        label: &'static str,
        cross_origin_url: String,
        log: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_for_thread.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let log = Arc::clone(&log);
                let cross_origin_url = cross_origin_url.clone();
                thread::spawn(move || serve_frame_fixture(stream, label, &cross_origin_url, &log));
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FrameFixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) const FRAME_CHILD_HTML: &str = r#"<!doctype html><body>
<input id="name" oninput="fetch('/report?name=' + encodeURIComponent(this.value))">
<input id="hidden" style="display:none">
<input type="file" id="file" onchange="fetch('/report?file=' + encodeURIComponent(this.files[0].name))">
<button id="go" onclick="fetch('/report?click=go')">go</button>
<iframe id="nested" src="/nested.html" width="300" height="80"></iframe>
</body>"#;

pub(crate) const FRAME_NESTED_HTML: &str = r#"<!doctype html><body>
<input id="deep" oninput="fetch('/report?deep=' + encodeURIComponent(this.value))">
</body>"#;

pub(crate) fn serve_frame_fixture(
    mut stream: TcpStream,
    label: &str,
    cross_origin_url: &str,
    log: &Mutex<Vec<String>>,
) {
    let mut buffer = [0u8; 4096];
    let bytes = stream.read(&mut buffer).unwrap_or(0);
    let request = String::from_utf8_lossy(&buffer[..bytes]).to_string();
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let body = if let Some(entry) = path.strip_prefix("/report?") {
        log.lock().unwrap().push(format!("{label}:{entry}"));
        String::new()
    } else if path == "/nested.html" {
        FRAME_NESTED_HTML.to_string()
    } else if path == "/child.html" {
        FRAME_CHILD_HTML.to_string()
    } else {
        format!(
            r#"<!doctype html><body><h1>parent</h1>
<input id="top" oninput="fetch('/report?top=' + encodeURIComponent(this.value))">
<iframe id="same" src="/child.html" style="position:absolute;left:60px;top:300px;width:400px;height:200px;border:3px solid red;padding:5px"></iframe>
<iframe id="cross" src="{cross_origin_url}/child.html" style="position:absolute;left:60px;top:800px;width:400px;height:200px"></iframe>
</body>"#
        )
    };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

pub(crate) fn tool_error_text(response: &serde_json::Value) -> String {
    assert_eq!(
        response["result"]["isError"],
        serde_json::json!(true),
        "expected a tool error: {response}"
    );
    content_text(response).to_string()
}

pub(crate) fn wait_for_log(log: &Mutex<Vec<String>>, expected: &str) {
    wait_until(
        Duration::from_secs(10),
        || format!("log never contained {expected}: {:?}", log.lock().unwrap()),
        || log.lock().unwrap().iter().any(|entry| entry == expected),
    );
}

pub(crate) fn retry_tool(
    stream: &mut UnixStream,
    first_id: u64,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let mut ids = first_id..;
    let last = Mutex::new(serde_json::Value::Null);
    wait_for(
        Duration::from_secs(10),
        || format!("{name} kept failing: {}", last.lock().unwrap()),
        || {
            let response = tool_call(stream, ids.next()?, name, arguments.clone());
            if response["result"]["isError"] != serde_json::json!(true) {
                return Some(response);
            }
            *last.lock().unwrap() = response;
            None
        },
    )
}

#[test]
fn iframe_elements_are_reachable_with_the_frame_separator() {
    let Some(binary) = RealChrome::find_binary() else {
        eprintln!("skipping: no Chrome binary (set CHROME_DEVTOOLS_TEST_CHROME)");
        return;
    };
    let chrome = RealChrome::launch(&binary, "frames");
    let log = Arc::new(Mutex::new(Vec::new()));
    let cross_server = FrameFixtureServer::start("cross", String::new(), Arc::clone(&log));
    let cross_origin_url = format!("http://crossorigin.test:{}", cross_server.port);
    let parent_server = FrameFixtureServer::start("same", cross_origin_url, Arc::clone(&log));

    let mut env = TestEnv::new("frames");
    env.use_devtools_port(chrome.port);
    env.start_daemon();
    let session = env.create_session();
    let mut stream = env.connect();
    bind_stream(&mut stream, &session);

    let parent_url = format!("http://127.0.0.1:{}/", parent_server.port);
    let navigated = tool_call(
        &mut stream,
        400,
        "goto",
        serde_json::json!({"url": parent_url, "waitSelector": "iframe#cross"}),
    );
    assert!(
        content_text(&navigated).contains("navigated to"),
        "response: {navigated}"
    );

    retry_tool(
        &mut stream,
        410,
        "type_into",
        serde_json::json!({"selector": "iframe#same >>> #name", "text": "same-origin"}),
    );
    wait_for_log(&log, "same:name=same-origin");

    retry_tool(
        &mut stream,
        430,
        "type_into",
        serde_json::json!({"selector": "iframe#cross >>> #name", "text": "cross-origin"}),
    );
    wait_for_log(&log, "cross:name=cross-origin");

    retry_tool(
        &mut stream,
        450,
        "type_into",
        serde_json::json!({"selector": "iframe#cross >>> iframe#nested >>> #deep", "text": "nested"}),
    );
    wait_for_log(&log, "cross:deep=nested");

    let upload = env.home.join("upload.txt");
    fs::write(&upload, "attachment").unwrap();
    for (id, selector, label) in [
        (470, "iframe#same >>> #file", "same"),
        (471, "iframe#cross >>> #file", "cross"),
    ] {
        let response = tool_call(
            &mut stream,
            id,
            "set_file_input",
            serde_json::json!({"selector": selector, "filePaths": [upload.to_str().unwrap()]}),
        );
        assert!(
            content_text(&response).contains("attached 1 file(s)"),
            "response: {response}"
        );
        wait_for_log(&log, &format!("{label}:file=upload.txt"));
    }

    for (id, selector, label) in [
        (480, "iframe#same >>> #go", "same"),
        (481, "iframe#cross >>> #go", "cross"),
    ] {
        let response = tool_call(
            &mut stream,
            id,
            "click_selector",
            serde_json::json!({"selector": selector}),
        );
        assert!(
            content_text(&response).contains("clicked"),
            "response: {response}"
        );
        wait_for_log(&log, &format!("{label}:click=go"));
    }

    let missing_frame = tool_error_text(&tool_call(
        &mut stream,
        490,
        "type_into",
        serde_json::json!({"selector": "iframe#nosuch >>> #name", "text": "x"}),
    ));
    assert!(
        missing_frame.contains("no iframe matches selector: iframe#nosuch")
            && missing_frame.contains("top frame")
            && missing_frame.contains("iframes here: iframe#same, iframe#cross"),
        "message: {missing_frame}"
    );

    let missing_element = tool_error_text(&tool_call(
        &mut stream,
        491,
        "click_selector",
        serde_json::json!({"selector": "iframe#same >>> #nosuch"}),
    ));
    assert!(
        missing_element.contains("no element matches selector: #nosuch")
            && missing_element.contains("frame iframe#same")
            && missing_element.contains(&format!(
                "http://127.0.0.1:{}/child.html",
                parent_server.port
            )),
        "message: {missing_element}"
    );

    let hidden = tool_error_text(&tool_call(
        &mut stream,
        492,
        "type_into",
        serde_json::json!({"selector": "iframe#cross >>> #hidden", "text": "x"}),
    ));
    assert!(
        hidden.contains("could not focus selector")
            && hidden.contains("matched <input>, hidden")
            && hidden.contains("frame iframe#cross"),
        "message: {hidden}"
    );

    let not_iframe = tool_error_text(&tool_call(
        &mut stream,
        493,
        "type_into",
        serde_json::json!({"selector": "h1 >>> #name", "text": "x"}),
    ));
    assert!(
        not_iframe.contains("matches <h1>, not an iframe"),
        "message: {not_iframe}"
    );

    let top = tool_call(
        &mut stream,
        494,
        "type_into",
        serde_json::json!({"selector": "#top", "text": "top-level"}),
    );
    assert!(
        content_text(&top).contains("typed 9 char(s)"),
        "response: {top}"
    );
    wait_for_log(&log, "same:top=top-level");
}
