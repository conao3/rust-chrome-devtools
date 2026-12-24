//! Chrome launch arguments and displays.

use crate::config::*;
use crate::daemon::*;
use crate::display::*;
use crate::error::Error;
use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn chrome_extra_args_splits_on_whitespace() {
    assert_eq!(
        chrome_extra_args(Some("--disable-gpu  --lang=ja")),
        vec!["--disable-gpu".to_string(), "--lang=ja".to_string()]
    );
}

#[test]
fn chrome_extra_args_is_empty_without_value() {
    assert!(chrome_extra_args(None).is_empty());
    assert!(chrome_extra_args(Some("  ")).is_empty());
}

pub(crate) fn wayland_profile(wayland_display: Option<&str>) -> Profile {
    Profile {
        name: "wl".to_string(),
        user_data_dir: "/tmp/wl".to_string(),
        wayland_display: wayland_display.map(str::to_string),
        disabled_tools: None,
    }
}

#[test]
fn profile_wayland_display_is_none_without_setting() {
    assert_eq!(
        profile_wayland_display(&wayland_profile(None)).unwrap(),
        None
    );
}

#[test]
fn profile_wayland_display_returns_existing_socket_path() {
    let path = env::temp_dir();
    let profile = wayland_profile(Some(path.to_str().unwrap()));
    assert_eq!(profile_wayland_display(&profile).unwrap(), Some(path));
}

#[test]
fn profile_wayland_display_expands_home() {
    let profile = wayland_profile(Some("~/cdt-missing-wayland/wayland-0"));
    let error = profile_wayland_display(&profile).unwrap_err();
    let expanded =
        PathBuf::from(env::var_os("HOME").unwrap()).join("cdt-missing-wayland/wayland-0");
    assert!(
        error.message().starts_with(&format!(
            "wayland_display {} of profile wl",
            expanded.display()
        )),
        "{error}"
    );
}

#[test]
fn profile_wayland_display_names_the_setting_when_the_socket_is_missing() {
    let profile = wayland_profile(Some("/nonexistent-cdt-test/wayland-9"));
    let error = profile_wayland_display(&profile).unwrap_err();
    assert!(
        error
            .message()
            .contains("wayland_display /nonexistent-cdt-test/wayland-9 of profile wl"),
        "{error}"
    );
    assert!(
        error
            .message()
            .contains("Wayland compositor that owns the socket"),
        "{error}"
    );
}

pub(crate) fn command_env(command: &Command, key: &str) -> Option<Option<String>> {
    command
        .get_envs()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
}

#[test]
fn apply_wayland_display_sets_socket_drops_display_and_adds_ozone_flag() {
    let mut command = Command::new("chrome");
    command.env("DISPLAY", ":0").arg("--ozone-platform=x11");
    apply_wayland_display(
        &mut command,
        Some(Path::new("/run/user/1000/sellaite-chrome/wayland-0")),
    );
    assert_eq!(
        command_env(&command, "WAYLAND_DISPLAY"),
        Some(Some("/run/user/1000/sellaite-chrome/wayland-0".to_string()))
    );
    assert_eq!(command_env(&command, "DISPLAY"), Some(None));
    assert_eq!(command_env(&command, "XDG_RUNTIME_DIR"), None);
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(
        args.last().map(|arg| arg.to_string_lossy().into_owned()),
        Some("--ozone-platform=wayland".to_string())
    );
}

#[test]
fn apply_wayland_display_leaves_command_alone_without_setting() {
    let mut command = Command::new("chrome");
    command.env("DISPLAY", ":0");
    apply_wayland_display(&mut command, None);
    assert_eq!(
        command_env(&command, "DISPLAY"),
        Some(Some(":0".to_string()))
    );
    assert_eq!(command_env(&command, "WAYLAND_DISPLAY"), None);
    assert_eq!(command.get_args().count(), 0);
}

#[test]
fn extract_remote_debugging_port_reads_port_number() {
    let cmd = "/path/chrome --foo --remote-debugging-port=39277 --user-data-dir=/x";
    assert_eq!(extract_remote_debugging_port(cmd), Some(39277));
}

#[test]
fn extract_remote_debugging_port_returns_none_when_missing() {
    assert_eq!(extract_remote_debugging_port("/path/chrome --foo"), None);
}

