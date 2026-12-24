use crate::config::*;
use crate::display::*;
use crate::error::{Error, Result};
use crate::lock::*;
use crate::router::*;
use std::env;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub(crate) const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn daemon_dir() -> Result<PathBuf> {
    Ok(cache_dir()?.join("daemons"))
}

pub(crate) fn ensure_daemon_dir() -> Result<PathBuf> {
    let root = cache_dir()?;
    ensure_private_dir(&root)?;
    let dir = root.join("daemons");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

pub(crate) fn daemon_socket_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.sock", safe_lock_name(&profile.name))))
}

pub(crate) fn daemon_pid_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.pid", safe_lock_name(&profile.name))))
}

pub(crate) fn daemon_log_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.log", safe_lock_name(&profile.name))))
}

pub(crate) fn chrome_log_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.chrome.log", safe_lock_name(&profile.name))))
}

pub(crate) fn daemon_port_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.port", safe_lock_name(&profile.name))))
}

pub(crate) fn daemon_health_path(profile: &Profile) -> Result<PathBuf> {
    Ok(daemon_dir()?.join(format!("{}.health", safe_lock_name(&profile.name))))
}

pub(crate) fn record_daemon_exit_to(path: &Path, result: &Result<()>) {
    let now = unix_secs(SystemTime::now());
    let line = match result {
        Ok(()) => format!("ts={now} exit=ok reason=stop\n"),
        Err(reason) => format!(
            "ts={now} exit=error reason={}\n",
            reason.message().replace('\n', " ")
        ),
    };
    if let Some(parent) = path.parent() {
        let _ = ensure_private_dir(parent);
    }
    if let Ok(mut file) = open_private_append(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

pub(crate) fn record_daemon_exit(profile: &Profile, result: &Result<()>) {
    let Ok(path) = daemon_health_path(profile) else {
        return;
    };
    record_daemon_exit_to(&path, result);
}

pub(crate) fn record_daemon_respawn(profile: &Profile, reason: &str) {
    record_daemon_event(profile, "respawn", reason);
}

/// A planned MCP replacement. It has its own event name because `Respawns` counts failures.
pub(crate) fn record_daemon_recycle(profile: &Profile, reason: &str) {
    record_daemon_event(profile, "recycle", reason);
}

fn record_daemon_event(profile: &Profile, event: &str, reason: &str) {
    let Ok(path) = daemon_health_path(profile) else {
        return;
    };
    let now = unix_secs(SystemTime::now());
    let line = format!(
        "ts={now} event={event} reason={}\n",
        reason.replace('\n', " ")
    );
    let _ = ensure_daemon_dir();
    if let Ok(mut file) = open_private_append(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn health_line_has_token(line: &str, expected: &str) -> bool {
    line.split_whitespace()
        .take_while(|token| !token.starts_with("reason="))
        .any(|token| token == expected)
}

pub(crate) fn parse_daemon_health(content: &str) -> Option<(String, usize, usize)> {
    let abnormal = content
        .lines()
        .filter(|line| health_line_has_token(line, "exit=error"))
        .count();
    let respawns = content
        .lines()
        .filter(|line| health_line_has_token(line, "event=respawn"))
        .count();
    let last = content
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())?
        .to_string();
    Some((last, abnormal, respawns))
}

pub(crate) fn read_daemon_health_from(path: &Path) -> Option<(String, usize, usize)> {
    let content = fs::read_to_string(path).ok()?;
    parse_daemon_health(&content)
}

pub(crate) fn read_daemon_health(profile: &Profile) -> Option<(String, usize, usize)> {
    let path = daemon_health_path(profile).ok()?;
    read_daemon_health_from(&path)
}

pub(crate) fn read_runtime_port(profile: &Profile) -> Option<u16> {
    let path = daemon_port_path(profile).ok()?;
    let raw = fs::read_to_string(path).ok()?;
    parse_runtime_port(&raw)
}

pub(crate) fn parse_runtime_port(raw: &str) -> Option<u16> {
    raw.trim().parse::<u16>().ok().filter(|port| *port != 0)
}

pub(crate) fn write_runtime_port(profile: &Profile, port: u16) -> Result<()> {
    let _ = ensure_daemon_dir()?;
    let path = daemon_port_path(profile)?;
    write_private_file_atomically(&path, port.to_string().as_bytes())
}

pub(crate) fn current_port(profile: &Profile) -> Option<u16> {
    read_runtime_port(profile)
}

pub(crate) fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .map_err(|error| Error::Other(format!("failed to acquire a free port: {error}")))?;
    let addr = listener
        .local_addr()
        .map_err(|error| Error::Other(format!("failed to read local addr: {error}")))?;
    Ok(addr.port())
}

pub(crate) fn start_daemon(profile: &Profile) -> Result<Option<u32>> {
    if is_daemon_ready(profile)? {
        return Ok(None);
    }

    if reusable_chrome_port(profile)?.is_none() {
        resolve_launch_target(profile, default_display_mode_for(profile)?)?;
    }

    let _ = ensure_daemon_dir()?;

    let current_exe = env::current_exe()
        .map_err(|error| Error::Other(format!("failed to locate current executable: {error}")))?;
    let log_path = daemon_log_path(profile)?;
    let log = open_private_append(&log_path)?;
    let log_for_stderr = log
        .try_clone()
        .map_err(|error| Error::Other(format!("failed to clone daemon log handle: {error}")))?;

    let mut child = own_scope_command(&current_exe, &profile.name, "daemon")
        .arg("daemon")
        .arg("run-daemon")
        .arg("--profile")
        .arg(&profile.name)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_for_stderr))
        .spawn()
        .map_err(|error| Error::Other(format!("failed to start daemon: {error}")))?;

    let pid = child.id();
    let started = Instant::now();
    let failure = loop {
        if is_daemon_ready(profile)? {
            break None;
        }
        if let Ok(Some(status)) = child.try_wait() {
            // The daemon failed before it listened, typically because Chrome could not start.
            break Some(format!(
                "the daemon exited with {status}; daemon log {}:\n{}",
                log_path.display(),
                log_tail(&log_path, 30)
            ));
        }
        if started.elapsed() >= DAEMON_READY_TIMEOUT {
            break Some(format!(
                "daemon did not become ready within {} seconds; daemon log {}:\n{}",
                DAEMON_READY_TIMEOUT.as_secs(),
                log_path.display(),
                log_tail(&log_path, 30)
            ));
        }
        thread::sleep(Duration::from_millis(100));
    };
    // Reap the daemon when it exits, so a caller that lives on keeps no zombie.
    thread::spawn(move || {
        let _ = child.wait();
    });
    if let Some(error) = failure {
        return Err(Error::Target(format!(
            "failed to start daemon process {pid} for profile {}: {error}",
            profile.name
        )));
    }

    Ok(Some(pid))
}

