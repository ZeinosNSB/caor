//! Owns the child handle and bounded transport plumbing; provider dialogue lives in the adapters.
use anyhow::Result;
use caor_protocol::{MAX_FRAME, read_line};
use std::io::{self, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

// Preserve only the explicitly connected standard streams. CLOEXEC keeps
// Rust's exec-error pipe usable until exec; failure prevents launch.
pub fn seal_child_handles(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            #[cfg(target_os = "linux")]
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == -1
            {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "macos")]
            {
                let mut nofile = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let max_fd = nofile.rlim_cur.min(4096) as libc::c_int;
                for fd in 3..max_fd {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
                        let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                // Isolate unsandboxed macOS children in their own session/process group
                // so OutputProcess::kill/Drop can tear down leaked descendants via -pgid.
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[derive(Debug)]
pub struct AfterProviderSpawn;

impl std::fmt::Display for AfterProviderSpawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider started without complete launch evidence")
    }
}

impl std::error::Error for AfterProviderSpawn {}

pub const OUTPUT_QUEUE: usize = 8;

pub struct OutputProcess {
    child: Child,
    pub messages: Receiver<Vec<u8>>,
    lost: bool,
}

impl OutputProcess {
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }
    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
    pub fn kill(&mut self) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        if matches!(self.child.try_wait(), Ok(None))
            && let Ok(pid) = i32::try_from(self.child.id())
            && pid > 1
        {
            // SAFETY: `self.child` is live and unreaped, and `setsid()` succeeded in `pre_exec`.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        self.child.kill()
    }
    pub fn mark_lost(&mut self) {
        self.lost = true;
    }

    pub fn spawn(command: &mut Command, stdin: Stdio) -> Result<Self> {
        seal_child_handles(command);
        let mut child = command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("provider stdout is piped");
        let (send, messages) = mpsc::sync_channel(OUTPUT_QUEUE);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(line) = read_line(&mut reader, MAX_FRAME) {
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        Ok(Self {
            child,
            messages,
            lost: false,
        })
    }

    pub fn wait_bounded(&mut self, timeout: Duration) -> Result<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("provider process did not exit before its deadline")
    }
}

impl Drop for OutputProcess {
    fn drop(&mut self) {
        // Unreaped children cannot recycle their PID. No numeric PID obtained
        // from hc, saved state or a provider message is used as a signal target.
        if !self.lost && matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.kill();
            let _ = self.wait_bounded(Duration::from_secs(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    #[test]
    fn launch_closes_non_cloexec_descriptors_and_disables_core_dumps() {
        let inert = File::open("/dev/null").unwrap();
        let fd = unsafe { libc::fcntl(inert.as_raw_fd(), libc::F_DUPFD, 1000) };
        assert!(fd >= 1000);
        let inherited = unsafe { OwnedFd::from_raw_fd(fd) };
        let fd = inherited.as_raw_fd().to_string();
        #[cfg(target_os = "linux")]
        let (exists_cmd, closed_cmd) = (
            "test -e /proc/$$/fd/\"$1\"",
            "test ! -e /proc/$$/fd/\"$1\" && test \"$(ulimit -Sc)\" = 0 && test \"$(ulimit -Hc)\" = 0",
        );
        #[cfg(target_os = "macos")]
        let (exists_cmd, closed_cmd) = (
            "test -e /dev/fd/\"$1\"",
            "test ! -e /dev/fd/\"$1\" && test \"$(ulimit -Sc)\" = 0 && test \"$(ulimit -Hc)\" = 0",
        );
        let control = Command::new("/bin/bash")
            .args(["-c", exists_cmd, "fd-control", &fd])
            .status()
            .unwrap();
        assert!(
            control.success(),
            "the unsealed child must inherit the test FD"
        );
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-c", closed_cmd, "sealed-check", &fd]);
        let mut launched = OutputProcess::spawn(&mut cmd, Stdio::null()).unwrap();
        assert!(
            launched
                .wait_bounded(Duration::from_secs(2))
                .unwrap()
                .success()
        );
    }
}
