//! The CDP client and the tools built on it.

use crate::cdp::*;
use crate::router::*;
use std::env;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

#[test]
fn allowed_input_path_requires_an_existing_file_under_home_or_temp() {
    let dir = std::env::temp_dir().join(format!("cdt-input-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("resume.pdf");
    std::fs::write(&file, b"%PDF-1.7\n").unwrap();

    let resolved = crate::cdp::allowed_input_path(&file).unwrap();
    assert!(resolved.is_absolute());

    assert!(crate::cdp::allowed_input_path(std::path::Path::new("resume.pdf")).is_err());
    assert!(crate::cdp::allowed_input_path(&dir).is_err());
    assert!(crate::cdp::allowed_input_path(std::path::Path::new("/etc/hosts")).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parse_cdp_value_reads_deeply_nested_json() {
    // serde_json stops at 128 levels of nesting by default. CDP responses from pages with deep DOMs
    // exceed that, so check they can be read with the limit lifted.
    let depth = 512;
    let mut text = String::new();
    for _ in 0..depth {
        text.push('[');
    }
    for _ in 0..depth {
        text.push(']');
    }

    let value = crate::cdp::parse_cdp_value(&text, "test payload").unwrap();

    let mut current = &value;
    let mut nesting = 1;
    while let Some(inner) = current.as_array().and_then(|items| items.first()) {
        nesting += 1;
        current = inner;
    }
    assert_eq!(nesting, depth);
}

#[test]
fn parse_cdp_value_reports_what_failed() {
    let error = crate::cdp::parse_cdp_value("{", "CDP response").unwrap_err();
    assert!(
        error.starts_with("failed to parse CDP response: "),
        "{error}"
    );
}

#[test]
fn dialog_accepts_only_navigation_and_alerts() {
    // beforeunload is let through because the agent triggered it intending to navigate. alert has
    // no option other than closing. confirm / prompt can change page state, so they are not
    // accepted.
    assert!(crate::cdp::dialog_accepts("beforeunload"));
    assert!(crate::cdp::dialog_accepts("alert"));
    assert!(!crate::cdp::dialog_accepts("confirm"));
    assert!(!crate::cdp::dialog_accepts("prompt"));
    assert!(!crate::cdp::dialog_accepts("unknown"));
}

#[test]
fn label_matches_normalizes_case_and_whitespace() {
    assert!(label_matches("  Sign   In ", "sign in", false));
    assert!(label_matches("Sign in", "SIGN", false));
    assert!(!label_matches("Sign in", "sign in now", false));
    assert!(label_matches("Sign in", "sign in", true));
    assert!(!label_matches("Sign in", "sign", true));
}

#[test]
fn format_clickable_includes_kind_label_href_and_disabled() {
    let link = serde_json::json!({"tag": "a", "type": "", "label": "Pricing", "href": "/pricing", "disabled": false});
    assert_eq!(format_clickable(0, &link), "1. [a] \"Pricing\" -> /pricing");
    let submit = serde_json::json!({"tag": "input", "type": "submit", "label": "Send", "href": "", "disabled": true});
    assert_eq!(
        format_clickable(2, &submit),
        "3. [input type=submit] \"Send\" (disabled)"
    );
}

#[test]
fn encode_new_target_url_keeps_structure_and_encodes_breakers() {
    assert_eq!(encode_new_target_url("about:blank"), "about:blank");
    assert_eq!(
        encode_new_target_url("https://example.com/a b?x=1&y=2#frag"),
        "https://example.com/a%20b?x=1&y=2%23frag"
    );
}

#[test]
fn parse_new_target_reads_id_url_and_title() {
    let response =
        r#"{"id":"ABC123","type":"page","title":"Example","url":"https://example.com/"}"#;
    assert_eq!(
        parse_new_target(response).unwrap(),
        (
            "ABC123".to_string(),
            "https://example.com/".to_string(),
            "Example".to_string()
        )
    );
    assert!(parse_new_target("{}").is_err());
}

#[test]
fn evaluate_function_expression_wraps_the_source_like_chrome_devtools_mcp() {
    let expression = evaluate_function_expression("() => 1; \n");
    assert!(
        expression.contains("const __cdtFn = (\n() => 1\n);"),
        "{expression}"
    );
    assert!(expression.contains("JSON.stringify(await __cdtFn())"));
    // A trailing line comment stays inside the parentheses' own line.
    let commented = evaluate_function_expression("() => 2 // two");
    assert!(commented.contains("(\n() => 2 // two\n)"), "{commented}");
}

#[test]
fn stringify_primitive_matches_json_stringify() {
    let undefined = serde_json::json!({"type": "undefined"});
    assert_eq!(stringify_primitive(&undefined).unwrap(), None);
    let text = serde_json::json!({"type": "string", "value": "a\"b"});
    assert_eq!(stringify_primitive(&text).unwrap().unwrap(), r#""a\"b""#);
    let number = serde_json::json!({"type": "number", "value": 3});
    assert_eq!(stringify_primitive(&number).unwrap().unwrap(), "3");
    let nan = serde_json::json!({"type": "number", "unserializableValue": "NaN"});
    assert_eq!(stringify_primitive(&nan).unwrap().unwrap(), "null");
    let null = serde_json::json!({"type": "object", "subtype": "null", "value": null});
    assert_eq!(stringify_primitive(&null).unwrap().unwrap(), "null");
    let bigint = serde_json::json!({"type": "bigint", "unserializableValue": "5n"});
    assert!(stringify_primitive(&bigint).is_err());
}

#[test]
fn allowed_output_path_and_save_script_output_reject_symlinks_and_non_regular_files() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = env::temp_dir().join(format!("cdt-out-sec-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let victim = root.join("victim.txt");
    std::fs::write(&victim, "original").unwrap();

    let png_link = root.join("shot.png");
    std::os::unix::fs::symlink(&victim, &png_link).unwrap();
    let err = allowed_output_path(&png_link, "screenshot_quiet").unwrap_err();
    assert!(err.contains("symbolic link"), "{err}");

    let subdir = root.join("subdir");
    std::fs::create_dir_all(&subdir).unwrap();
    let dir_err = allowed_output_path(&subdir, "print_pdf_quiet").unwrap_err();
    assert!(dir_err.contains("regular file"), "{dir_err}");

    let json_link = root.join("result.json");
    std::os::unix::fs::symlink(&victim, &json_link).unwrap();
    let raw_input = root.join("result.txt");
    let script_err = save_script_output(&raw_input, "{\"ok\":true}").unwrap_err();
    assert!(script_err.contains("symbolic link"), "{script_err}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");

    let valid_raw = root.join("clean.txt");
    let saved = save_script_output(&valid_raw, "{\"ok\":true}").unwrap();
    let expected = std::fs::canonicalize(&root).unwrap().join("clean.json");
    assert_eq!(saved, expected);
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "{\"ok\":true}");

    let _ = std::fs::remove_dir_all(&root);
}

pub(crate) fn build_server_ws_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(10 + payload.len());
    frame.push((if fin { 0x80 } else { 0 }) | (opcode & 0x0f));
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
    frame
}

pub(crate) fn read_masked_client_ws_frame(stream: &mut std::net::TcpStream) -> (u8, Vec<u8>) {
    use std::io::Read;
    let mut head = [0_u8; 2];
    stream.read_exact(&mut head).unwrap();
    assert_ne!(head[1] & 0x80, 0, "client frame must be masked");
    let opcode = head[0] & 0x0f;
    let mut len = (head[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0_u8; 2];
        stream.read_exact(&mut ext).unwrap();
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0_u8; 8];
        stream.read_exact(&mut ext).unwrap();
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0_u8; 4];
    stream.read_exact(&mut mask).unwrap();
    let mut payload = vec![0_u8; len];
    stream.read_exact(&mut payload).unwrap();
    for (idx, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[idx % 4];
    }
    (opcode, payload)
}

pub(crate) fn read_http_headers(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 256];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "unexpected EOF reading handshake");
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(buf).unwrap()
}

#[test]
fn parse_cdp_value_accepts_deep_dom_and_rejects_excessive_nesting() {
    let deep = format!("{}0{}", "[".repeat(512), "]".repeat(512));
    assert!(parse_cdp_value(&deep, "deep JSON").is_ok());

    let brackets_in_string = format!(r#"{{"s":"{}"}}"#, "[".repeat(10_000));
    assert!(parse_cdp_value(&brackets_in_string, "string brackets").is_ok());

    let too_deep = format!("{}0{}", "[".repeat(10_000), "]".repeat(10_000));
    let err = parse_cdp_value(&too_deep, "pathological JSON").unwrap_err();
    assert!(err.contains("nesting depth exceeds"), "{err}");
}

#[test]
fn read_bounded_line_and_cdp_size_guards_reject_oversized_inputs() {
    let mut ok_reader = std::io::Cursor::new(b"hello\nworld\n".to_vec());
    let mut out = String::new();
    assert_eq!(
        read_bounded_line(&mut ok_reader, &mut out, 6, "test").unwrap(),
        6
    );
    assert_eq!(out, "hello\n");

    let mut unbounded = std::io::Cursor::new(vec![b'a'; 128]);
    let mut out = String::new();
    let err = read_bounded_line(&mut unbounded, &mut out, 32, "client line").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("exceeds maximum line length"));

    // Oversized HTTP Content-Length is rejected before allocating.
    let http_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_server = std::thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _) = http_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 999999999999\r\nConnection: close\r\n\r\n",
        );
    });
    let http_err = http_request(http_port, "GET", "/json").unwrap_err();
    assert!(
        http_err.contains("DevTools HTTP body exceeds"),
        "{http_err}"
    );
    http_server.join().unwrap();

    // Oversized WebSocket 64-bit length header (u64::MAX) is rejected immediately.
    let ws_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let ws_server = std::thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _) = ws_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        let mut response =
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                .to_vec();
        response.push(0x81);
        response.push(127);
        response.extend_from_slice(&u64::MAX.to_be_bytes());
        stream.write_all(&response).unwrap();
    });
    let mut client = CdpClient::connect(ws_port, "/devtools/page/1").unwrap();
    let ws_err = client.read_text_deadline().unwrap_err();
    assert!(ws_err.contains("CDP WebSocket frame exceeds"), "{ws_err}");
    ws_server.join().unwrap();
}