pub(crate) fn run_daemon(profile: &Profile) -> Result<()> {
    let _ = ensure_daemon_dir()?;
    let socket_path = daemon_socket_path(profile)?;
    let pid_path = daemon_pid_path(profile)?;
    let _lock = acquire_profile_lock(profile)?;

    if socket_path.exists() {
        fs::remove_file(&socket_path).map_err(|error| {
            Error::Other(format!(
                "failed to remove stale socket {}: {error}",
                socket_path.display()
            ))
        })?;
    }

    // Runtime records are owned by the holder of the profile lock. In particular, a
    // second start/stop command must not unlink the socket while a new daemon binds it.
    let runtime = DaemonRuntimeGuard::new(socket_path.clone(), pid_path.clone());
    match fs::remove_file(&pid_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::Other(format!(
                "failed to remove stale PID record {}: {error}",
                pid_path.display()
            )));
        }
    }
    let mcp_runtime = start_mcp_runtime(profile, 0)?;
    let sessions: SharedSessions =
        Arc::new((Mutex::new(SessionRegistry::default()), Condvar::new()));
    let router = RouterHandle::start(profile.clone(), mcp_runtime, Arc::clone(&sessions));

    let listener = bind_daemon_listener_and_record_pid(&socket_path, &pid_path)?;

    let sessions_for_reaper = Arc::clone(&sessions);
    let router_for_reaper = router.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(session_reaper_interval());
            let cleanup = {
                let (lock, _) = &*sessions_for_reaper;
                lock.lock()
                    .map(|mut registry| registry.reap_expired(session_idle_ttl()))
                    .unwrap_or_default()
            };
            let _ = router_for_reaper.close_pages(cleanup);
            router_for_reaper.recycle_grown_mcp();
        }
    });

    let daemon_result = serve_daemon_listener(&listener, &router, &sessions, profile);

    drop(runtime);
    record_daemon_exit(profile, &daemon_result);
    daemon_result
}

