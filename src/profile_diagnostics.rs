use crate::config::Profile;
use crate::daemon::{daemon_pid_path, daemon_port_path, daemon_socket_path, parse_runtime_port};
use crate::lock::{lock_owner_alive, parse_lock_pid, parse_pid, process_exists, profile_lock_path};
use serde_json::{Value, json};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;

pub(crate) fn inspect(profile: &Profile) -> crate::error::Result<Value> {
    Ok(json!({
        "Profile": profile.name,
        "DaemonPid": inspect_record(daemon_pid_path(profile)?, |raw| pid_record(parse_pid(raw))),
        "ProfileLock": inspect_record(profile_lock_path(profile)?, lock_record),
        "DevToolsPort": inspect_record(daemon_port_path(profile)?, |raw| match parse_runtime_port(raw) {
            Some(port) => json!({ "State": "recorded", "Port": port }),
            None => json!({ "State": "invalid" }),
        }),
        "DaemonSocket": inspect_socket(daemon_socket_path(profile)?),
    }))
}

fn lock_record(raw: &str) -> Value {
    match parse_lock_pid(raw) {
        Some(pid) => json!({
            "State": if lock_owner_alive(raw, pid) { "pid-present" } else { "stale" },
            "Pid": pid,
        }),
        None => json!({ "State": "invalid" }),
    }
}

fn pid_record(pid: Option<u32>) -> Value {
    match pid {
        Some(pid) => json!({
            "State": if process_exists(pid) { "pid-present" } else { "stale" },
            "Pid": pid,
        }),
        None => json!({ "State": "invalid" }),
    }
}

fn inspect_record(path: PathBuf, parse: impl FnOnce(&str) -> Value) -> Value {
    let mut record = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => match fs::read_to_string(&path) {
            Ok(raw) => parse(&raw),
            Err(error) if error.kind() == ErrorKind::InvalidData => json!({ "State": "invalid" }),
            Err(error) => record_error(error),
        },
        Ok(_) => json!({ "State": "unexpected-type" }),
        Err(error) => record_error(error),
    };
    record["Path"] = json!(path.display().to_string());
    record
}

fn inspect_socket(path: PathBuf) -> Value {
    let mut record = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => json!({ "State": "present" }),
        Ok(_) => json!({ "State": "unexpected-type" }),
        Err(error) => record_error(error),
    };
    record["Path"] = json!(path.display().to_string());
    record
}

fn record_error(error: std::io::Error) -> Value {
    if error.kind() == ErrorKind::NotFound {
        json!({ "State": "missing" })
    } else {
        json!({ "State": "unreadable", "Error": error.to_string() })
    }
}
