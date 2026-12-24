use crate::config::*;
use crate::error::{Error, Result};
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

pub(crate) fn profile_lock_path(profile: &Profile) -> Result<PathBuf> {
    Ok(profile_lock_path_in(&cache_dir()?, profile))
}

pub(crate) fn profile_lock_path_in(cache_root: &Path, profile: &Profile) -> PathBuf {
    cache_root
        .join("locks")
        .join(format!("{}.lock", safe_lock_name(&profile.name)))
}

pub(crate) fn acquire_profile_lock(profile: &Profile) -> Result<ProfileLock> {
    acquire_profile_lock_in(&cache_dir()?, profile)
}

pub(crate) fn acquire_profile_lock_in(cache_root: &Path, profile: &Profile) -> Result<ProfileLock> {
    let path = profile_lock_path_in(cache_root, profile);
    let lock_dir = cache_root.join("locks");
    ensure_private_dir(cache_root)?;
    ensure_private_dir(&lock_dir)?;

    // Keep the guard inode stable. All current clients serialize check/delete/create of the
    // separate PID file; the kernel releases the guard even if its owner is killed.
    let guard_path = path.with_extension("lock.guard");
    let mut guard_options = OpenOptions::new();
    guard_options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        guard_options.mode(0o600);
    }
    let guard = guard_options.open(&guard_path).map_err(|error| {
        Error::Other(format!("failed to open {}: {error}", guard_path.display()))
    })?;
    set_private_file_permissions(&guard_path)?;
    let timeout = lock_timeout();
    let started = Instant::now();
    let blocked = || {
        Error::Target(format!(
            "profile {} is locked by another chrome-devtools MCP session: {}",
            profile.name,
            path.display()
        ))
    };
    loop {
        match guard.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if started.elapsed() >= timeout => return Err(blocked()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(250)),
            Err(TryLockError::Error(error)) => {
                return Err(Error::Other(format!(
                    "failed to lock {}: {error}",
                    guard_path.display()
                )));
            }
        }
    }

    loop {
        let mut lock_options = OpenOptions::new();
        lock_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_options.mode(0o600);
        }
        match lock_options.open(&path) {
            Ok(mut file) => {
                let lock = ProfileLock {
                    path,
                    _guard: guard,
                };
                set_private_file_permissions(&lock.path)?;
                let pid = std::process::id();
                let record = match process_start_token(pid) {
                    Some(token) => {
                        format!("pid={pid}\nstart_token={token}\nprofile={}\n", profile.name)
                    }
                    None => format!("pid={pid}\nprofile={}\n", profile.name),
                };
                file.write_all(record.as_bytes()).map_err(|error| {
                    Error::Other(format!("failed to write {}: {error}", lock.path.display()))
                })?;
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
                return Err(Error::Other(format!(
                    "failed to create {}: {error}",
                    path.display()
                )));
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

fn remove_stale_lock(path: &Path) -> Result<bool> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => {
            return Err(Error::Other(format!(
                "failed to read lock {}: {error}",
                path.display()
            )));
        }
    };
    let Some(pid) = parse_lock_pid(&content) else {
        return Ok(false);
    };

    if lock_owner_alive(&content, pid) {
        return Ok(false);
    }

    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(Error::Other(format!(
            "failed to remove stale lock {}: {error}",
            path.display()
        ))),
    }
}

pub(crate) fn parse_pid(raw: &str) -> Option<u32> {
    let pid = raw.trim().parse::<u32>().ok()?;
    (pid > 0 && pid <= i32::MAX as u32).then_some(pid)
}

pub(crate) fn parse_lock_pid(content: &str) -> Option<u32> {
    content.lines().find_map(|line| {
        let rest = line.strip_prefix("pid=")?;
        let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        parse_pid(&rest[..digits_len])
    })
}

pub(crate) fn parse_lock_start_token(content: &str) -> Option<&str> {
    content.lines().find_map(|line| {
        let token = line.strip_prefix("start_token=")?.trim();
        (!token.is_empty()).then_some(token)
    })
}

pub(crate) fn lock_owner_alive(content: &str, pid: u32) -> bool {
    if !process_exists(pid) {
        return false;
    }
    let Some(expected_token) = parse_lock_start_token(content) else {
        return true;
    };
    process_start_token(pid).as_deref() == Some(expected_token)
}

pub(crate) fn parse_proc_stat_start_token(stat: &str) -> Option<String> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().nth(19).map(ToOwned::to_owned)
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_token(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_start_token(&stat)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_start_token(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!token.is_empty()).then_some(token)
}

#[cfg(target_os = "linux")]
pub(crate) fn process_exists(pid: u32) -> bool {
    PathBuf::from(format!("/proc/{pid}")).exists()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_exists(pid: u32) -> bool {
    match Command::new("kill").args(["-0", &pid.to_string()]).output() {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            stderr.contains("Operation not permitted") || stderr.contains("EPERM")
        }
        Err(_) => false,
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