pub(crate) fn serve_daemon_listener(
    listener: &UnixListener,
    router: &RouterHandle,
    sessions: &SharedSessions,
    profile: &Profile,
) -> Result<()> {
    let stopping = Arc::new(AtomicBool::new(false));
    let (stop_tx, stop_rx) = mpsc::channel::<Result<()>>();
    let mut daemon_result = Ok(());
    while !stopping.load(Ordering::SeqCst) {
        if let Ok(result) = stop_rx.try_recv() {
            if daemon_result.is_ok() && result.is_err() {
                daemon_result = result;
            }
            break;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(error) => {
                eprintln!("warning: failed to accept daemon client: {error}");
                continue;
            }
        };
        if let Err(error) = stream.set_nonblocking(false) {
            eprintln!("warning: failed to configure daemon client stream: {error}");
            continue;
        }
        let router = router.clone();
        let sessions = Arc::clone(sessions);
        let profile = profile.clone();
        let stop_tx = stop_tx.clone();
        let stopping = Arc::clone(&stopping);
        thread::spawn(
            move || match handle_daemon_client(stream, router, &sessions, &profile) {
                Ok(false) => {}
                Ok(true) => {
                    let _ = stop_tx.send(Ok(()));
                    stopping.store(true, Ordering::SeqCst);
                }
                Err(DaemonError::Client(message)) => {
                    eprintln!(
                        "warning: daemon client connection failed: {}",
                        crate::router::log_escape(&message)
                    );
                }
                Err(DaemonError::Fatal(message)) => {
                    eprintln!("error: daemon client fatal error: {message}");
                    let _ = stop_tx.send(Err(Error::Other(message)));
                    stopping.store(true, Ordering::SeqCst);
                }
            },
        );
    }

    while let Ok(result) = stop_rx.try_recv() {
        if daemon_result.is_ok() && result.is_err() {
            daemon_result = result;
        }
    }
    daemon_result
}

pub(crate) fn bind_daemon_listener_and_record_pid(
    socket_path: &Path,
    pid_path: &Path,
) -> Result<UnixListener> {
    let listener = UnixListener::bind(socket_path).map_err(|error| {
        Error::Other(format!("failed to bind {}: {error}", socket_path.display()))
    })?;
    let result = (|| -> Result<()> {
        set_private_file_permissions(socket_path)?;
        listener.set_nonblocking(true).map_err(|error| {
            Error::Other(format!(
                "failed to configure {}: {error}",
                socket_path.display()
            ))
        })?;
        write_private_file_atomically(pid_path, format!("{}\n", std::process::id()).as_bytes())
    })();
    if let Err(error) = result {
        drop(listener);
        let _ = fs::remove_file(socket_path);
        let _ = fs::remove_file(pid_path);
        return Err(error);
    }
    Ok(listener)
}

pub(crate) struct DaemonRuntimeGuard {
    socket_path: PathBuf,
    pid_path: PathBuf,
}

impl DaemonRuntimeGuard {
    fn new(socket_path: PathBuf, pid_path: PathBuf) -> Self {
        Self {
            socket_path,
            pid_path,
        }
    }
}

impl Drop for DaemonRuntimeGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_file(&self.pid_path);
    }
}

pub(crate) fn initialize_daemon_mcp(
    mcp_stdin: &mut impl Write,
    mcp_reader: &mut impl BufRead,
) -> Result<()> {
    write_json_line(mcp_stdin, &mcp_initialize_request("chrome-devtools-daemon"))
        .map_err(Error::Target)?;
    read_response(mcp_reader, mcp_stdin, 1).map_err(Error::Target)?;
    write_json_line(
        mcp_stdin,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
    )
    .map_err(Error::Target)
}

pub(crate) fn call_daemon(profile: &Profile, session_id: &str) -> Result<()> {
    ensure_daemon(profile)?;
    let socket_path = daemon_socket_path(profile)?;
    let mut stream = UnixStream::connect(&socket_path).map_err(|error| {
        Error::Target(format!(
            "failed to connect {}: {error}",
            socket_path.display()
        ))
    })?;
    let mut read_stream = stream
        .try_clone()
        .map_err(|error| Error::Other(format!("failed to clone daemon stream: {error}")))?;
    let mut daemon_reader = BufReader::new(&mut read_stream);

    bind_session(&mut stream, &mut daemon_reader, session_id, &profile.name)?;

    let (input_finished, input_result) = mpsc::channel();
    thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let result = std::io::copy(&mut stdin, &mut stream)
            .map_err(|error| Error::Target(format!("failed to send daemon request: {error}")));
        // Publish the result before EOF can make the peer close its response stream.
        let _ = input_finished.send(result);
        let _ = stream.shutdown(Shutdown::Write);
    });

    let mut stdout = std::io::stdout().lock();
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = crate::router::read_bounded_line(
            &mut daemon_reader,
            &mut line,
            crate::router::MAX_MCP_LINE_BYTES,
            "daemon response",
        )
        .map_err(|error| Error::Target(format!("failed to read daemon response: {error}")))?;
        if bytes == 0 {
            break;
        }
        stdout
            .write_all(line.as_bytes())
            .and_then(|_| stdout.flush())
            .map_err(|error| Error::Other(format!("failed to write stdout: {error}")))?;
    }

    // If the daemon closes first, stdin can still be held open by the caller. Do
    // not wait for its reader: this streaming command exits the CLI process now.
    if let Ok(result) = input_result.try_recv() {
        result?;
    }
    Ok(())
}