#[test]
fn extract_remote_debugging_port_stops_at_next_flag() {
    let cmd = "chrome --remote-debugging-port=8080 --type=renderer";
    assert_eq!(extract_remote_debugging_port(cmd), Some(8080));
}

#[test]
fn extract_remote_debugging_port_returns_none_for_invalid_value() {
    let cmd = "chrome --remote-debugging-port=abc --user-data-dir=/x";
    assert_eq!(extract_remote_debugging_port(cmd), None);
}

#[test]
fn systemd_scope_unit_name_formats_profile_role_and_nonce() {
    assert_eq!(
        systemd_scope_unit_name("agent.001", "chrome", 42),
        "chrome-devtools-agent_001-chrome-42.scope"
    );
}

#[test]
fn display_mode_parses_env_values() {
    assert_eq!(DisplayMode::parse("").unwrap(), DisplayMode::Auto);
    assert_eq!(DisplayMode::parse("auto").unwrap(), DisplayMode::Auto);
    assert_eq!(
        DisplayMode::parse("sellaite").unwrap(),
        DisplayMode::Sellaite
    );
    assert_eq!(DisplayMode::parse(" host ").unwrap(), DisplayMode::Host);
    let error = DisplayMode::parse("x11").unwrap_err();
    assert!(
        error.message().contains("CHROME_DEVTOOLS_DISPLAY=x11"),
        "{error}"
    );
}

pub(crate) fn sellaite_bin() -> PathBuf {
    PathBuf::from("/usr/bin/sellaite")
}

#[test]
fn auto_display_prefers_on_demand_sellaite_on_linux() {
    assert_eq!(
        decide_launch_target(DisplayMode::Auto, None, Ok(Some(sellaite_bin())), true).unwrap(),
        LaunchTarget::OnDemandSellaite(sellaite_bin())
    );
    assert_eq!(
        decide_launch_target(DisplayMode::Auto, None, Ok(None), true).unwrap(),
        LaunchTarget::Host
    );
    assert_eq!(
        decide_launch_target(DisplayMode::Auto, None, Ok(Some(sellaite_bin())), false).unwrap(),
        LaunchTarget::Host
    );
}

#[test]
fn configured_wayland_display_wins_in_auto_and_sellaite_modes() {
    let socket = PathBuf::from("/run/user/1000/sellaite-chrome/wayland-0");
    for mode in [DisplayMode::Auto, DisplayMode::Sellaite] {
        assert_eq!(
            decide_launch_target(
                mode,
                Some(Ok(socket.clone())),
                Ok(Some(sellaite_bin())),
                true
            )
            .unwrap(),
            LaunchTarget::ExternalWayland(socket.clone())
        );
        let error = decide_launch_target(
            mode,
            Some(Err(Error::Target("wayland_display missing".to_string()))),
            Ok(Some(sellaite_bin())),
            true,
        )
        .unwrap_err();
        assert_eq!(error, Error::Target("wayland_display missing".to_string()));
    }
}

#[test]
fn explicit_sellaite_never_falls_back_to_the_host() {
    let error = decide_launch_target(DisplayMode::Sellaite, None, Ok(None), true).unwrap_err();
    assert!(
        error.message().contains("needs the sellaite command"),
        "{error}"
    );
    let error = decide_launch_target(
        DisplayMode::Sellaite,
        None,
        Err(Error::Parameter(
            "CHROME_DEVTOOLS_SELLAITE_COMMAND=/nope was not found".to_string(),
        )),
        true,
    )
    .unwrap_err();
    assert!(error.message().contains("/nope"), "{error}");
}

#[test]
fn host_display_ignores_sellaite_and_wayland_display() {
    let socket = PathBuf::from("/run/user/1000/sellaite-chrome/wayland-0");
    assert_eq!(
        decide_launch_target(
            DisplayMode::Host,
            Some(Ok(socket)),
            Ok(Some(sellaite_bin())),
            true
        )
        .unwrap(),
        LaunchTarget::Host
    );
}

