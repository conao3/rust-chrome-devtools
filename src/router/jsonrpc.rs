//! JSON-RPC line helpers.

use super::*;
use crate::tool_filter::called_tool;
use std::env;
use std::io::BufRead;
use std::io::Write;
use std::time::Duration;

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
    pub(super) raw: String,
    pub(super) value: Option<serde_json::Value>,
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
