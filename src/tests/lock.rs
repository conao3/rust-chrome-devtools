//! Profile locks and process identity.

use crate::config::*;
use crate::daemon::*;
use crate::lock::*;
use std::env;
use std::process::Command;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

#[test]
fn runtime_records_reject_zero_and_out_of_range_values() {
    assert_eq!(parse_lock_pid("pid=0\n"), None);
    assert_eq!(parse_lock_pid("pid=2147483648\n"), None);
    assert_eq!(parse_runtime_port("0"), None);
    assert_eq!(parse_runtime_port("65536"), None);
    assert_eq!(parse_runtime_port(" 65535\n"), Some(65535));
}

#[test]
fn safe_lock_name_keeps_allowed_characters() {
    assert_eq!(safe_lock_name("abc_def-123"), "abc_def-123");
}

#[test]
fn safe_lock_name_replaces_disallowed_characters() {
    assert_eq!(safe_lock_name("a/b c.d"), "a_b_c_d");
}

#[test]
fn parse_lock_pid_extracts_pid_line() {
    assert_eq!(parse_lock_pid("pid=4242\nprofile=default\n"), Some(4242));
    assert_eq!(parse_lock_pid("profile=default\npid=7\n"), Some(7));
    assert_eq!(parse_lock_pid("pid=4242\\nprofile=default\n"), Some(4242));
}

#[test]
fn acquire_profile_lock_writes_multiline_record_and_detects_pid_reuse() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let cache_root = env::temp_dir().join(format!("cdt-lock-unit-{}-{nonce}", std::process::id()));
    let profile = Profile {
        name: "default".to_string(),
        user_data_dir: "/tmp/unused".to_string(),
        wayland_display: None,
        disabled_tools: None,
    };
    let lock = acquire_profile_lock_in(&cache_root, &profile).unwrap();
    let lock_path = profile_lock_path_in(&cache_root, &profile);
    let content = std::fs::read_to_string(&lock_path).unwrap();
    assert!(
        !content.contains("\\n"),
        "lock file contained literal backslash-n: {content:?}"
    );
    let pid = parse_lock_pid(&content).expect("lock file PID must parse");
    assert_eq!(pid, std::process::id());
    assert!(lock_owner_alive(&content, pid));
    assert!(!lock_owner_alive(
        &format!("pid={pid}\nstart_token=bogus-start-token\nprofile=default\n"),
        pid
    ));
    drop(lock);
    assert!(!lock_path.exists());
    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn parse_proc_stat_start_token_handles_comm_with_spaces_and_parens() {
    let stat = "1234 (chrome ) worker) S 1 1234 1234 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 987654321 1000 100";
    assert_eq!(
        parse_proc_stat_start_token(stat).as_deref(),
        Some("987654321")
    );
}

#[test]
fn parse_lock_pid_returns_none_without_pid() {
    assert_eq!(parse_lock_pid("profile=default\n"), None);
}

#[test]
fn process_exists_detects_live_and_dead_processes() {
    assert!(process_exists(std::process::id()));
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(!process_exists(pid));
}
