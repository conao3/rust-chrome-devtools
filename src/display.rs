use crate::config::*;
use crate::daemon::*;
use crate::error::{Error, Result};
use crate::lock::*;
use serde_json::{Value, json};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(crate) const SELLAITE_COMMAND_ENV: &str = "CHROME_DEVTOOLS_SELLAITE_COMMAND";
pub(crate) const DISPLAY_ENV: &str = "CHROME_DEVTOOLS_DISPLAY";
pub(crate) const SELLAITE_DESKTOP_WIDTH: u32 = 1920;
pub(crate) const SELLAITE_DESKTOP_HEIGHT: u32 = 1080;
const SELLAITE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const SELLAITE_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(15);
const CHROME_TERM_GRACE: Duration = Duration::from_secs(10);

/// Where Chrome of a profile runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum DisplayMode {
    /// The profile's wayland_display when set, else an on-demand sellaite desktop on Linux with
    /// sellaite installed, else the host display
    Auto,
    /// The profile's wayland_display when set, else an on-demand sellaite desktop (never the host)
    Sellaite,
    /// The caller's own screen (DISPLAY / WAYLAND_DISPLAY)
    Host,
}

impl DisplayMode {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "" | "auto" => Ok(Self::Auto),
            "sellaite" => Ok(Self::Sellaite),
            "host" => Ok(Self::Host),
            other => Err(Error::Parameter(format!(
                "{DISPLAY_ENV}={other} is not a display mode; use auto, sellaite or host"
            ))),
        }
    }

    /// The display kind a running Chrome must have to satisfy this mode; None accepts any.
    pub(crate) fn wanted_kind(self) -> Option<DisplayKind> {
        match self {
            Self::Auto => None,
            Self::Sellaite => Some(DisplayKind::Sellaite),
            Self::Host => Some(DisplayKind::Host),
        }
    }
}

/// The display a running Chrome is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisplayKind {
    Sellaite,
    Host,
}

impl DisplayKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sellaite => "sellaite",
            Self::Host => "host",
        }
    }
}

pub(crate) fn default_display_mode() -> Result<DisplayMode> {
    match env::var(DISPLAY_ENV) {
        Ok(raw) => DisplayMode::parse(&raw),
        Err(_) => Ok(DisplayMode::Auto),
    }
}

/// The display mode used when nothing asks for one explicitly. CHROME_DEVTOOLS_DISPLAY applies
/// only to profiles without wayland_display: a configured socket is never left for the host
/// display unless `--display host` asks for it.
pub(crate) fn default_display_mode_for(profile: &Profile) -> Result<DisplayMode> {
    let mode = default_display_mode()?;
    Ok(if profile.wayland_display.is_some() {
        DisplayMode::Auto
    } else {
        mode
    })
}

/// How ensure_chrome starts Chrome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LaunchTarget {
    /// The caller's display.
    Host,
    /// A Wayland socket configured as wayland_display, owned by someone else.
    ExternalWayland(PathBuf),
    /// A sellaite desktop started for this Chrome and torn down when it exits.
    OnDemandSellaite(PathBuf),
}

/// Decides the launch target from its inputs only, so it can be tested without the environment.
/// `configured_wayland` is None when the profile has no wayland_display, and Some(Err) when it
/// names a socket that does not exist.
pub(crate) fn decide_launch_target(
    mode: DisplayMode,
    configured_wayland: Option<Result<PathBuf>>,
    sellaite: Result<Option<PathBuf>>,
    linux: bool,
) -> Result<LaunchTarget> {
    match mode {
        DisplayMode::Host => Ok(LaunchTarget::Host),
        DisplayMode::Sellaite => {
            if let Some(configured) = configured_wayland {
                return configured.map(LaunchTarget::ExternalWayland);
            }
            match sellaite? {
                Some(path) => Ok(LaunchTarget::OnDemandSellaite(path)),
                None => Err(Error::Target(format!(
                    "display mode sellaite needs the sellaite command, but it is not in PATH ({SELLAITE_COMMAND_ENV} overrides it); Chrome is not started on the host display. use --display host to run it on your screen"
                ))),
            }
        }
        DisplayMode::Auto => {
            if let Some(configured) = configured_wayland {
                return configured.map(LaunchTarget::ExternalWayland);
            }
            if !linux {
                return Ok(LaunchTarget::Host);
            }
            Ok(match sellaite? {
                Some(path) => LaunchTarget::OnDemandSellaite(path),
                None => LaunchTarget::Host,
            })
        }
    }
}