pub(crate) fn bind_session(
    stream: &mut UnixStream,
    reader: &mut impl BufRead,
    session_id: &str,
    profile_name: &str,
) -> Result<()> {
    crate::router::validate_session_id(session_id).map_err(Error::Parameter)?;
    let timeout = bind_timeout();
    let _ = stream.set_read_timeout(Some(timeout));
    let request = format!(
        "__chrome_devtools_daemon__:bind session={session_id} pid={}\n",
        std::process::id()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|error| Error::Target(format!("failed to send bind request: {error}")))?;
    let mut response = String::new();
    let bytes = crate::router::read_bounded_line(
        reader,
        &mut response,
        crate::router::MAX_DAEMON_CLIENT_LINE_BYTES,
        "bind response",
    )
    .map_err(|error| {
        if is_timeout_error(&error) {
            Error::Busy(format!(
                "{DAEMON_BUSY_PREFIX}: bind not acknowledged within {}s; retry shortly (raise CHROME_DEVTOOLS_BIND_TIMEOUT_SECS to wait longer)",
                timeout.as_secs()
            ))
        } else {
            Error::Target(format!("failed to read bind response: {error}"))
        }
    })?;
    if bytes == 0 {
        return Err(Error::Target(
            "daemon closed connection before bind response".to_string(),
        ));
    }
    let response = response.trim_end_matches(['\r', '\n']);
    if let Some(message) = crate::router::decode_control_error(response) {
        if message.starts_with("unknown session") {
            return Err(Error::Target(format!(
                "{message}; mint a new one: chrome-devtools session create-session --profile {profile_name}"
            )));
        }
        if message.starts_with("session in use") {
            return Err(Error::Target(format!(
                "{message}; another invocation is bound to this session, wait for it or mint a separate one: chrome-devtools session create-session --profile {profile_name}"
            )));
        }
        return Err(Error::Target(message));
    }
    if !response.starts_with("bound=") {
        return Err(Error::Target(format!(
            "unexpected bind response: {response}"
        )));
    }
    let _ = stream.set_read_timeout(None);
    Ok(())
}

pub(crate) fn list_mcp_tools_via_daemon(profile: &Profile) -> Result<String> {
    ensure_daemon(profile)?;
    let request = format!(
        "{}\n{}\n{}\n",
        mcp_initialize_request("chrome-devtools"),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
    );
    let response = send_daemon_request(profile, &request)?;
    response
        .lines()
        .rev()
        .find(|line| extract_jsonrpc_id(line) == Some(2))
        .map(str::to_string)
        .ok_or_else(|| {
            Error::Target(format!(
                "daemon returned no tools/list response: {response}"
            ))
        })
}

pub(crate) fn ensure_daemon(profile: &Profile) -> Result<()> {
    if daemon_socket_path(profile)?.exists() {
        match send_daemon_control(profile, "status") {
            Ok(response) if response.contains("daemon=ready") => {
                warn_on_version_mismatch(profile, &response);
                return Ok(());
            }
            Err(Error::Busy(_)) => return Ok(()),
            _ => {}
        }
    }
    start_daemon(profile).map(|_| ())
}

pub(crate) fn warn_on_version_mismatch(profile: &Profile, status_response: &str) {
    let daemon_version = parse_status_field(status_response, "version=");
    let cli_version = env!("CARGO_PKG_VERSION");
    match daemon_version {
        Some(version) if version == cli_version => {}
        Some(version) => eprintln!(
            "warning: daemon for profile {} runs chrome-devtools {version} but this CLI is {cli_version}; restart it when idle: chrome-devtools daemon stop-daemon --profile {}",
            profile.name, profile.name
        ),
        None => eprintln!(
            "warning: daemon for profile {} was started by an older chrome-devtools than this CLI ({cli_version}); restart it when idle: chrome-devtools daemon stop-daemon --profile {}",
            profile.name, profile.name
        ),
    }
}

pub(crate) fn parse_status_field<'a>(response: &'a str, prefix: &str) -> Option<&'a str> {
    response
        .split_whitespace()
        .find_map(|part| part.strip_prefix(prefix))
}

pub(crate) fn is_daemon_ready(profile: &Profile) -> Result<bool> {
    let socket_path = daemon_socket_path(profile)?;
    if !socket_path.exists() {
        return Ok(false);
    }
    match send_daemon_control(profile, "status") {
        Ok(response) => Ok(response.contains("daemon=ready")),
        Err(Error::Busy(_)) => Ok(true),
        Err(_) => Ok(false),
    }
}

pub(crate) enum DaemonStop {
    Stopped,
    Refused(String),
}

