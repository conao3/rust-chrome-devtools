//! The DevTools HTTP endpoint and the RFC 6455 WebSocket client.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Value;
use std::fs;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;
use std::time::Instant;

pub(crate) const MAX_CDP_JSON_DEPTH: usize = 2048;

pub(super) fn check_json_depth(text: &str, max_depth: usize) -> Result<(), String> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return Err(format!("JSON nesting depth exceeds limit of {max_depth}"));
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Reads a CDP response into a `Value`. `serde_json` stops at 128 levels of nesting by default, so
/// responses from pages with deep DOMs such as Gmail fail with `recursion limit exceeded`. Bound
/// the maximum nesting depth explicitly before disabling `serde_json`'s 128-level limit so a
/// pathological payload cannot overflow the worker thread stack.
pub(crate) fn parse_cdp_value(text: &str, what: &str) -> Result<Value, String> {
    use serde::Deserialize;

    check_json_depth(text, MAX_CDP_JSON_DEPTH)
        .map_err(|error| format!("failed to parse {what}: {error}"))?;
    let mut deserializer = serde_json::Deserializer::from_str(text);
    deserializer.disable_recursion_limit();
    Value::deserialize(&mut deserializer)
        .map_err(|error| format!("failed to parse {what}: {error}"))
}

pub(crate) const MAX_CDP_MESSAGE_BYTES: usize = 128 * 1024 * 1024;
pub(super) const MAX_HTTP_HEADER_LINE_BYTES: usize = 64 * 1024;
pub(super) const MAX_HTTP_HEADER_LINES: usize = 256;
pub(super) const MAX_WS_HANDSHAKE_BYTES: usize = 64 * 1024;
pub(super) const CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const CDP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn connect_devtools_tcp(port: u16, what: &str) -> Result<TcpStream, String> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&addr, CDP_CONNECT_TIMEOUT)
        .map_err(|error| format!("failed to connect {what}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| format!("failed to configure {what} timeout: {error}"))?;
    stream
        .set_write_timeout(Some(CDP_WRITE_TIMEOUT))
        .map_err(|error| format!("failed to configure {what} write timeout: {error}"))?;
    Ok(stream)
}

pub(super) fn fill_random_bytes(buf: &mut [u8]) {
    if let Ok(mut urandom) = fs::File::open("/dev/urandom") {
        if urandom.read_exact(buf).is_ok() {
            return;
        }
    }
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ (std::process::id() as u64).rotate_left(17)
        ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, std::sync::atomic::Ordering::Relaxed);
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    for byte in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state & 0xff) as u8;
    }
}

pub(crate) fn random_ws_mask() -> [u8; 4] {
    let mut mask = [0_u8; 4];
    fill_random_bytes(&mut mask);
    if mask == [0, 0, 0, 0] {
        mask[0] = 1;
    }
    mask
}

pub(crate) fn generate_ws_key() -> String {
    let mut nonce = [0_u8; 16];
    fill_random_bytes(&mut nonce);
    BASE64_STANDARD.encode(nonce)
}

pub(super) fn http_get(port: u16, path: &str) -> Result<String, String> {
    http_request(port, "GET", path)
}