pub(crate) fn configured_wayland(profile: &Profile) -> Option<Result<PathBuf>> {
    profile.wayland_display.as_ref()?;
    Some(profile_wayland_display(profile).and_then(|path| {
        path.ok_or_else(|| Error::Other(format!("profile {} has no wayland_display", profile.name)))
    }))
}

pub(crate) fn resolve_launch_target(profile: &Profile, mode: DisplayMode) -> Result<LaunchTarget> {
    let needs_sellaite = profile.wayland_display.is_none() && mode != DisplayMode::Host;
    let sellaite = if needs_sellaite {
        find_sellaite_command()
    } else {
        Ok(None)
    };
    decide_launch_target(
        mode,
        configured_wayland(profile),
        sellaite,
        cfg!(target_os = "linux"),
    )
}

/// The sellaite binary: CHROME_DEVTOOLS_SELLAITE_COMMAND when set (empty disables sellaite), else
/// `sellaite` from PATH on Linux.
pub(crate) fn find_sellaite_command() -> Result<Option<PathBuf>> {
    match env::var_os(SELLAITE_COMMAND_ENV) {
        Some(raw) if raw.is_empty() => Ok(None),
        Some(raw) => resolve_program(&raw).map(Some).ok_or_else(|| {
            Error::Parameter(format!(
                "{SELLAITE_COMMAND_ENV}={} was not found",
                raw.to_string_lossy()
            ))
        }),
        None if cfg!(target_os = "linux") => Ok(resolve_program(OsStr::new("sellaite"))),
        None => Ok(None),
    }
}

fn resolve_program(name: &OsStr) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return is_executable(candidate).then(|| candidate.to_path_buf());
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(candidate))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The DISPLAY to set for a host Chrome when the caller has no display at all (SSH, agents) and
/// the user's X11 server :0 is up.
pub(crate) fn host_display_fallback(
    display: Option<&OsStr>,
    wayland_display: Option<&OsStr>,
    x0_exists: bool,
    linux: bool,
) -> Option<&'static str> {
    let unset = |value: Option<&OsStr>| value.is_none_or(OsStr::is_empty);
    (linux && unset(display) && unset(wayland_display) && x0_exists).then_some(":0")
}

pub(crate) fn apply_host_display(command: &mut Command) {
    if let Some(display) = host_display_fallback(
        env::var_os("DISPLAY").as_deref(),
        env::var_os("WAYLAND_DISPLAY").as_deref(),
        Path::new("/tmp/.X11-unix/X0").exists(),
        cfg!(target_os = "linux"),
    ) {
        command.env("DISPLAY", display);
    }
}

pub(crate) fn chrome_program() -> String {
    env::var("CHROME").unwrap_or_else(|_| default_chrome_binary())
}

/// Every Chrome flag but the display ones, CHROME_DEVTOOLS_CHROME_EXTRA_ARGS last.
pub(crate) fn chrome_args(port: u16, user_data_dir: &Path) -> Vec<String> {
    let mut args = vec![
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", user_data_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-features=PasswordLeakDetection".to_string(),
    ];
    args.extend(chrome_extra_args(
        env::var("CHROME_DEVTOOLS_CHROME_EXTRA_ARGS")
            .ok()
            .as_deref(),
    ));
    args
}

/// Runtime record of an on-demand sellaite desktop, written by its supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SellaiteRuntime {
    pub(crate) desktop_id: String,
    pub(crate) xdg_runtime_dir: String,
    pub(crate) wayland_display: String,
    pub(crate) supervisor_pid: u32,
    pub(crate) chrome_pid: Option<u32>,
}

impl SellaiteRuntime {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "DesktopId": self.desktop_id,
            "XdgRuntimeDir": self.xdg_runtime_dir,
            "WaylandDisplay": self.wayland_display,
            "SupervisorPid": self.supervisor_pid,
            "ChromePid": self.chrome_pid,
        })
    }

    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key)?.as_str().map(str::to_string);
        let pid = |key: &str| {
            value
                .get(key)?
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
        };
        Some(Self {
            desktop_id: text("DesktopId")?,
            xdg_runtime_dir: text("XdgRuntimeDir")?,
            wayland_display: text("WaylandDisplay")?,
            supervisor_pid: pid("SupervisorPid")?,
            chrome_pid: pid("ChromePid"),
        })
    }
}

pub(crate) fn sellaite_runtime_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.sellaite.json", safe_lock_name(&profile.name))))
}