pub(crate) fn stop_daemon(profile: &Profile, force: bool) -> Result<DaemonStop> {
    if is_daemon_ready(profile)? {
        let command = if force { "stop force" } else { "stop" };
        let response = send_daemon_control(profile, command)?;
        if let Some(message) =
            crate::router::decode_control_error(response.trim_end_matches(['\r', '\n']))
        {
            return Ok(DaemonStop::Refused(message));
        }
        wait_for_daemon_stop(profile, Duration::from_secs(5))?;
        return Ok(DaemonStop::Stopped);
    }

    let pid_path = daemon_pid_path(profile)?;
    if let Some(pid) = read_pid_file(&pid_path).filter(|pid| process_exists(*pid)) {
        // A numeric PID in a stale file may have been reused for an unrelated process.
        // Only a daemon that answers on its control socket can be stopped here.
        return Ok(DaemonStop::Refused(format!(
            "daemon for profile {} is not responding; will not signal unverified PID {pid} from {}; inspect the local records with 'chrome-devtools profile doctor'",
            profile.name,
            pid_path.display()
        )));
    }
    Ok(DaemonStop::Stopped)
}

pub(crate) fn wait_for_daemon_stop(profile: &Profile, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if !is_daemon_ready(profile)? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(Error::Target(format!(
        "daemon did not stop within {} seconds",
        timeout.as_secs()
    )))
}

pub(crate) const DAEMON_BUSY_PREFIX: &str = "daemon busy";

pub(crate) fn control_timeout() -> Duration {
    timeout_from_env("CHROME_DEVTOOLS_CONTROL_TIMEOUT_SECS", 10)
}

pub(crate) fn bind_timeout() -> Duration {
    timeout_from_env("CHROME_DEVTOOLS_BIND_TIMEOUT_SECS", 120)
}

pub(crate) fn timeout_from_value(raw: Option<&str>, default_secs: u64) -> Duration {
    raw.and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(default_secs))
}

pub(crate) fn timeout_from_env(variable: &str, default_secs: u64) -> Duration {
    timeout_from_value(env::var(variable).ok().as_deref(), default_secs)
}

pub(crate) fn is_timeout_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

pub(crate) fn send_daemon_control(profile: &Profile, command: &str) -> Result<String> {
    send_daemon_request(profile, &format!("__chrome_devtools_daemon__:{command}\n"))
}

pub(crate) fn send_daemon_request(profile: &Profile, request: &str) -> Result<String> {
    let socket_path = daemon_socket_path(profile)?;
    let mut stream = UnixStream::connect(&socket_path).map_err(|error| {
        Error::Target(format!(
            "failed to connect {}: {error}",
            socket_path.display()
        ))
    })?;
    let timeout = control_timeout();
    let _ = stream.set_read_timeout(Some(timeout));
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.shutdown(Shutdown::Write))
        .map_err(|error| Error::Target(format!("failed to send daemon request: {error}")))?;
    let mut response = String::new();
    let max_bytes = crate::router::MAX_DAEMON_CLIENT_LINE_BYTES;
    match std::io::Read::take(&mut stream, (max_bytes as u64).saturating_add(1))
        .read_to_string(&mut response)
    {
        Ok(bytes) if bytes > max_bytes => Err(Error::Target(format!(
            "failed to read daemon response: response exceeds maximum size of {max_bytes} bytes"
        ))),
        Ok(_) => Ok(response),
        Err(error) if is_timeout_error(&error) => Err(Error::Busy(format!(
            "{DAEMON_BUSY_PREFIX}: no response within {}s; another client is likely using the daemon, retry shortly (raise CHROME_DEVTOOLS_CONTROL_TIMEOUT_SECS to wait longer)",
            timeout.as_secs()
        ))),
        Err(error) => Err(Error::Target(format!(
            "failed to read daemon response: {error}"
        ))),
    }
}

pub(crate) fn read_pid_file(path: &Path) -> Option<u32> {
    parse_pid(&fs::read_to_string(path).ok()?)
}

pub(crate) fn default_chrome_binary() -> String {
    #[cfg(target_os = "macos")]
    {
        for candidate in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ] {
            if std::path::Path::new(candidate).exists() {
                return candidate.to_string();
            }
        }
    }
    "google-chrome-stable".to_string()
}

pub(crate) fn chrome_extra_args(raw: Option<&str>) -> Vec<String> {
    raw.map(|value| {
        value
            .split_whitespace()
            .map(|arg| arg.to_string())
            .collect()
    })
    .unwrap_or_default()
}

fn open_chrome_log(profile: &Profile) -> Result<fs::File> {
    let _ = ensure_daemon_dir()?;
    let path = chrome_log_path(profile)?;
    if path.exists() {
        let previous = path.with_extension("log.1");
        fs::rename(&path, &previous).map_err(|error| {
            Error::Other(format!(
                "failed to rotate {} to {}: {error}",
                path.display(),
                previous.display()
            ))
        })?;
    }
    open_private_append(&path)
}