pub(crate) fn http_request(port: u16, method: &str, path: &str) -> Result<String, String> {
    let mut stream = connect_devtools_tcp(port, "DevTools HTTP")?;
    stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .map_err(|error| format!("failed to request DevTools HTTP: {error}"))?;
    // Chrome may keep the connection open even after sending Connection: close, so an EOF-based
    // read_to_string dies on the read timeout (EAGAIN). Read Content-Length and read exactly that
    // much body.
    let mut reader = BufReader::new(&mut stream);
    let mut status = String::new();
    crate::router::read_bounded_line(
        &mut reader,
        &mut status,
        MAX_HTTP_HEADER_LINE_BYTES,
        "DevTools HTTP status",
    )
    .map_err(|error| format!("failed to read DevTools HTTP status: {error}"))?;
    if !status.starts_with("HTTP/1.1 200") && !status.starts_with("HTTP/1.0 200") {
        return Err(format!("DevTools HTTP returned {}", status.trim_end()));
    }
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;
    loop {
        header_count += 1;
        if header_count > MAX_HTTP_HEADER_LINES {
            return Err("DevTools HTTP returned too many header lines".to_string());
        }
        let mut line = String::new();
        crate::router::read_bounded_line(
            &mut reader,
            &mut line,
            MAX_HTTP_HEADER_LINE_BYTES,
            "DevTools HTTP header",
        )
        .map_err(|error| format!("failed to read DevTools HTTP headers: {error}"))?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, raw_value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let raw_len = raw_value.trim().parse::<u64>().map_err(|_| {
                    format!("invalid DevTools HTTP Content-Length: {}", raw_value.trim())
                })?;
                let parsed = usize::try_from(raw_len)
                    .ok()
                    .filter(|&len| len <= MAX_CDP_MESSAGE_BYTES)
                    .ok_or_else(|| {
                        format!(
                            "DevTools HTTP body exceeds {MAX_CDP_MESSAGE_BYTES} bytes ({raw_len})"
                        )
                    })?;
                content_length = Some(parsed);
            }
        }
    }
    match content_length {
        Some(length) => {
            let mut body = vec![0_u8; length];
            reader
                .read_exact(&mut body)
                .map_err(|error| format!("failed to read DevTools HTTP body: {error}"))?;
            String::from_utf8(body)
                .map_err(|error| format!("DevTools HTTP body is not UTF-8: {error}"))
        }
        None => {
            // No Content-Length (chunked etc. is not expected from DevTools): read bounded until EOF.
            let mut body = Vec::new();
            std::io::Read::take(
                &mut reader,
                (MAX_CDP_MESSAGE_BYTES as u64).saturating_add(1),
            )
            .read_to_end(&mut body)
            .map_err(|error| format!("failed to read DevTools HTTP body: {error}"))?;
            if body.len() > MAX_CDP_MESSAGE_BYTES {
                return Err(format!(
                    "DevTools HTTP body exceeds {MAX_CDP_MESSAGE_BYTES} bytes"
                ));
            }
            String::from_utf8(body)
                .map_err(|error| format!("DevTools HTTP body is not UTF-8: {error}"))
        }
    }
}

pub(super) struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

pub(crate) struct CdpClient {
    stream: TcpStream,
    rx_buf: Vec<u8>,
    fragment_buf: Option<Vec<u8>>,
    call_timeout: Duration,
    next_id: i64,
}

impl CdpClient {
    pub(crate) fn set_read_timeout(&mut self, timeout: Duration) -> Result<(), String> {
        self.call_timeout = timeout;
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(|error| format!("failed to configure DevTools WebSocket timeout: {error}"))
    }