pub(crate) fn write_sellaite_runtime(profile: &Profile, runtime: &SellaiteRuntime) -> Result<()> {
    let _ = crate::daemon::ensure_daemon_dir()?;
    let path = sellaite_runtime_path(profile)?;
    crate::config::write_private_file_atomically(
        &path,
        format!("{}\n", runtime.to_json()).as_bytes(),
    )
}

pub(crate) fn read_sellaite_runtime(profile: &Profile) -> Option<SellaiteRuntime> {
    let content = fs::read_to_string(sellaite_runtime_path(profile).ok()?).ok()?;
    SellaiteRuntime::from_json(&serde_json::from_str(&content).ok()?)
}

/// The record of the on-demand desktop of the profile while its supervisor runs. A record whose
/// supervisor is gone is removed.
pub(crate) fn live_sellaite_runtime(profile: &Profile) -> Option<SellaiteRuntime> {
    let path = sellaite_runtime_path(profile).ok()?;
    if !path.exists() {
        return None;
    }
    match read_sellaite_runtime(profile) {
        Some(runtime) if process_runs(runtime.supervisor_pid, "run-sellaite-chrome") => {
            Some(runtime)
        }
        _ => {
            let _ = fs::remove_file(&path);
            None
        }
    }
}

/// Whether pid runs and its command line contains needle. A zombie has an empty command line, so
/// it does not count.
#[cfg(target_os = "linux")]
pub(crate) fn process_runs(pid: u32, needle: &str) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    !bytes.is_empty() && String::from_utf8_lossy(&bytes).contains(needle)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_runs(pid: u32, needle: &str) -> bool {
    let Ok(output) = Command::new("ps")
        .args(["-o", "stat=,command=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    !line.is_empty() && !line.starts_with('Z') && line.contains(needle)
}

/// The command line of the browser (not a helper) process running the profile's user data dir.
pub(crate) fn running_chrome_cmdline(profile: &Profile) -> Option<String> {
    let user_data_dir = expand_home(&profile.user_data_dir).ok()?;
    let needle = format!("--user-data-dir={}", user_data_dir.display());
    list_browser_cmdlines()
        .into_iter()
        .find(|cmdline| !cmdline.contains("--type=") && cmdline_has_arg(cmdline, &needle))
}

/// The display of the profile's running Chrome, with its on-demand desktop when it has one.
pub(crate) fn running_display(profile: &Profile) -> Option<(DisplayKind, Option<SellaiteRuntime>)> {
    if let Some(runtime) = live_sellaite_runtime(profile) {
        return Some((DisplayKind::Sellaite, Some(runtime)));
    }
    let cmdline = running_chrome_cmdline(profile)?;
    let kind = if cmdline.contains("--ozone-platform=wayland") {
        DisplayKind::Sellaite
    } else {
        DisplayKind::Host
    };
    Some((kind, None))
}

/// Display fields of `profile get-profile-status` and `profile start-profile`.
pub(crate) fn display_status(profile: &Profile, running: bool) -> (Value, Value, Value) {
    let live = live_sellaite_runtime(profile);
    let display = running.then(|| running_display(profile)).flatten();
    let (kind, runtime) = match display {
        Some((kind, runtime)) => (Some(kind), runtime.or(live)),
        None => (None, None),
    };
    let wayland = runtime
        .as_ref()
        .map(|runtime| runtime.wayland_display.clone())
        .or_else(|| profile.wayland_display.clone());
    (
        json!(kind.map(DisplayKind::as_str)),
        json!(runtime.map(|runtime| runtime.desktop_id)),
        json!(wayland),
    )
}

/// Stops the profile's Chrome and waits until it and its on-demand desktop are gone, so the next
/// Chrome gets an unlocked user data dir.
pub(crate) fn stop_profile_and_wait(profile: &Profile, timeout: Duration) -> Result<bool> {
    let stopped = stop_profile(profile)?;
    let started = Instant::now();
    let mut killed = false;
    loop {
        let chrome_gone = running_chrome_cmdline(profile).is_none();
        let desktop_gone = live_sellaite_runtime(profile).is_none();
        if chrome_gone && desktop_gone {
            if let Ok(path) = daemon_port_path(profile) {
                let _ = fs::remove_file(path);
            }
            return Ok(stopped);
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return Err(Error::Target(format!(
                "Chrome of profile {} did not exit within {} seconds",
                profile.name,
                timeout.as_secs()
            )));
        }
        if !chrome_gone && !killed && elapsed >= timeout / 2 {
            let user_data_dir = expand_home(&profile.user_data_dir)?;
            let _ = Command::new("pkill")
                .args(["-KILL", "-f", "--"])
                .arg(user_data_dir_pkill_pattern(&user_data_dir))
                .status();
            killed = true;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

unsafe extern "C" {
    fn signal(
        signum: std::ffi::c_int,
        handler: extern "C" fn(std::ffi::c_int),
    ) -> *const std::ffi::c_void;
    fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
}

static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn request_terminate(_signal: std::ffi::c_int) {
    TERMINATE.store(true, Ordering::SeqCst);
}

pub(crate) fn send_signal(pid: u32, sig: i32) {
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: kill(2) only reads its integer arguments.
        unsafe {
            kill(pid, sig);
        }
    }
}

pub(crate) fn send_sigterm(pid: u32) {
    send_signal(pid, SIGTERM);
}

/// A started on-demand desktop as start_desktop reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StartedDesktop {
    pub(crate) id: String,
    pub(crate) xdg_runtime_dir: String,
    pub(crate) wayland_display: String,
}

impl StartedDesktop {
    pub(crate) fn wayland_socket(&self) -> PathBuf {
        let display = Path::new(&self.wayland_display);
        if display.is_absolute() {
            display.to_path_buf()
        } else {
            Path::new(&self.xdg_runtime_dir).join(display)
        }
    }
}

/// Reads the desktop from a start_desktop tools/call response.
pub(crate) fn parse_start_desktop_response(
    response: &Value,
) -> std::result::Result<StartedDesktop, String> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(format!("sellaite start_desktop failed: {error}"));
    }
    let result = response
        .get("result")
        .ok_or_else(|| format!("sellaite start_desktop returned no result: {response}"))?;
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(format!("sellaite start_desktop failed: {text}"));
    }
    let desktop = serde_json::from_str::<Value>(text)
        .ok()
        .or_else(|| result.get("structuredContent").cloned())
        .ok_or_else(|| format!("sellaite start_desktop returned no desktop: {result}"))?;
    let field = |key: &str| {
        desktop
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("sellaite start_desktop result lacks {key}: {desktop}"))
    };
    Ok(StartedDesktop {
        id: field("Id")?,
        xdg_runtime_dir: field("XdgRuntimeDir")?,
        wayland_display: field("WaylandDisplay")?,
    })
}

