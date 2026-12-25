//! Checks on the peer of a daemon client socket.

use super::*;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

#[cfg(target_os = "macos")]
pub(super) type Nfds = std::ffi::c_uint;
#[cfg(not(target_os = "macos"))]
pub(super) type Nfds = std::ffi::c_ulong;

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: Nfds, timeout: std::ffi::c_int) -> std::ffi::c_int;
    fn recv(
        sockfd: std::ffi::c_int,
        buf: *mut std::ffi::c_void,
        len: usize,
        flags: std::ffi::c_int,
    ) -> isize;
    #[cfg(unix)]
    fn geteuid() -> u32;
    #[cfg(target_os = "linux")]
    fn getsockopt(
        sockfd: std::ffi::c_int,
        level: std::ffi::c_int,
        optname: std::ffi::c_int,
        optval: *mut std::ffi::c_void,
        optlen: *mut u32,
    ) -> std::ffi::c_int;
    #[cfg(target_os = "macos")]
    fn getpeereid(sockfd: std::ffi::c_int, euid: *mut u32, egid: *mut u32) -> std::ffi::c_int;
}

#[repr(C)]
pub(super) struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[cfg(target_os = "linux")]
#[repr(C)]
pub(super) struct LinuxUcred {
    pid: i32,
    uid: u32,
    gid: u32,
}

pub(super) const POLLIN: i16 = 0x01;
pub(super) const POLLERR: i16 = 0x08;
pub(super) const POLLHUP: i16 = 0x10;
pub(super) const POLLNVAL: i16 = 0x20;
const MSG_PEEK: std::ffi::c_int = 0x02;
#[cfg(target_os = "macos")]
const MSG_DONTWAIT: std::ffi::c_int = 0x80;
#[cfg(not(target_os = "macos"))]
const MSG_DONTWAIT: std::ffi::c_int = 0x40;

pub(crate) fn client_disconnected(stream: &UnixStream) -> Result<bool, DaemonError> {
    loop {
        let mut fd = PollFd {
            fd: stream.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one valid PollFd, and the zero timeout keeps poll(2) from blocking.
        let ready = unsafe { poll(&mut fd, 1, 0) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(DaemonError::Client(format!(
                "failed to inspect daemon client connection: {error}"
            )));
        }
        if fd.revents & (POLLHUP | POLLERR | POLLNVAL) != 0 {
            return Ok(true);
        }
        if fd.revents & POLLIN == 0 {
            return Ok(false);
        }
        let mut byte: u8 = 0;
        // SAFETY: byte is a valid 1-byte buffer, and MSG_PEEK | MSG_DONTWAIT avoids blocking or consuming data.
        let peeked = unsafe {
            recv(
                stream.as_raw_fd(),
                (&raw mut byte).cast::<std::ffi::c_void>(),
                1,
                MSG_PEEK | MSG_DONTWAIT,
            )
        };
        if peeked == 0 {
            return Ok(true);
        }
        if peeked > 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => return Ok(false),
            std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected => return Ok(true),
            _ => {
                return Err(DaemonError::Client(format!(
                    "failed to inspect daemon client connection: {error}"
                )));
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    // SAFETY: geteuid(2) takes no arguments and always succeeds.
    unsafe { geteuid() }
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_uid_from_stream(stream: &UnixStream) -> Result<u32, String> {
    const SOL_SOCKET: std::ffi::c_int = 1;
    const SO_PEERCRED: std::ffi::c_int = 17;
    let mut cred = LinuxUcred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<LinuxUcred>() as u32;
    // SAFETY: cred and len outlive the call, and len holds the size of cred.
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            (&raw mut cred).cast::<std::ffi::c_void>(),
            &raw mut len,
        )
    };
    if rc != 0 || len != std::mem::size_of::<LinuxUcred>() as u32 {
        return Err(format!(
            "failed to inspect peer credentials: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(cred.uid)
}

#[cfg(target_os = "macos")]
pub(crate) fn peer_uid_from_stream(stream: &UnixStream) -> Result<u32, String> {
    let mut euid: u32 = u32::MAX;
    let mut egid: u32 = u32::MAX;
    // SAFETY: both out pointers refer to live integers of the expected types.
    let rc = unsafe { getpeereid(stream.as_raw_fd(), &raw mut euid, &raw mut egid) };
    if rc != 0 {
        return Err(format!(
            "failed to inspect peer credentials: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(euid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn peer_uid_from_stream(_stream: &UnixStream) -> Result<u32, String> {
    Ok(current_euid())
}

pub(crate) fn check_peer_uid(peer_uid: u32, expected_uid: u32) -> Result<(), DaemonError> {
    if peer_uid != expected_uid {
        return Err(DaemonError::Client(format!(
            "rejected daemon client from uid {peer_uid} (expected uid {expected_uid})"
        )));
    }
    Ok(())
}

pub(super) fn verify_peer_uid(stream: &UnixStream) -> Result<(), DaemonError> {
    let peer_uid = peer_uid_from_stream(stream).map_err(DaemonError::Client)?;
    check_peer_uid(peer_uid, current_euid())
}
