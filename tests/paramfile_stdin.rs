use std::{
    io::Write,
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Command, Output, Stdio},
};

/// Runs the CLI with a Unix socket as stdin. Reopening `/dev/stdin` fails for a socket, as it
/// does for a pipe owned by sshd, so this passes only when stdin is read from the descriptor.
fn run_with_socket_stdin(home: &Path, args: &[&str], input: &str) -> Output {
    let (mut writer, reader) = UnixStream::pair().unwrap();
    writer.write_all(input.as_bytes()).unwrap();
    writer.shutdown(Shutdown::Write).unwrap();
    Command::new(env!("CARGO_BIN_EXE_chrome-devtools"))
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(args)
        .stdin(Stdio::from(OwnedFd::from(reader)))
        .output()
        .unwrap()
}

#[test]
fn file_dev_stdin_reads_a_socket_stdin() {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("paramfile-stdin-home");
    std::fs::create_dir_all(&home).unwrap();
    let output = run_with_socket_stdin(
        &home,
        &["session", "list-sessions", "--profile", "file:///dev/stdin"],
        "stdin-profile",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Unable to load paramfile"), "{stderr}");
    assert!(
        stderr.contains("unknown profile: stdin-profile"),
        "{stderr}"
    );
}
