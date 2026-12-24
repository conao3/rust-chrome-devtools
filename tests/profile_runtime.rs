use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIG: &str = "[[profiles]]\nname = \"default\"\n";
const DIRECT: &[&str] = &["mcp", "forward-direct-requests", "--profile", "default"];

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "cdt-r{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn daemon_file(&self, name: &str) -> PathBuf {
        self.0.join(".cache/chrome-devtools/daemons").join(name)
    }

    fn lock_file(&self) -> PathBuf {
        self.0.join(".cache/chrome-devtools/locks/default.lock")
    }

    fn config(&self, content: &str) {
        write(&self.0.join(".config/chrome-devtools/config.toml"), content);
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_chrome-devtools"));
        cmd.env("HOME", &self.0)
            .env("TMPDIR", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join(".config"))
            .env("XDG_CACHE_HOME", self.0.join(".cache"))
            .env("XDG_RUNTIME_DIR", self.0.join("run"))
            .env("CHROME", "/nonexistent-chrome-for-tests")
            .env("CHROME_DEVTOOLS_MCP_COMMAND", "true")
            .env("CHROME_DEVTOOLS_SELLAITE_COMMAND", "")
            .env("CHROME_DEVTOOLS_LOCK_TIMEOUT_SECS", "0")
            .env_remove("CHROME_DEVTOOLS_DISPLAY")
            .env_remove("CHROME_DEVTOOLS_CHROME_EXTRA_ARGS")
            .env_remove("CHROME_DEVTOOLS_CONTROL_TIMEOUT_SECS")
            .env_remove("CHROME_DEVTOOLS_BIND_TIMEOUT_SECS");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cli().args(args).output().unwrap()
    }

    fn doctor(&self) -> Value {
        let output = self.run(&["profile", "doctor"]);
        assert_success(&output);
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn reaped_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    assert!(child.wait().unwrap().success());
    child.id()
}

#[test]
fn doctor_missing_config_is_read_only() {
    let env = Sandbox::new();
    let output = env.doctor();
    let profile = &output["Profiles"][0];
    assert_eq!(profile["Profile"], "default");
    for record in ["DaemonPid", "ProfileLock", "DevToolsPort", "DaemonSocket"] {
        assert_eq!(profile[record]["State"], "missing");
    }
    assert_eq!(fs::read_dir(&env.0).unwrap().count(), 0);
}

#[test]
fn doctor_reports_records_without_probing_or_mutating_them() {
    let env = Sandbox::new();
    env.config(&format!("{CONFIG}\n[[profiles]]\nname = \"other\"\n"));
    let tcp = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    tcp.set_nonblocking(true).unwrap();
    let port = tcp.local_addr().unwrap().port();
    let dead_pid = reaped_pid();
    write(&env.daemon_file("default.port"), &port.to_string());
    write(&env.daemon_file("default.pid"), &dead_pid.to_string());
    let lock = format!("pid={}\nprofile=default\n", std::process::id());
    write(&env.lock_file(), &lock);
    let socket = UnixListener::bind(env.daemon_file("default.sock")).unwrap();
    socket.set_nonblocking(true).unwrap();

    let output = env.doctor();
    assert_eq!(output["Profiles"].as_array().unwrap().len(), 2);
    let profile = &output["Profiles"][0];
    assert_eq!(profile["DaemonPid"]["State"], "stale");
    assert_eq!(profile["DaemonPid"]["Pid"], dead_pid);
    assert_eq!(profile["ProfileLock"]["State"], "pid-present");
    assert_eq!(profile["DevToolsPort"]["State"], "recorded");
    assert_eq!(profile["DevToolsPort"]["Port"], port);
    assert_eq!(profile["DaemonSocket"]["State"], "present");
    assert_eq!(fs::read_to_string(env.lock_file()).unwrap(), lock);
    assert_eq!(
        fs::read_to_string(env.daemon_file("default.pid")).unwrap(),
        dead_pid.to_string()
    );
    assert_eq!(
        fs::read_to_string(env.daemon_file("default.port")).unwrap(),
        port.to_string()
    );
    assert_eq!(tcp.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_eq!(socket.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    write(&env.daemon_file("default.port"), "0");
    write(&env.daemon_file("default.pid"), "0");
    fs::remove_file(env.lock_file()).unwrap();
    std::os::unix::fs::symlink(env.daemon_file("default.pid"), env.lock_file()).unwrap();
    let output = env.run(&["profile", "doctor", "--profile", "default"]);
    assert_success(&output);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["Profiles"].as_array().unwrap().len(), 1);
    let profile = &value["Profiles"][0];
    assert_eq!(profile["DevToolsPort"]["State"], "invalid");
    assert_eq!(profile["DaemonPid"]["State"], "invalid");
    assert_eq!(profile["ProfileLock"]["State"], "unexpected-type");
}

#[test]
fn profile_arguments_distinguish_malformed_names_from_unknown_names() {
    let env = Sandbox::new();
    env.config(CONFIG);
    for (name, code, expected) in [
        ("../invalid", 252, "invalid profile name"),
        ("absent", 254, "unknown profile: absent"),
    ] {
        let result = env.run(&["profile", "doctor", "--profile", name]);
        assert_eq!(result.status.code(), Some(code));
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected));
    }
    env.config("[[profiles]]\nname = \"../invalid\"\n");
    let result = env.run(&["profile", "list-profiles"]);
    assert_eq!(result.status.code(), Some(252));
    assert!(String::from_utf8_lossy(&result.stderr).contains("line 2: invalid profile name"));
    assert!(!env.0.join(".cache").exists());
}