fn wait_response(
    lines: &mpsc::Receiver<String>,
    id: u64,
    deadline: Instant,
) -> std::result::Result<Value, String> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = match lines.recv_timeout(remaining) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "sellaite did not answer request {id} within {} seconds",
                    SELLAITE_HANDSHAKE_TIMEOUT.as_secs()
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(format!("sellaite exited before answering request {id}"));
            }
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(Value::as_u64) == Some(id) && value.get("method").is_none() {
            return Ok(value);
        }
    }
}

fn send_line(stdin: &mut ChildStdin, value: &Value) -> std::result::Result<(), String> {
    writeln!(stdin, "{value}")
        .and_then(|()| stdin.flush())
        .map_err(|error| format!("failed to write to sellaite: {error}"))
}

fn start_desktop(
    stdin: &mut ChildStdin,
    lines: &mpsc::Receiver<String>,
) -> std::result::Result<StartedDesktop, String> {
    let deadline = Instant::now() + SELLAITE_HANDSHAKE_TIMEOUT;
    send_line(
        stdin,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "chrome-devtools", "version": env!("CARGO_PKG_VERSION")}
        }}),
    )?;
    let initialized = wait_response(lines, 1, deadline)?;
    if let Some(error) = initialized.get("error").filter(|error| !error.is_null()) {
        return Err(format!("sellaite initialize failed: {error}"));
    }
    send_line(
        stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    )?;
    send_line(
        stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "start_desktop",
            "arguments": {
                "width": SELLAITE_DESKTOP_WIDTH,
                "height": SELLAITE_DESKTOP_HEIGHT,
                "xwayland": false
            }
        }}),
    )?;
    parse_start_desktop_response(&wait_response(lines, 2, deadline)?)
}