    pub(crate) fn connect(port: u16, path: &str) -> Result<Self, String> {
        let mut stream = connect_devtools_tcp(port, "DevTools WebSocket")?;
        let key = generate_ws_key();
        stream
            .write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
                )
                .as_bytes(),
            )
            .map_err(|error| format!("failed to write DevTools WebSocket handshake: {error}"))?;
        let mut rx_buf = Vec::with_capacity(512);
        let header_end = loop {
            if let Some(pos) = rx_buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos;
            }
            if rx_buf.len() >= MAX_WS_HANDSHAKE_BYTES {
                return Err("DevTools WebSocket handshake headers exceed maximum size".to_string());
            }
            let mut chunk = [0_u8; 1024];
            let max_read = (MAX_WS_HANDSHAKE_BYTES + 4)
                .saturating_sub(rx_buf.len())
                .min(chunk.len());
            let read = stream
                .read(&mut chunk[..max_read])
                .map_err(|error| format!("failed to read DevTools WebSocket handshake: {error}"))?;
            if read == 0 {
                return Err(
                    "failed to read DevTools WebSocket handshake: unexpected EOF".to_string(),
                );
            }
            rx_buf.extend_from_slice(&chunk[..read]);
        };
        let header_text = std::str::from_utf8(&rx_buf[..header_end]).map_err(|error| {
            format!("DevTools WebSocket handshake headers are not UTF-8: {error}")
        })?;
        let mut lines = header_text.split("\r\n");
        let status = lines.next().unwrap_or("");
        if !status.starts_with("HTTP/1.1 101") && !status.starts_with("HTTP/1.0 101") {
            return Err(format!(
                "DevTools WebSocket handshake returned {}",
                status.trim_end()
            ));
        }
        let mut has_upgrade_websocket = false;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("upgrade")
                    && value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
                {
                    has_upgrade_websocket = true;
                }
            }
        }
        if !has_upgrade_websocket {
            return Err(
                "DevTools WebSocket handshake missing Upgrade: websocket header".to_string(),
            );
        }
        // Keep any bytes already received past `\r\n\r\n` so an early WebSocket frame arriving in
        // the same TCP read as the 101 response is preserved intact.
        rx_buf.drain(..header_end + 4);
        Ok(Self {
            stream,
            rx_buf,
            fragment_buf: None,
            call_timeout: Duration::from_secs(10),
            next_id: 1,
        })
    }

    pub(crate) fn call_in(
        &mut self,
        session_id: Option<&str>,
        mut request: Value,
    ) -> Result<Value, String> {
        if let Some(session_id) = session_id {
            request["sessionId"] = serde_json::json!(session_id);
        }
        self.call(request)
    }

    pub(crate) fn call(&mut self, mut request: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = serde_json::json!(id);
        write_ws_text(&mut self.stream, &request.to_string())?;
        let deadline = Instant::now() + self.call_timeout;
        let result = (|| -> Result<Value, String> {
            loop {
                let response = self
                    .read_next_text_frame(Some(deadline), false)?
                    .ok_or_else(|| {
                        format!(
                            "failed to read CDP WebSocket frame: timed out after {}ms waiting for CDP response",
                            self.call_timeout.as_millis()
                        )
                    })?;
                let value = parse_cdp_value(&response, "CDP response")?;
                if value.get("id").and_then(|value| value.as_i64()) == Some(id) {
                    if let Some(error) = value.get("error") {
                        return Err(format!("CDP call failed: {error}"));
                    }
                    return Ok(value);
                }
            }
        })();
        let _ = self.stream.set_read_timeout(Some(self.call_timeout));
        result
    }

    /// Returns `Ok(None)` when the socket read timeout expires while waiting for more bytes.
    /// Partial frame bytes and in-flight fragments stay buffered in `self.rx_buf` / `self.fragment_buf`
    /// so subsequent calls never lose frame alignment.
    pub(crate) fn read_text_deadline(&mut self) -> Result<Option<String>, String> {
        self.read_next_text_frame(None, true)
    }

    fn read_next_text_frame(
        &mut self,
        deadline: Option<Instant>,
        allow_timeout_none: bool,
    ) -> Result<Option<String>, String> {
        loop {
            while let Some(frame) = try_take_ws_frame(&mut self.rx_buf)? {
                match frame.opcode {
                    0x1 => {
                        if self.fragment_buf.is_some() {
                            return Err(
                                "unexpected new CDP WebSocket text frame during fragmented message"
                                    .to_string(),
                            );
                        }
                        if frame.fin {
                            return String::from_utf8(frame.payload).map(Some).map_err(|error| {
                                format!("CDP WebSocket text is not UTF-8: {error}")
                            });
                        }
                        self.fragment_buf = Some(frame.payload);
                    }
                    0x0 => {
                        let Some(accumulated) = self.fragment_buf.as_mut() else {
                            return Err("unexpected CDP WebSocket continuation frame".to_string());
                        };
                        accumulated
                            .len()
                            .checked_add(frame.payload.len())
                            .filter(|&len| len <= MAX_CDP_MESSAGE_BYTES)
                            .ok_or_else(|| {
                                format!(
                                    "CDP WebSocket message exceeds {MAX_CDP_MESSAGE_BYTES} bytes"
                                )
                            })?;
                        accumulated.extend_from_slice(&frame.payload);
                        if frame.fin {
                            let full = self.fragment_buf.take().unwrap_or_default();
                            return String::from_utf8(full).map(Some).map_err(|error| {
                                format!("CDP WebSocket text is not UTF-8: {error}")
                            });
                        }
                    }
                    0x9 => {
                        write_ws_frame(&mut self.stream, 0x8A, &frame.payload)?;
                    }
                    0xA => {}
                    0x8 => return Err("CDP WebSocket closed".to_string()),
                    other => return Err(format!("unexpected CDP WebSocket opcode {other}")),
                }
            }

            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                self.stream
                    .set_read_timeout(Some(remaining))
                    .map_err(|error| {
                        format!("failed to configure DevTools WebSocket timeout: {error}")
                    })?;
            }

            let mut chunk = [0_u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err("failed to read CDP WebSocket frame: unexpected EOF".to_string());
                }
                Ok(bytes) => {
                    self.rx_buf.extend_from_slice(&chunk[..bytes]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if allow_timeout_none || deadline.is_some_and(|d| Instant::now() >= d) {
                        return Ok(None);
                    }
                    return Err(format!("failed to read CDP WebSocket frame: {error}"));
                }
                Err(error) => {
                    return Err(format!("failed to read CDP WebSocket frame: {error}"));
                }
            }
        }
    }
}