pub(crate) fn systemd_scope_unit_name(profile_name: &str, role: &str, nonce: u128) -> String {
    format!(
        "chrome-devtools-{}-{role}-{nonce}.scope",
        safe_lock_name(profile_name)
    )
}

fn has_systemd_user_manager() -> bool {
    cfg!(target_os = "linux")
        && env::var_os("XDG_RUNTIME_DIR")
            .is_some_and(|dir| Path::new(&dir).join("systemd/private").exists())
}

/// Builds the command for a daemon, Chrome or Chrome supervisor process. The process runs in the
/// daemon directory, so it holds no caller directory open and writes any core dump there.
pub(crate) fn own_scope_command(program: &Path, profile_name: &str, role: &str) -> Command {
    let mut command = own_scope_command_in_caller_dir(program, profile_name, role);
    if let Ok(dir) = ensure_daemon_dir() {
        command.current_dir(dir);
    }
    command
}

fn own_scope_command_in_caller_dir(program: &Path, profile_name: &str, role: &str) -> Command {
    if !has_systemd_user_manager() {
        return Command::new(program);
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let mut command = Command::new("systemd-run");
    command
        .arg("--user")
        .arg("--scope")
        .arg("--collect")
        .arg("--quiet")
        .arg(format!(
            "--unit={}",
            systemd_scope_unit_name(profile_name, role, nonce)
        ))
        .arg("--")
        .arg(program);
    command
}

pub(crate) fn profile_wayland_display(profile: &Profile) -> Result<Option<PathBuf>> {
    let Some(raw) = profile.wayland_display.as_deref() else {
        return Ok(None);
    };
    let path = expand_home(raw)?;
    if !path.exists() {
        return Err(Error::Target(format!(
            "wayland_display {} of profile {} does not exist; the Wayland compositor that owns the socket must be running; start it, or change wayland_display in ~/{CONFIG_RELATIVE_PATH}",
            path.display(),
            profile.name
        )));
    }
    Ok(Some(path))
}

pub(crate) fn apply_wayland_display(command: &mut Command, wayland_display: Option<&Path>) {
    if let Some(path) = wayland_display {
        command
            .env("WAYLAND_DISPLAY", path)
            .env_remove("DISPLAY")
            .arg("--ozone-platform=wayland");
    }
}

pub(crate) fn reusable_chrome_port(profile: &Profile) -> Result<Option<u16>> {
    if let Some(port) = read_runtime_port(profile) {
        if is_devtools_ready(port) {
            return Ok(Some(port));
        }
    }

    if let Some(port) = find_running_chrome_port(profile) {
        if is_devtools_ready(port) {
            write_runtime_port(profile, port)?;
            return Ok(Some(port));
        }
    }

    Ok(None)
}

/// Starts Chrome for the profile unless one already answers, in the profile's default display
/// mode (see default_display_mode_for).
pub(crate) fn ensure_chrome(profile: &Profile) -> Result<u16> {
    ensure_chrome_with_display(profile, default_display_mode_for(profile)?)
}

pub(crate) fn ensure_chrome_with_display(profile: &Profile, mode: DisplayMode) -> Result<u16> {
    if let Some(port) = reusable_chrome_port(profile)? {
        return Ok(port);
    }
    let target = resolve_launch_target(profile, mode)?;
    launch_chrome(profile, &target)
}

pub(crate) fn launch_chrome(profile: &Profile, target: &LaunchTarget) -> Result<u16> {
    let port = pick_free_port()?;
    let user_data_dir = expand_home(&profile.user_data_dir)?;
    if profile
        .user_data_dir
        .starts_with(PROFILE_USER_DATA_DIR_PREFIX)
    {
        if let Some(profiles_dir) = user_data_dir.parent() {
            if let Some(config_root) = profiles_dir.parent() {
                ensure_private_dir(config_root)?;
            }
            ensure_private_dir(profiles_dir)?;
        }
    }
    ensure_private_dir(&user_data_dir)?;
    let log = open_chrome_log(profile)?;
    let log_for_stderr = log
        .try_clone()
        .map_err(|error| Error::Other(format!("failed to clone Chrome log handle: {error}")))?;

    let mut command = match target {
        LaunchTarget::OnDemandSellaite(_) => {
            let current_exe = env::current_exe().map_err(|error| {
                Error::Other(format!("failed to locate current executable: {error}"))
            })?;
            let mut command = own_scope_command(&current_exe, &profile.name, "chrome");
            command
                .arg("daemon")
                .arg("run-sellaite-chrome")
                .arg("--profile")
                .arg(&profile.name)
                .arg("--port")
                .arg(port.to_string())
                .process_group(0);
            command
        }
        LaunchTarget::Host | LaunchTarget::ExternalWayland(_) => {
            let chrome = chrome_program();
            let mut command = own_scope_command(Path::new(&chrome), &profile.name, "chrome");
            command.args(chrome_args(port, &user_data_dir));
            match target {
                LaunchTarget::ExternalWayland(path) => {
                    apply_wayland_display(&mut command, Some(path))
                }
                _ => apply_host_display(&mut command),
            }
            command
        }
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_for_stderr))
        .spawn()
        .map_err(|error| match target {
            LaunchTarget::OnDemandSellaite(_) => Error::Target(format!(
                "failed to start the sellaite Chrome supervisor: {error}"
            )),
            _ => Error::Target(format!("failed to start Chrome: {error}")),
        })?;

    let supervised = matches!(target, LaunchTarget::OnDemandSellaite(_));
    let ready = wait_for_chrome_start(port, &mut child, supervised, DEVTOOLS_READY_TIMEOUT);
    if let Err(reason) = ready {
        if supervised && matches!(child.try_wait(), Ok(None)) {
            send_sigterm(child.id());
        }
        thread::spawn(move || {
            let _ = child.wait();
        });
        let log_path = chrome_log_path(profile)?;
        return Err(Error::Target(format!(
            "{reason}; Chrome log {}:\n{}",
            log_path.display(),
            log_tail(&log_path, 20)
        )));
    }
    // Reap the child when it exits, so a long-lived daemon keeps no zombie.
    thread::spawn(move || {
        let _ = child.wait();
    });
    write_runtime_port(profile, port)?;
    Ok(port)
}

