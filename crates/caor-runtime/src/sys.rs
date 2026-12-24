//! Safe wrappers around Linux/POSIX `libc` primitives.
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use anyhow::{Result, ensure};

/// Returns the effective user ID of the current process.
pub fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Verifies that the connected Unix socket peer shares the current process's
/// effective UID (`SO_PEERCRED` on Linux, `getpeereid` on macOS).
#[cfg(target_os = "linux")]
pub fn check_peer_same_uid(stream: &UnixStream) -> Result<()> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    ensure!(
        rc == 0
            && len as usize == std::mem::size_of_val(&credentials)
            && credentials.uid == effective_uid(),
        "unexpected local IPC peer UID"
    );
    Ok(())
}

/// Verifies that the connected Unix socket peer shares the current process's
/// effective UID (`SO_PEERCRED` on Linux, `getpeereid` on macOS).
#[cfg(target_os = "macos")]
pub fn check_peer_same_uid(stream: &UnixStream) -> Result<()> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    ensure!(
        rc == 0 && uid == effective_uid(),
        "unexpected local IPC peer UID"
    );
    Ok(())
}