#[test]
fn host_display_falls_back_to_x11_zero_only_without_any_display() {
    use std::ffi::OsStr;
    assert_eq!(host_display_fallback(None, None, true, true), Some(":0"));
    assert_eq!(
        host_display_fallback(Some(OsStr::new("")), Some(OsStr::new("")), true, true),
        Some(":0")
    );
    assert_eq!(
        host_display_fallback(Some(OsStr::new(":1")), None, true, true),
        None
    );
    assert_eq!(
        host_display_fallback(None, Some(OsStr::new("wayland-0")), true, true),
        None
    );
    assert_eq!(host_display_fallback(None, None, false, true), None);
    assert_eq!(host_display_fallback(None, None, true, false), None);
}

#[test]
fn start_desktop_response_yields_the_wayland_socket() {
    let response = serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {"content": [{
        "type": "text",
        "text": "{\"Height\":1080,\"Id\":\"ePH8d0\",\"WaylandDisplay\":\"wayland-1\",\"Width\":1920,\"XdgRuntimeDir\":\"/tmp/sel.ePH8d0\"}"
    }]}});
    let desktop = parse_start_desktop_response(&response).unwrap();
    assert_eq!(desktop.id, "ePH8d0");
    assert_eq!(
        desktop.wayland_socket(),
        PathBuf::from("/tmp/sel.ePH8d0/wayland-1")
    );

    let structured = serde_json::json!({"result": {"content": [], "structuredContent": {
        "Id": "abc", "WaylandDisplay": "/abs/wayland-2", "XdgRuntimeDir": "/tmp/sel.abc"
    }}});
    let desktop = parse_start_desktop_response(&structured).unwrap();
    assert_eq!(desktop.wayland_socket(), PathBuf::from("/abs/wayland-2"));
}

#[test]
fn start_desktop_errors_are_reported() {
    let tool_error = serde_json::json!({"result": {"isError": true, "content": [
        {"type": "text", "text": "sway failed"}
    ]}});
    let error = parse_start_desktop_response(&tool_error).unwrap_err();
    assert!(error.contains("sway failed"), "{error}");

    let rpc_error = serde_json::json!({"error": {"code": -32601, "message": "no tool"}});
    let error = parse_start_desktop_response(&rpc_error).unwrap_err();
    assert!(error.contains("no tool"), "{error}");

    let missing = serde_json::json!({"result": {"content": [{"type": "text", "text": "{}"}]}});
    let error = parse_start_desktop_response(&missing).unwrap_err();
    assert!(error.contains("lacks Id"), "{error}");
}

#[test]
fn sellaite_runtime_roundtrips_through_json() {
    let runtime = SellaiteRuntime {
        desktop_id: "ePH8d0".to_string(),
        xdg_runtime_dir: "/tmp/sel.ePH8d0".to_string(),
        wayland_display: "/tmp/sel.ePH8d0/wayland-1".to_string(),
        supervisor_pid: 42,
        chrome_pid: Some(43),
    };
    assert_eq!(
        SellaiteRuntime::from_json(&runtime.to_json()),
        Some(runtime)
    );
    assert_eq!(SellaiteRuntime::from_json(&serde_json::json!({})), None);
}

#[test]
fn display_mode_wanted_kind_accepts_any_display_in_auto() {
    assert_eq!(DisplayMode::Auto.wanted_kind(), None);
    assert_eq!(
        DisplayMode::Sellaite.wanted_kind(),
        Some(DisplayKind::Sellaite)
    );
    assert_eq!(DisplayMode::Host.wanted_kind(), Some(DisplayKind::Host));
}

#[test]
fn cmdline_has_arg_matches_whole_arguments_only() {
    let cmdline = "chrome --user-data-dir=/p/conao3-screen --remote-debugging-port=1 ";
    assert!(!cmdline_has_arg(cmdline, "--user-data-dir=/p/conao3"));
    assert!(cmdline_has_arg(cmdline, "--user-data-dir=/p/conao3-screen"));
    assert!(cmdline_has_arg(
        "chrome --user-data-dir=/p/conao3",
        "--user-data-dir=/p/conao3"
    ));
    assert!(!cmdline_has_arg(
        "chrome x--user-data-dir=/p/conao3",
        "--user-data-dir=/p/conao3"
    ));
}

#[test]
fn user_data_dir_pkill_pattern_is_anchored_and_escaped() {
    assert_eq!(
        user_data_dir_pkill_pattern(Path::new("/home/u/.config/p/a+b")),
        "--user-data-dir=/home/u/\\.config/p/a\\+b( |$)"
    );
}