pub(crate) const DEVTOOLS_READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits for the DevTools port, failing as soon as the spawned process exits: the supervisor of
/// an on-demand desktop on any exit, Chrome itself on a failed exit.
fn wait_for_chrome_start(
    port: u16,
    child: &mut Child,
    supervised: bool,
    timeout: Duration,
) -> Result<()> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if is_devtools_ready(port) {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            if supervised {
                return Err(Error::Target(format!(
                    "the sellaite Chrome supervisor exited with {status} before Chrome DevTools became ready on port {port}"
                )));
            }
            if !status.success() {
                return Err(Error::Target(format!(
                    "Chrome exited with {status} before DevTools became ready on port {port}"
                )));
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(Error::Target(format!(
        "Chrome DevTools did not become ready on port {port} within {} seconds",
        timeout.as_secs()
    )))
}

pub(crate) fn log_tail(path: &Path, lines: usize) -> String {
    let content = fs::read_to_string(path).unwrap_or_default();
    let all = content.lines().collect::<Vec<_>>();
    all[all.len().saturating_sub(lines)..].join("\n")
}

pub(crate) fn exec_mcp(profile: &Profile) -> Result<()> {
    let status = mcp_command(profile)?
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| Error::Other(format!("failed to run chrome-devtools-mcp: {error}")))?;

    if status.success() {
        Ok(())
    } else {
        Err(Error::Target(format!(
            "chrome-devtools-mcp exited with {status}"
        )))
    }
}

pub(crate) fn list_mcp_tools(profile: &Profile) -> Result<String> {
    let mut child = mcp_command(profile)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| Error::Other(format!("failed to run chrome-devtools-mcp: {error}")))?;

    let result =
        (|| {
            let mut stdin = child.stdin.take().ok_or_else(|| {
                Error::Other("failed to open chrome-devtools-mcp stdin".to_string())
            })?;
            let stdout = child.stdout.take().ok_or_else(|| {
                Error::Other("failed to open chrome-devtools-mcp stdout".to_string())
            })?;
            let mut reader = BufReader::new(stdout);

            write_json_line(&mut stdin, &mcp_initialize_request("chrome-devtools"))?;
            read_response(&mut reader, &mut stdin, 1)?;

            write_json_line(
                &mut stdin,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
            )?;
            write_json_line(
                &mut stdin,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            )?;

            read_response(&mut reader, &mut stdin, 2)
        })();
    terminate_child(&mut child);
    result.map_err(Error::Target)
}

pub(crate) const DEFAULT_MCP_VERSION: &str = "1.17.0";

pub(crate) fn validate_mcp_max_old_space_mb(raw: Option<&str>) -> Result<u64> {
    let Some(raw) = raw else {
        return Ok(2048);
    };
    raw.parse::<u64>().ok().filter(|v| *v > 0).ok_or_else(|| {
        Error::Parameter(format!(
            "invalid CHROME_DEVTOOLS_MCP_MAX_OLD_SPACE_MB {raw:?}; expected a positive integer"
        ))
    })
}

pub(crate) fn validate_mcp_version(raw: Option<&str>) -> Result<String> {
    let value = raw.unwrap_or(DEFAULT_MCP_VERSION);
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(Error::Parameter(format!(
            "invalid CHROME_DEVTOOLS_MCP_VERSION {value:?}; expected characters in [A-Za-z0-9._-]"
        )));
    }
    Ok(value.to_string())
}