pub(crate) fn encode_ws_client_frame(fin_and_opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = random_ws_mask();
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(fin_and_opcode);
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    frame
}

pub(super) fn write_ws_frame(
    stream: &mut TcpStream,
    fin_and_opcode: u8,
    payload: &[u8],
) -> Result<(), String> {
    let frame = encode_ws_client_frame(fin_and_opcode, payload);
    stream
        .write_all(&frame)
        .map_err(|error| format!("failed to write CDP WebSocket frame: {error}"))
}

pub(super) fn write_ws_text(stream: &mut TcpStream, text: &str) -> Result<(), String> {
    write_ws_frame(stream, 0x81, text.as_bytes())
}

pub(super) fn try_take_ws_frame(buf: &mut Vec<u8>) -> Result<Option<WsFrame>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err(format!(
            "unexpected CDP WebSocket reserved bits: {:#x}",
            buf[0]
        ));
    }
    let opcode = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let len_code = (buf[1] & 0x7f) as u64;
    let mut offset = 2usize;
    let raw_len = if len_code == 126 {
        if buf.len() < offset + 2 {
            return Ok(None);
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as u64;
        offset += 2;
        len
    } else if len_code == 127 {
        if buf.len() < offset + 8 {
            return Ok(None);
        }
        let mut extended = [0_u8; 8];
        extended.copy_from_slice(&buf[2..10]);
        offset += 8;
        u64::from_be_bytes(extended)
    } else {
        len_code
    };

    if !matches!(opcode, 0x0 | 0x1 | 0x8 | 0x9 | 0xA) {
        return Err(format!("unexpected CDP WebSocket opcode {opcode}"));
    }
    if opcode >= 0x8 {
        if !fin {
            return Err("fragmented CDP WebSocket control frame".to_string());
        }
        if raw_len > 125 {
            return Err(format!(
                "CDP WebSocket control frame payload exceeds 125 bytes ({raw_len})"
            ));
        }
    }
    let payload_len = usize::try_from(raw_len)
        .ok()
        .filter(|&len| len <= MAX_CDP_MESSAGE_BYTES)
        .ok_or_else(|| {
            format!("CDP WebSocket frame exceeds {MAX_CDP_MESSAGE_BYTES} bytes ({raw_len})")
        })?;
    let mask_len = if masked { 4 } else { 0 };
    let total_len = offset
        .checked_add(mask_len)
        .and_then(|n| n.checked_add(payload_len))
        .ok_or_else(|| "CDP WebSocket frame length overflow".to_string())?;
    if buf.len() < total_len {
        return Ok(None);
    }
    let mut payload = buf[offset + mask_len..total_len].to_vec();
    if masked {
        let mask = [
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ];
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    buf.drain(..total_len);
    Ok(Some(WsFrame {
        fin,
        opcode,
        payload,
    }))
}