#[test]
fn exit_codes_separate_configuration_mistakes_from_target_failures() {
    let env = Sandbox::new();
    let check = |command: &mut Command, code: i32, expected: &str| {
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
    };
    let start = ["daemon", "start-daemon", "--profile", "default"];

    env.config("[[profiles]]\nname = \"default\"\nport = 9222\n");
    check(
        env.cli().args(["profile", "list-profiles"]),
        252,
        "line 3: unknown field `port`",
    );

    env.config(CONFIG);
    check(
        env.cli()
            .args(start)
            .env("CHROME_DEVTOOLS_DISPLAY", "sideways"),
        252,
        "is not a display mode",
    );
    check(
        env.cli()
            .args(["profile", "list-profiles"])
            .env_remove("HOME"),
        252,
        "HOME is not set",
    );
    check(env.cli().args(DIRECT), 254, "failed to start Chrome");

    write(
        &env.lock_file(),
        &format!("pid={}\nprofile=default\n", std::process::id()),
    );
    check(env.cli().args(DIRECT), 254, "profile default is locked");

    env.config("[[profiles]]\nname = 'default'\nwayland_display = '/nonexistent/wayland-1'\n");
    check(env.cli().args(start), 254, "does not exist");

    // A file where a directory belongs is a failure of the local system.
    fs::remove_dir_all(env.0.join(".cache")).unwrap();
    write(&env.0.join(".cache"), "");
    env.config(CONFIG);
    check(env.cli().args(start), 255, "failed to create");
}

#[test]
fn stop_daemon_does_not_signal_an_unverified_pid_even_when_forced() {
    let env = Sandbox::new();
    env.config(CONFIG);
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    write(&env.daemon_file("default.pid"), &pid.to_string());
    let output = env.run(&["daemon", "stop-daemon", "--profile", "default", "--force"]);
    let running = child.try_wait().unwrap().is_none();
    if running {
        child.kill().unwrap();
    }
    child.wait().unwrap();
    assert!(
        running,
        "the CLI signaled a process that was not its daemon"
    );
    assert_eq!(output.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&output.stderr).contains("will not signal unverified PID"));
    assert_success(&env.run(&["daemon", "stop-daemon", "--profile", "default"]));
}

#[test]
fn direct_forwarding_serializes_stale_lock_cleanup_and_releases_its_lock_on_exit() {
    let env = Sandbox::new();
    env.config(CONFIG);
    let lock_path = env.lock_file();
    let stale = format!("pid={}\nprofile=default\n", reaped_pid());
    write(&lock_path, &stale);
    let guard = fs::File::create(lock_path.with_extension("lock.guard")).unwrap();
    guard.lock().unwrap();
    let result = env.run(DIRECT);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("is locked"));
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), stale);
    drop(guard);

    // This one request is the wrapper's readiness check. The fake MCP command only exits.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    write(
        &env.daemon_file("default.port"),
        &listener.local_addr().unwrap().port().to_string(),
    );
    let server = thread::spawn(move || {
        let start = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock && start.elapsed() < TEST_TIMEOUT =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("no readiness request: {error}"),
            }
        };
        stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let mut first_line = String::new();
        BufReader::new(&stream).read_line(&mut first_line).unwrap();
        assert!(first_line.starts_with("GET /json/version "));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        // The client closes after reading the response; drain the remaining request headers.
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
    });
    assert_success(&env.run(DIRECT));
    server.join().unwrap();
    assert!(
        !lock_path.exists(),
        "successful direct forwarding left a lock"
    );
}

fn accept(listener: &UnixListener) -> UnixStream {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
                return stream;
            }
            Err(error)
                if error.kind() == ErrorKind::WouldBlock && start.elapsed() < TEST_TIMEOUT =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("no CLI connection: {error}"),
        }
    }
}