pub(crate) fn daemon_mcp_command(profile: &Profile) -> Result<Command> {
    let mut command = mcp_command(profile)?;
    command
        .arg("--pageIdRouting")
        .arg("--experimentalStructuredContent");
    Ok(command)
}

pub(crate) fn mcp_command(profile: &Profile) -> Result<Command> {
    let mut command = if let Ok(program) = env::var("CHROME_DEVTOOLS_MCP_COMMAND") {
        Command::new(program)
    } else {
        let raw_version = env::var("CHROME_DEVTOOLS_MCP_VERSION").ok();
        let version = validate_mcp_version(raw_version.as_deref())?;
        let mut command = Command::new("npx");
        command
            .arg("-y")
            .arg(format!("chrome-devtools-mcp@{version}"));
        command
    };
    let raw_max = env::var("CHROME_DEVTOOLS_MCP_MAX_OLD_SPACE_MB").ok();
    let max_old_space_mb = validate_mcp_max_old_space_mb(raw_max.as_deref())?;
    let node_options = format!("--max-old-space-size={max_old_space_mb}");
    let merged = match env::var("NODE_OPTIONS") {
        Ok(existing) if !existing.is_empty() => format!("{existing} {node_options}"),
        _ => node_options,
    };
    command.env("NODE_OPTIONS", merged);
    let port = current_port(profile).ok_or_else(|| {
        Error::Target(format!(
            "missing DevTools runtime port for profile {}; run ensure_chrome before starting MCP",
            profile.name
        ))
    })?;
    command
        .arg("--browser-url")
        .arg(format!("http://127.0.0.1:{port}"))
        .arg("--no-usage-statistics")
        .arg("--no-performance-crux");
    Ok(command)
}

pub(crate) fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn find_running_chrome_port(profile: &Profile) -> Option<u16> {
    let user_data_dir = expand_home(&profile.user_data_dir).ok()?;
    let needle = format!("--user-data-dir={}", user_data_dir.display());

    for cmdline in list_browser_cmdlines() {
        if cmdline.contains("--type=") {
            continue;
        }
        if !cmdline_has_arg(&cmdline, &needle) {
            continue;
        }
        if let Some(port) = extract_remote_debugging_port(&cmdline) {
            return Some(port);
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn list_browser_cmdlines() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let cmdline: String = bytes
            .iter()
            .map(|&b| if b == 0 { ' ' } else { b as char })
            .collect();
        out.push(cmdline);
    }
    out
}

#[cfg(target_os = "macos")]
pub(crate) fn list_browser_cmdlines() -> Vec<String> {
    let Ok(output) = Command::new("ps").args(["-ax", "-o", "command="]).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|s| s.to_string())
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn list_browser_cmdlines() -> Vec<String> {
    Vec::new()
}

pub(crate) fn extract_remote_debugging_port(cmdline: &str) -> Option<u16> {
    let prefix = "--remote-debugging-port=";
    let start = cmdline.find(prefix)? + prefix.len();
    let rest = &cmdline[start..];
    let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

pub(crate) fn stop_profile(profile: &Profile) -> Result<bool> {
    let user_data_dir = expand_home(&profile.user_data_dir)?;
    let pattern = user_data_dir_pkill_pattern(&user_data_dir);

    let status = Command::new("pkill")
        .arg("-f")
        .arg("--")
        .arg(&pattern)
        .status()
        .map_err(|error| Error::Other(format!("failed to run pkill: {error}")))?;

    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Other(format!("pkill exited with {status}"))),
    }
}

pub(crate) fn is_devtools_ready(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(250)) else {
        return false;
    };

    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let request = b"GET /json/version HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if stream.write_all(request).is_err() {
        return false;
    }

    let mut response = [0; 4096];
    let Ok(bytes) = stream.read(&mut response) else {
        return false;
    };

    String::from_utf8_lossy(&response[..bytes]).contains("200 OK")
}

/// Whether cmdline (arguments joined by spaces) has arg as a whole argument, so
/// `--user-data-dir=/p/conao3` does not match `--user-data-dir=/p/conao3-screen`.
pub(crate) fn cmdline_has_arg(cmdline: &str, arg: &str) -> bool {
    cmdline.match_indices(arg).any(|(start, _)| {
        let before = cmdline[..start].chars().next_back();
        let after = cmdline[start + arg.len()..].chars().next();
        before.is_none_or(char::is_whitespace) && after.is_none_or(char::is_whitespace)
    })
}

/// A `pkill -f` pattern (an extended regex) matching exactly this --user-data-dir argument.
pub(crate) fn user_data_dir_pkill_pattern(user_data_dir: &Path) -> String {
    let mut escaped = String::new();
    for character in user_data_dir.display().to_string().chars() {
        if "\\.^$|?*+()[]{}".contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    format!("--user-data-dir={escaped}( |$)")
}