fn wait_child(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let started = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if started.elapsed() >= timeout {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Closes sellaite's stdin, which makes it stop the desktop, and waits for it to exit.
fn tear_down_sellaite(mut sellaite: Child, stdin: ChildStdin) {
    drop(stdin);
    if wait_child(&mut sellaite, SELLAITE_TEARDOWN_TIMEOUT).is_none() {
        eprintln!(
            "warning: sellaite did not exit within {} seconds after stdin closed; killing it",
            SELLAITE_TEARDOWN_TIMEOUT.as_secs()
        );
        send_sigterm(sellaite.id());
        if wait_child(&mut sellaite, Duration::from_secs(5)).is_none() {
            let _ = sellaite.kill();
            let _ = sellaite.wait();
        }
    }
}

/// The hidden `daemon run-sellaite-chrome` process: starts a sellaite desktop, runs Chrome in it,
/// and tears the desktop down once Chrome exits. It runs in the Chrome scope, so restarting the
/// daemon leaves it and Chrome running.
pub(crate) fn run_sellaite_chrome(profile: &Profile, port: u16) -> Result<()> {
    // SAFETY: the handler only stores into an atomic.
    unsafe {
        signal(SIGTERM, request_terminate);
        signal(SIGINT, request_terminate);
    }
    let sellaite_path = find_sellaite_command()?.ok_or_else(|| {
        Error::Target(format!(
            "sellaite is not available ({SELLAITE_COMMAND_ENV})"
        ))
    })?;
    let mut sellaite = Command::new(&sellaite_path)
        .args(["mcp", "serve-mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| {
            Error::Other(format!(
                "failed to run {}: {error}",
                sellaite_path.display()
            ))
        })?;
    let mut stdin = sellaite
        .stdin
        .take()
        .ok_or_else(|| Error::Other("failed to open sellaite stdin".to_string()))?;
    let stdout = sellaite
        .stdout
        .take()
        .ok_or_else(|| Error::Other("failed to open sellaite stdout".to_string()))?;
    let (line_tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            // After the handshake nobody listens; keep draining so sellaite never blocks.
            let _ = line_tx.send(line);
        }
    });

    let desktop = match start_desktop(&mut stdin, &lines) {
        Ok(desktop) => desktop,
        Err(error) => {
            tear_down_sellaite(sellaite, stdin);
            return Err(Error::Target(error));
        }
    };
    let wayland_socket = desktop.wayland_socket();
    eprintln!(
        "chrome-devtools: sellaite desktop {} started for profile {} (WAYLAND_DISPLAY={})",
        desktop.id,
        profile.name,
        wayland_socket.display()
    );

    let user_data_dir = expand_home(&profile.user_data_dir)?;
    let chrome = Command::new(chrome_program())
        .args(chrome_args(port, &user_data_dir))
        .arg("--ozone-platform=wayland")
        .env("WAYLAND_DISPLAY", &wayland_socket)
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .spawn();
    let mut chrome = match chrome {
        Ok(chrome) => chrome,
        Err(error) => {
            tear_down_sellaite(sellaite, stdin);
            return Err(Error::Target(format!("failed to start Chrome: {error}")));
        }
    };

    let runtime = SellaiteRuntime {
        desktop_id: desktop.id.clone(),
        xdg_runtime_dir: desktop.xdg_runtime_dir.clone(),
        wayland_display: wayland_socket.display().to_string(),
        supervisor_pid: std::process::id(),
        chrome_pid: Some(chrome.id()),
    };
    if let Err(error) = write_sellaite_runtime(profile, &runtime) {
        eprintln!("warning: {error}");
    }

    let mut terminate_sent: Option<Instant> = None;
    let status = loop {
        match chrome.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                eprintln!("warning: failed to poll Chrome: {error}");
                break None;
            }
        }
        let sellaite_gone = matches!(sellaite.try_wait(), Ok(Some(_)));
        if terminate_sent.is_none() && (TERMINATE.load(Ordering::SeqCst) || sellaite_gone) {
            if sellaite_gone {
                eprintln!("warning: sellaite exited while Chrome was running; stopping Chrome");
            }
            send_sigterm(chrome.id());
            terminate_sent = Some(Instant::now());
        }
        if terminate_sent.is_some_and(|sent| sent.elapsed() >= CHROME_TERM_GRACE) {
            let _ = chrome.kill();
        }
        thread::sleep(Duration::from_millis(100));
    };

    tear_down_sellaite(sellaite, stdin);
    if read_sellaite_runtime(profile)
        .is_some_and(|recorded| recorded.supervisor_pid == std::process::id())
    {
        let _ = fs::remove_file(sellaite_runtime_path(profile)?);
    }
    eprintln!(
        "chrome-devtools: sellaite desktop {} stopped for profile {}",
        desktop.id, profile.name
    );
    match status {
        Some(status) if status.success() || terminate_sent.is_some() => Ok(()),
        Some(status) => Err(Error::Target(format!("Chrome exited with {status}"))),
        None => Ok(()),
    }
}