fn wait_for_exit(mut child: Child) -> Output {
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() >= TEST_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("forward-requests did not exit after daemon EOF");
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn forwarding_drains_output_after_input_eof_and_exits_when_daemon_closes_first() {
    let request = "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n";
    let response = "{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n";
    for stdin_eof_first in [true, false] {
        let env = Sandbox::new();
        env.config(CONFIG);
        let path = env.daemon_file("default.sock");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            {
                let mut status = accept(&listener);
                let mut line = String::new();
                BufReader::new(&status).read_line(&mut line).unwrap();
                assert!(line.ends_with(":status\n"), "{line:?}");
                writeln!(status, "daemon=ready version={}", env!("CARGO_PKG_VERSION")).unwrap();
            }
            let connection = accept(&listener);
            let mut reader = BufReader::new(&connection);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains(":bind session=sess-fixture "));
            (&connection).write_all(b"bound=sess-fixture\n").unwrap();
            if stdin_eof_first {
                let mut received = String::new();
                reader.read_to_string(&mut received).unwrap();
                assert_eq!(received, request);
            }
            (&connection).write_all(response.as_bytes()).unwrap();
        });
        let mut child = env
            .cli()
            .args([
                "mcp",
                "forward-requests",
                "--profile",
                "default",
                "--session-id",
                "sess-fixture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take();
        if stdin_eof_first {
            input.take().unwrap().write_all(request.as_bytes()).unwrap();
        }
        // In the daemon-first case, the handle remains open for the whole wait.
        let output = wait_for_exit(child);
        drop(input);
        server.join().unwrap();
        assert_success(&output);
        assert_eq!(String::from_utf8(output.stdout).unwrap(), response);
    }
}

#[test]
fn production_profile_lock_round_trips_through_doctor_and_reclaims_after_sigkill() {
    let env = Sandbox::new();
    env.config(CONFIG);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    write(
        &env.daemon_file("default.port"),
        &listener.local_addr().unwrap().port().to_string(),
    );

    let mut holder = env.cli().args(DIRECT).spawn().unwrap();
    let holder_pid = holder.id();
    let start = Instant::now();
    let held_stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == ErrorKind::WouldBlock && start.elapsed() < TEST_TIMEOUT =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("holder did not probe DevTools after acquiring lock: {error}"),
        }
    };

    let lock_path = env.lock_file();
    let real_lock_content = fs::read_to_string(&lock_path).unwrap();
    assert!(
        !real_lock_content.contains("\\n"),
        "production lock contained literal backslash-n: {real_lock_content:?}"
    );
    assert!(
        real_lock_content.contains(&format!("pid={holder_pid}\n")),
        "unexpected lock content: {real_lock_content:?}"
    );

    let live_doctor = env.doctor();
    assert_eq!(
        live_doctor["Profiles"][0]["ProfileLock"]["State"],
        "pid-present"
    );
    assert_eq!(live_doctor["Profiles"][0]["ProfileLock"]["Pid"], holder_pid);

    holder.kill().unwrap();
    holder.wait().unwrap();
    drop(held_stream);
    assert!(
        lock_path.exists(),
        "SIGKILL must leave the lock file behind"
    );

    let stale_doctor = env.doctor();
    assert_eq!(stale_doctor["Profiles"][0]["ProfileLock"]["State"], "stale");
    assert_eq!(
        stale_doctor["Profiles"][0]["ProfileLock"]["Pid"],
        holder_pid
    );

    // Verify PID reuse protection: a live PID with a mismatched start_token is reported stale.
    write(
        &lock_path,
        &format!(
            "pid={}\nstart_token=reused-token-mismatch\nprofile=default\n",
            std::process::id()
        ),
    );
    let reused_doctor = env.doctor();
    assert_eq!(
        reused_doctor["Profiles"][0]["ProfileLock"]["State"],
        "stale"
    );

    // Restore the real SIGKILLed lock content and verify immediate reclamation.
    write(&lock_path, &real_lock_content);
    let server = thread::spawn(move || {
        let start = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock && start.elapsed() < TEST_TIMEOUT =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("no readiness request during reclaim: {error}"),
            }
        };
        stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let mut first_line = String::new();
        BufReader::new(&stream).read_line(&mut first_line).unwrap();
        assert!(first_line.starts_with("GET /json/version "));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
    });

    let reclaim_started = Instant::now();
    let output = env
        .cli()
        .env("CHROME_DEVTOOLS_LOCK_TIMEOUT_SECS", "5")
        .args(DIRECT)
        .output()
        .unwrap();
    let elapsed = reclaim_started.elapsed();
    server.join().unwrap();
    assert_success(&output);
    assert!(
        elapsed < Duration::from_secs(2),
        "stale lock reclamation took too long: {elapsed:?}"
    );
    assert!(!lock_path.exists());
}

