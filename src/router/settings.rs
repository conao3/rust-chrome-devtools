//! Limits and timeouts, with the environment variables that override them.

use std::env;
use std::time::Duration;

pub(crate) const SESSION_IDLE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// A session that owns no tab costs nothing to keep, so it outlives `SESSION_IDLE_TTL`.
pub(crate) const PAGELESS_SESSION_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) const REMOVED_SESSION_HISTORY: usize = 256;

pub(crate) const SESSION_REAPER_INTERVAL: Duration = Duration::from_secs(60);
/// Half of the default Node heap limit, so an MCP that keeps growing is replaced while the profile
/// is quiet instead of running out of heap during a request.
pub(crate) const MCP_RECYCLE_MB: u64 = 1024;

pub(super) const STALE_PAGE_IDS_MESSAGE: &str = "page ids changed because the daemon replaced chrome-devtools-mcp to free its memory; run list_pages in this session and use the ids it returns";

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
    super::IncomingRequest::parse(line).timeout()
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
pub(super) fn process_memory_mb(pid: u32) -> Option<u64> {
    parse_memory_mb(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
}

pub(crate) fn upload_file_cdp_fallback_enabled() -> bool {
    env::var("CHROME_DEVTOOLS_UPLOAD_FILE_CDP_FALLBACK")
        .ok()
        .as_deref()
        == Some("1")
}
