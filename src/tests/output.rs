//! CLI output.

use crate::cli::*;

#[test]
fn session_value_turns_daemon_fields_into_pascal_case() {
    let value = session_value(
        "session=sess-1 created=10 last_used=11 owned=true owner_pid= page=2 page_created_by_daemon=false page_url=https://example.com/a b target_id=ABC snapshot_epoch=3",
    );
    assert_eq!(value["SessionId"], "sess-1");
    assert_eq!(value["Created"], 10);
    assert_eq!(value["Owned"], true);
    assert_eq!(value["OwnerPid"], serde_json::Value::Null);
    assert_eq!(value["Page"], 2);
    assert_eq!(value["PageUrl"], "https://example.com/a b");
    assert_eq!(value["TargetId"], "ABC");
    assert_eq!(value["SnapshotEpoch"], 3);
}

pub(crate) struct FailingWriter(std::io::ErrorKind);

impl std::io::Write for FailingWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(self.0))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_tolerating_closed_pipe_ignores_a_closed_consumer() {
    let mut writer = FailingWriter(std::io::ErrorKind::BrokenPipe);
    crate::output::write_tolerating_closed_pipe(&mut writer, "{}\n").unwrap();
}

#[test]
fn write_tolerating_closed_pipe_reports_other_write_errors() {
    let mut writer = FailingWriter(std::io::ErrorKind::PermissionDenied);
    let error = crate::output::write_tolerating_closed_pipe(&mut writer, "{}\n").unwrap_err();
    assert!(error.message().contains("failed to write stdout"));
}

#[test]
fn write_tolerating_closed_pipe_writes_the_text() {
    let mut written: Vec<u8> = Vec::new();
    crate::output::write_tolerating_closed_pipe(&mut written, "{}\n").unwrap();
    assert_eq!(written, b"{}\n");
}