#[test]
fn runtime_directories_and_files_enforce_private_permissions_under_zero_umask() {
    use std::os::unix::fs::PermissionsExt;
    let env = Sandbox::new();
    let exe = env!("CARGO_BIN_EXE_chrome-devtools");
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "umask 0000 && exec \"{exe}\" profile list-profiles"
        ))
        .env("HOME", &env.0)
        .env("TMPDIR", &env.0)
        .output()
        .unwrap();
    assert_success(&output);

    for dir in [
        env.0.join(".config/chrome-devtools"),
        env.0.join(".config/chrome-devtools/profiles"),
        env.0.join(".config/chrome-devtools/profiles/default"),
    ] {
        let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "unexpected mode {mode:o} on {}", dir.display());
    }
    let config_mode = fs::symlink_metadata(env.0.join(".config/chrome-devtools/config.toml"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(config_mode, 0o600, "unexpected config mode {config_mode:o}");

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    write(&env.daemon_file("default.port"), &port.to_string());
    let mut holder = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "umask 0000 && exec \"{exe}\" mcp forward-direct-requests --profile default"
        ))
        .env("HOME", &env.0)
        .env("TMPDIR", &env.0)
        .env("CHROME_DEVTOOLS_MCP_COMMAND", "true")
        .spawn()
        .unwrap();
    let start = Instant::now();
    let held = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == ErrorKind::WouldBlock && start.elapsed() < TEST_TIMEOUT =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("holder did not connect: {error}"),
        }
    };
    for dir in [
        env.0.join(".cache/chrome-devtools"),
        env.0.join(".cache/chrome-devtools/locks"),
    ] {
        let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "unexpected mode {mode:o} on {}", dir.display());
    }
    for file in [
        env.lock_file(),
        env.lock_file().with_extension("lock.guard"),
    ] {
        let mode = fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "unexpected mode {mode:o} on {}",
            file.display()
        );
    }
    let _ = holder.kill();
    let _ = holder.wait();
    drop(held);
}

#[test]
fn newline_injected_session_ids_are_rejected_with_parameter_exit_code() {
    let env = Sandbox::new();
    env.config(CONFIG);
    let injected = "sess-1\n__chrome_devtools_daemon__:stop force";
    for args in [
        vec![
            "session",
            "close-session",
            "--profile",
            "default",
            "--session-id",
            injected,
        ],
        vec![
            "mcp",
            "forward-requests",
            "--profile",
            "default",
            "--session-id",
            injected,
        ],
        vec![
            "mcp",
            "run-batch",
            "--profile",
            "default",
            "--session-id",
            injected,
            "--steps",
            r#"[{"Type":"tool","Name":"take_snapshot"}]"#,
        ],
    ] {
        let output = env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(252),
            "expected exit 252 for {args:?}, got {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn run_batch_failure_honors_output_format_and_reports_unwritable_output_file() {
    let env = Sandbox::new();
    env.config(CONFIG);

    // 1. --output text on failed run-batch formats via OutputFormat::Text rather than pretty JSON.
    let text_out = env.run(&[
        "--output",
        "text",
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        "sess-1",
        "--steps",
        r#"[{"Type":"tool","Name":"list_pages"}]"#,
    ]);
    assert!(!text_out.status.success());
    let stdout_text = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        !stdout_text.trim_start().starts_with('{'),
        "expected text output instead of JSON, got: {stdout_text}"
    );
    assert!(
        stdout_text.contains("failed to start Chrome") || stdout_text.contains("failed to start"),
        "expected error message in text stdout, got: {stdout_text}"
    );

    // 2. --output table on failed run-batch renders closed table blocks.
    let table_out = env.run(&[
        "--output",
        "table",
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        "sess-1",
        "--steps",
        r#"[{"Type":"tool","Name":"list_pages"}]"#,
    ]);
    assert!(!table_out.status.success());
    let stdout_table = String::from_utf8_lossy(&table_out.stdout);
    assert!(stdout_table.contains("RunBatch"), "{stdout_table}");
    assert!(stdout_table.contains("+"), "{stdout_table}");

    // 3. Unwritable --output-file on failed run-batch reports the write failure on stderr.
    let unwritable = env.0.join("missing-parent-dir").join("batch-out.json");
    let file_out = env.run(&[
        "mcp",
        "run-batch",
        "--profile",
        "default",
        "--session-id",
        "sess-1",
        "--output-file",
        unwritable.to_str().unwrap(),
        "--steps",
        r#"[{"Type":"tool","Name":"list_pages"}]"#,
    ]);
    assert!(!file_out.status.success());
    let stderr_file = String::from_utf8_lossy(&file_out.stderr);
    assert!(
        stderr_file.contains("failed to write"),
        "expected explicit output-file write error on stderr, got: {stderr_file}"
    );
}