#[test]
fn cdp_websocket_preserves_handshake_overread_handles_fragments_ping_and_midframe_timeouts() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req_headers = read_http_headers(&mut stream);
        assert!(
            !req_headers.contains("dGhlIHNhbXBsZSBub25jZQ=="),
            "must not use static RFC sample key: {req_headers}"
        );

        // 1. Send 101 handshake AND an immediate event frame in the exact same write_all.
        let mut first_packet =
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\n\r\n"
                .to_vec();
        first_packet.extend_from_slice(&build_server_ws_frame(
            true,
            0x1,
            br#"{"method":"Page.domContentEventFired"}"#,
        ));
        stream.write_all(&first_packet).unwrap();

        // 2. Read client's CDP request (id=1) and send fragmented response interleaved with Ping and Pong.
        let (opcode, req_bytes) = read_masked_client_ws_frame(&mut stream);
        assert_eq!(opcode, 0x1);
        let req: serde_json::Value =
            serde_json::from_str(&String::from_utf8(req_bytes).unwrap()).unwrap();
        assert_eq!(req["id"], 1);

        let full_reply = br#"{"id":1,"result":{"fragmented":"ok"}}"#;
        let split = full_reply.len() / 2;
        stream
            .write_all(&build_server_ws_frame(false, 0x1, &full_reply[..split]))
            .unwrap();
        // Interleaved Ping frame while fragmented message is in flight.
        stream
            .write_all(&build_server_ws_frame(true, 0x9, b"ping-token"))
            .unwrap();
        let (pong_opcode, pong_payload) = read_masked_client_ws_frame(&mut stream);
        assert_eq!(pong_opcode, 0xA);
        assert_eq!(pong_payload, b"ping-token");
        // Interleaved Pong frame (must be ignored).
        stream
            .write_all(&build_server_ws_frame(true, 0xA, b"unsolicited"))
            .unwrap();
        // Final continuation frame.
        stream
            .write_all(&build_server_ws_frame(true, 0x0, &full_reply[split..]))
            .unwrap();

        // 3. Send a frame split across a pause longer than the client's 80ms poll read timeout.
        let delayed = build_server_ws_frame(true, 0x1, br#"{"method":"Page.loadEventFired"}"#);
        stream.write_all(&delayed[..4]).unwrap();
        stream.flush().unwrap();
        std::thread::sleep(Duration::from_millis(160));
        stream.write_all(&delayed[4..]).unwrap();
        stream.flush().unwrap();
    });

    let mut client = CdpClient::connect(port, "/devtools/page/1").unwrap();
    // Over-read frame attached to 101 handshake arrives intact.
    assert_eq!(
        client.read_text_deadline().unwrap().as_deref(),
        Some(r#"{"method":"Page.domContentEventFired"}"#)
    );
    // Fragmented response with interleaved Ping/Pong succeeds.
    let reply = client
        .call(serde_json::json!({"method": "Runtime.enable"}))
        .unwrap();
    assert_eq!(reply["result"]["fragmented"], "ok");

    // Partial frame paused across a read timeout stays buffered and completes cleanly.
    client.set_read_timeout(Duration::from_millis(80)).unwrap();
    assert_eq!(client.read_text_deadline().unwrap(), None);
    client
        .set_read_timeout(Duration::from_millis(1000))
        .unwrap();
    let completed = client.read_text_deadline().unwrap().unwrap();
    assert_eq!(completed, r#"{"method":"Page.loadEventFired"}"#);

    server.join().unwrap();
}

#[test]
fn cdp_call_enforces_overall_deadline_under_steady_event_flood_and_checks_upgrade_header() {
    use std::io::Write;
    let bad_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_port = bad_listener.local_addr().unwrap().port();
    let bad_server = std::thread::spawn(move || {
        let (mut stream, _) = bad_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        let _ =
            stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\n");
    });
    let err = match CdpClient::connect(bad_port, "/devtools/page/1") {
        Ok(_) => panic!("expected missing Upgrade header to fail"),
        Err(error) => error,
    };
    assert!(err.contains("missing Upgrade: websocket"), "{err}");
    bad_server.join().unwrap();

    let flood_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let flood_port = flood_listener.local_addr().unwrap().port();
    let flood_server = std::thread::spawn(move || {
        let (mut stream, _) = flood_listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();
        let _ = read_masked_client_ws_frame(&mut stream);
        let event = build_server_ws_frame(true, 0x1, br#"{"method":"Network.dataReceived"}"#);
        for _ in 0..30 {
            if stream.write_all(&event).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let mut client = CdpClient::connect(flood_port, "/devtools/page/1").unwrap();
    client.set_read_timeout(Duration::from_millis(150)).unwrap();
    let started = std::time::Instant::now();
    let call_err = client
        .call(serde_json::json!({"method": "Page.enable"}))
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "elapsed: {:?}",
        started.elapsed()
    );
    assert!(
        call_err.starts_with("failed to read CDP WebSocket frame:"),
        "{call_err}"
    );
    flood_server.join().unwrap();

    // Verify random masks and keys are non-constant.
    let masks: std::collections::HashSet<[u8; 4]> = (0..8)
        .map(|_| {
            let encoded = encode_ws_client_frame(0x81, b"hi");
            [encoded[2], encoded[3], encoded[4], encoded[5]]
        })
        .collect();
    assert!(masks.len() > 1, "expected randomized masks, got {masks:?}");
    assert_ne!(generate_ws_key(), generate_ws_key());
}

#[test]
fn wrap_boolean_expression_and_click_text_guard_handle_comments_and_dom_shifts() {
    let wrapped_comment = wrap_boolean_expression("window.__ready // trailing line comment");
    assert_eq!(
        wrapped_comment,
        "!!(\nwindow.__ready // trailing line comment\n)"
    );
    let wrapped_semi = wrap_boolean_expression("window.__ready;  \n");
    assert_eq!(wrapped_semi, "!!(\nwindow.__ready\n)");

    assert_eq!(select_all_modifiers_for_os("macos"), 4);
    assert_eq!(select_all_modifiers_for_os("linux"), 2);

    // Verify click_text TOCTOU guard rejects mutated labels and newly disabled elements.
    let ok_point =
        serde_json::json!({"x": 12.0, "y": 34.0, "label": "  Submit  Order ", "disabled": false});
    assert_eq!(
        verify_clicked_candidate(0, "Submit Order", &ok_point).unwrap(),
        (12.0, 34.0)
    );

    let shifted_point =
        serde_json::json!({"x": 12.0, "y": 34.0, "label": "Delete Account", "disabled": false});
    let shift_err = verify_clicked_candidate(0, "Submit Order", &shifted_point).unwrap_err();
    assert!(
        shift_err.contains("changed from \"Submit Order\" to \"Delete Account\""),
        "{shift_err}"
    );

    let disabled_point =
        serde_json::json!({"x": 12.0, "y": 34.0, "label": "Submit Order", "disabled": true});
    let dis_err = verify_clicked_candidate(0, "Submit Order", &disabled_point).unwrap_err();
    assert!(dis_err.contains("became disabled"), "{dis_err}");

    // End-to-end wait_for_js with `// comment` and click_text DOM mutation over local fake CDP.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let clicked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let clicked_server = std::sync::Arc::clone(&clicked);
    let server = std::thread::spawn(move || {
        use std::io::Write;
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_headers(&mut stream);
            if req.starts_with("GET /json ") {
                let body = format!(
                    r#"[{{"id":"T1","type":"page","url":"https://example.com","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/T1"}}]"#
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            } else if req.contains("Upgrade: websocket") {
                stream
                    .write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                    )
                    .unwrap();
                let mut eval_step = 0usize;
                while let Ok(mut head) = {
                    use std::io::Read;
                    let mut h = [0_u8; 2];
                    stream.read_exact(&mut h).map(|_| h)
                } {
                    use std::io::Read;
                    let mut len = (head[1] & 0x7f) as usize;
                    if len == 126 {
                        let mut ext = [0_u8; 2];
                        stream.read_exact(&mut ext).unwrap();
                        len = u16::from_be_bytes(ext) as usize;
                    } else if len == 127 {
                        let mut ext = [0_u8; 8];
                        stream.read_exact(&mut ext).unwrap();
                        len = u64::from_be_bytes(ext) as usize;
                    }
                    let mut mask = [0_u8; 4];
                    stream.read_exact(&mut mask).unwrap();
                    let mut payload = vec![0_u8; len];
                    stream.read_exact(&mut payload).unwrap();
                    for (i, b) in payload.iter_mut().enumerate() {
                        *b ^= mask[i % 4];
                    }
                    let _ = &mut head;
                    let msg: serde_json::Value =
                        serde_json::from_str(&String::from_utf8(payload).unwrap()).unwrap();
                    let id = msg["id"].as_i64().unwrap();
                    let method = msg["method"].as_str().unwrap_or("");
                    if method == "Input.dispatchMouseEvent" {
                        clicked_server.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    let expr = msg["params"]["expression"].as_str().unwrap_or("");
                    let value = if expr.contains("// comment") {
                        assert!(
                            expr.contains("!!(\nwindow.__ready // comment\n)"),
                            "unexpected wrapped expr: {expr}"
                        );
                        serde_json::json!(true)
                    } else if eval_step == 0 {
                        eval_step += 1;
                        serde_json::json!([{"tag": "button", "type": "", "label": "Save", "href": "", "disabled": false}])
                    } else {
                        serde_json::json!({"x": 20.0, "y": 20.0, "label": "Cancel", "disabled": false})
                    };
                    let resp = serde_json::json!({
                        "id": id,
                        "result": { "result": { "type": "object", "value": value } }
                    });
                    stream
                        .write_all(&build_server_ws_frame(
                            true,
                            0x1,
                            resp.to_string().as_bytes(),
                        ))
                        .unwrap();
                }
            }
        }
    });

    wait_for_js(
        port,
        "T1",
        "window.__ready // comment",
        Duration::from_secs(2),
        Duration::from_millis(20),
    )
    .unwrap();

    let click_err = click_text(port, "T1", "Save", true, None).unwrap_err();
    assert!(
        click_err.contains("changed from \"Save\" to \"Cancel\""),
        "{click_err}"
    );
    assert!(
        !clicked.load(std::sync::atomic::Ordering::SeqCst),
        "must not dispatch mouse click when target element changed"
    );
    server.join().unwrap();
}

#[test]
fn cdp_websocket_handles_16bit_and_64bit_extended_frames_in_both_directions() {
    use crate::cdp::CdpClient;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_16 = "x".repeat(4_096);
    let payload_64 = "y".repeat(70_000);
    let expected_16 = payload_16.clone();
    let expected_64 = payload_64.clone();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_headers(&mut stream);
        assert!(req.contains("Upgrade: websocket"), "{req}");
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();

        for expected_tag in [&expected_16, &expected_64] {
            let mut head = [0_u8; 2];
            stream.read_exact(&mut head).unwrap();
            assert_eq!(head[0], 0x81);
            assert_ne!(head[1] & 0x80, 0, "client frame must be masked");
            let len_code = head[1] & 0x7f;
            let len = if len_code == 126 {
                let mut ext = [0_u8; 2];
                stream.read_exact(&mut ext).unwrap();
                u16::from_be_bytes(ext) as usize
            } else if len_code == 127 {
                let mut ext = [0_u8; 8];
                stream.read_exact(&mut ext).unwrap();
                u64::from_be_bytes(ext) as usize
            } else {
                len_code as usize
            };
            if expected_tag.len() > 65_535 {
                assert_eq!(len_code, 127);
            } else {
                assert_eq!(len_code, 126);
            }
            let mut mask = [0_u8; 4];
            stream.read_exact(&mut mask).unwrap();
            let mut data = vec![0_u8; len];
            stream.read_exact(&mut data).unwrap();
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let msg: serde_json::Value =
                serde_json::from_str(&String::from_utf8(data).unwrap()).unwrap();
            assert_eq!(msg["params"]["blob"].as_str().unwrap(), expected_tag);
            let reply = serde_json::json!({
                "id": msg["id"],
                "result": { "echo": expected_tag }
            })
            .to_string();
            stream
                .write_all(&build_server_ws_frame(true, 0x1, reply.as_bytes()))
                .unwrap();
        }
    });

    let mut client = CdpClient::connect(port, "/devtools/page/T1").unwrap();
    let res_16 = client
        .call(serde_json::json!({"method": "Test.echo16", "params": {"blob": payload_16}}))
        .unwrap();
    assert_eq!(res_16["result"]["echo"].as_str().unwrap().len(), 4_096);

    let res_64 = client
        .call(serde_json::json!({"method": "Test.echo64", "params": {"blob": payload_64}}))
        .unwrap();
    assert_eq!(res_64["result"]["echo"].as_str().unwrap().len(), 70_000);
    server.join().unwrap();
}

#[test]
fn frame_locate_and_click_point_traverse_same_origin_and_cross_origin_iframes_on_mock_cdp() {
    use crate::cdp::CdpClient;
    use crate::frame;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let released =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Option<String>, String)>::new()));
    let released_server = std::sync::Arc::clone(&released);

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();

        loop {
            let mut head = [0_u8; 2];
            if stream.read_exact(&mut head).is_err() {
                break;
            }
            if head[0] & 0x0f == 0x8 {
                break;
            }
            let mut len = (head[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0_u8; 2];
                stream.read_exact(&mut ext).unwrap();
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0_u8; 8];
                stream.read_exact(&mut ext).unwrap();
                len = u64::from_be_bytes(ext) as usize;
            }
            let mut mask = [0_u8; 4];
            stream.read_exact(&mut mask).unwrap();
            let mut data = vec![0_u8; len];
            stream.read_exact(&mut data).unwrap();
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let msg: serde_json::Value =
                serde_json::from_str(&String::from_utf8(data).unwrap()).unwrap();
            let id = msg["id"].clone();
            let session_id = msg
                .get("sessionId")
                .and_then(|s| s.as_str())
                .map(str::to_string);
            let method = msg["method"].as_str().unwrap_or("");
            assert_ne!(
                method, "Target.getTargets",
                "enter_frame must not issue unused Target.getTargets"
            );

            let mut reply = match method {
                "Runtime.evaluate" => {
                    let expr = msg["params"]["expression"].as_str().unwrap_or("");
                    let ctx = msg["params"].get("contextId").and_then(|c| c.as_i64());
                    if expr.contains("iframe#same") {
                        assert_eq!(session_id, None);
                        assert_eq!(ctx, None);
                        serde_json::json!({"id": id, "result": {"result": {"objectId": "obj-same-iframe"}}})
                    } else if expr.contains("iframe#oop") {
                        assert_eq!(session_id, None);
                        assert_eq!(ctx, Some(77));
                        serde_json::json!({"id": id, "result": {"result": {"objectId": "obj-oop-iframe"}}})
                    } else if expr.contains("button#pay") {
                        assert_eq!(session_id.as_deref(), Some("oop-sess-1"));
                        assert_eq!(ctx, None);
                        serde_json::json!({"id": id, "result": {"result": {"objectId": "obj-pay-btn"}}})
                    } else {
                        serde_json::json!({"id": id, "result": {"result": {"value": {"url": "https://frame.test/", "iframes": []}}}})
                    }
                }
                "DOM.describeNode" => {
                    let obj = msg["params"]["objectId"].as_str().unwrap_or("");
                    let frame_id = match obj {
                        "obj-same-iframe" => "FRAME_SAME",
                        "obj-oop-iframe" => "FRAME_OOP",
                        other => panic!("unexpected describeNode objectId: {other}"),
                    };
                    serde_json::json!({"id": id, "result": {"node": {"nodeName": "IFRAME", "frameId": frame_id}}})
                }
                "Target.attachToTarget" => {
                    let target = msg["params"]["targetId"].as_str().unwrap_or("");
                    if target == "FRAME_SAME" {
                        serde_json::json!({"id": id, "error": {"code": -32602, "message": "No target with given id found"}})
                    } else if target == "FRAME_OOP" {
                        serde_json::json!({"id": id, "result": {"sessionId": "oop-sess-1"}})
                    } else {
                        panic!("unexpected attachToTarget: {target}");
                    }
                }
                "Page.createIsolatedWorld" => {
                    assert_eq!(msg["params"]["frameId"], "FRAME_SAME");
                    serde_json::json!({"id": id, "result": {"executionContextId": 77}})
                }
                "Runtime.callFunctionOn" => {
                    let obj = msg["params"]["objectId"].as_str().unwrap_or("");
                    let decl = msg["params"]["functionDeclaration"].as_str().unwrap_or("");
                    let val = if decl.contains("scrollIntoView") {
                        serde_json::Value::Null
                    } else if decl.contains("clientLeft") {
                        match obj {
                            "obj-same-iframe" => serde_json::json!({"x": 10.0, "y": 20.0}),
                            "obj-oop-iframe" => serde_json::json!({"x": 30.0, "y": 40.0}),
                            other => panic!("unexpected hop origin objectId: {other}"),
                        }
                    } else {
                        assert_eq!(obj, "obj-pay-btn");
                        assert_eq!(session_id.as_deref(), Some("oop-sess-1"));
                        serde_json::json!({"x": 5.0, "y": 8.0})
                    };
                    serde_json::json!({"id": id, "result": {"result": {"value": val}}})
                }
                "Runtime.releaseObject" => {
                    let obj = msg["params"]["objectId"].as_str().unwrap_or("").to_string();
                    released_server
                        .lock()
                        .unwrap()
                        .push((session_id.clone(), obj));
                    serde_json::json!({"id": id, "result": {}})
                }
                other => panic!("unexpected CDP method in frame test: {other}"),
            };
            if let Some(sid) = session_id {
                reply["sessionId"] = serde_json::Value::String(sid);
            }
            stream
                .write_all(&build_server_ws_frame(
                    true,
                    0x1,
                    reply.to_string().as_bytes(),
                ))
                .unwrap();
        }
    });

    let mut client = CdpClient::connect(port, "/devtools/page/T_FRAME").unwrap();
    let located = frame::locate(&mut client, "iframe#same >>> iframe#oop >>> button#pay").unwrap();
    let (x, y) = frame::click_point(&mut client, &located).unwrap();
    // Top viewport coordinates = same-origin iframe (10, 20) + OOP iframe (30, 40) + button center (5, 8).
    assert_eq!((x, y), (45.0, 68.0));
    located.release(&mut client);
    drop(client);
    server.join().unwrap();

    let released_items = released.lock().unwrap().clone();
    assert_eq!(
        released_items,
        vec![
            (None, "obj-same-iframe".to_string()),
            (None, "obj-oop-iframe".to_string()),
            (Some("oop-sess-1".to_string()), "obj-pay-btn".to_string()),
        ]
    );
}
