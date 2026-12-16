use crate::config::*;
use std::env;
use std::fs;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(target_os = "linux"))]
use std::process::Command;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(crate) struct ProfileLock {
    path: PathBuf,
    _guard: File,
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn profile_lock_path(profile: &Profile) -> Result<PathBuf, String> {
    Ok(cache_dir()?
        .join("locks")
        .join(format!("{}.lock", safe_lock_name(&profile.name))))
}

pub(crate) fn acquire_profile_lock(profile: &Profile) -> Result<ProfileLock, String> {
    let path = profile_lock_path(profile)?;
    let lock_dir = cache_dir()?.join("locks");
    fs::create_dir_all(&lock_dir)
        .map_err(|error| format!("failed to create {}: {error}", lock_dir.display()))?;

    // Keep the guard inode stable. All current clients serialize check/delete/create of the
    // separate PID file; the kernel releases the guard even if its owner is killed.
    let guard_path = path.with_extension("lock.guard");
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&guard_path)
        .map_err(|error| format!("failed to open {}: {error}", guard_path.display()))?;
    let timeout = lock_timeout();
    let started = Instant::now();
    let blocked = || {
        format!(
            "profile {} is locked by another chrome-devtools MCP session: {}",
            profile.name,
            path.display()
        )
    };
    loop {
        match guard.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if started.elapsed() >= timeout => return Err(blocked()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(250)),
            Err(TryLockError::Error(error)) => {
                return Err(format!("failed to lock {}: {error}", guard_path.display()));
            }
        }
    }

    loop {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let lock = ProfileLock {
                    path,
                    _guard: guard,
                };
                writeln!(
                    file,
                    "pid={}\\nprofile={}",
                    std::process::id(),
                    profile.name
                )
                .map_err(|error| format!("failed to write {}: {error}", lock.path.display()))?;
                return Ok(lock);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // The PID file also keeps a live owner from an older release from being ignored.
                if remove_stale_lock(&path)? {
                    continue;
                }
                if started.elapsed() >= timeout {
                    return Err(blocked());
                }
                thread::sleep(Duration::from_millis(250));
            }
            Err(error) => {
                return Err(format!("failed to create {}: {error}", path.display()));
            }
        }
    }
}

pub(crate) fn lock_timeout() -> Duration {
    env::var("CHROME_DEVTOOLS_LOCK_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(300))
}

fn remove_stale_lock(path: &Path) -> Result<bool, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(format!("failed to read lock {}: {error}", path.display())),
    };
    let Some(pid) = parse_lock_pid(&content) else {
        return Ok(false);
    };

    if process_exists(pid) {
        return Ok(false);
    }

    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!(
            "failed to remove stale lock {}: {error}",
            path.display()
        )),
    }
}

pub(crate) fn parse_pid(raw: &str) -> Option<u32> {
    let pid = raw.trim().parse::<u32>().ok()?;
    (pid > 0 && pid <= i32::MAX as u32).then_some(pid)
}

pub(crate) fn parse_lock_pid(content: &str) -> Option<u32> {
    content
        .lines()
        .find_map(|line| line.strip_prefix("pid=").and_then(parse_pid))
}

#[cfg(target_os = "linux")]
pub(crate) fn process_exists(pid: u32) -> bool {
    PathBuf::from(format!("/proc/{pid}")).exists()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_exists(pid: u32) -> bool {
    match Command::new("kill").args(["-0", &pid.to_string()]).output() {
        Ok(output) if output.status.success() => true,
        Ok(output) => !String::from_utf8_lossy(&output.stderr).contains("No such process"),
        Err(_) => true,
    }
}

pub(crate) fn safe_lock_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect()
}
