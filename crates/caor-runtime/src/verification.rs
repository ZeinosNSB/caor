//! Owns verification process supervision and Linux namespace setup.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{fs::PermissionsExt, io::AsRawFd, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const OUTPUT_LIMIT: u64 = 256 * 1024;
#[cfg(target_os = "linux")]
const SCRATCH_LIMIT: &str = "67108864";
pub const WRAPPER_SOURCE: &[u8] = include_bytes!("../../caor-verify-runner/src/main.rs");
pub const WRAPPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/verification-runner"));

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    ScopeOnly,
    Passed,
    Failed,
    Signaled,
    TimedOut,
    Cancelled,
    InputModified,
    EvidenceIncomplete,
    ResourceLimitExceeded,
    InfrastructureFailure,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ProcessEvidence {
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub output_limited: bool,
    pub elapsed_ms: u64,
}

impl ProcessEvidence {
    pub fn empty(outcome: Outcome) -> Self {
        Self {
            outcome,
            exit_code: None,
            signal: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            output_limited: false,
            elapsed_ms: 0,
        }
    }
}

fn count_pipe(pipe: &mut impl Read, count: &mut u64, budget: u64) -> io::Result<bool> {
    let mut bytes = [0; 8192];
    loop {
        match pipe.read(&mut bytes) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                *count += n as u64;
                if *count > budget {
                    return Ok(false);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

pub fn run(
    input: &Path,
    argv: Option<&[String]>,
    timeout_ms: u64,
    mut cancelled: impl FnMut() -> Result<bool>,
    checkpoint: impl Fn(&'static str) -> Result<()>,
) -> Result<ProcessEvidence> {
    if cancelled()? {
        return Ok(ProcessEvidence::empty(Outcome::Cancelled));
    }
    let Some(argv) = argv else {
        return Ok(ProcessEvidence::empty(Outcome::ScopeOnly));
    };
    let mut wrapper = tempfile::NamedTempFile::new()?;
    wrapper.write_all(WRAPPER)?;
    wrapper
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o500))?;
    // Close the writable descriptor before execution to avoid ETXTBSY.
    let wrapper = wrapper.into_temp_path();
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new(crate::process::resolve_bwrap());
        command
            .env_clear()
            .args([
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--die-with-parent",
                "--new-session",
                "--cap-drop",
                "ALL",
                "--clearenv",
                "--ro-bind",
                "/usr/bin",
                "/usr/bin",
                "--ro-bind",
                "/usr/lib",
                "/usr/lib",
                "--ro-bind-try",
                "/usr/lib64",
                "/usr/lib64",
                "--ro-bind-try",
                "/usr/share",
                "/usr/share",
                "--ro-bind",
                "/bin",
                "/bin",
                "--ro-bind",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--dev",
                "/dev",
                "--remount-ro",
                "/dev",
                "--proc",
                "/proc",
                "--size",
                SCRATCH_LIMIT,
                "--tmpfs",
                "/scratch",
                "--dir",
                "/scratch/home",
                "--dir",
                "/scratch/tmp",
                "--dir",
                "/scratch/cache",
                "--setenv",
                "PATH",
                "/usr/bin:/bin",
                "--setenv",
                "LANG",
                "C.UTF-8",
                "--setenv",
                "HOME",
                "/scratch/home",
                "--setenv",
                "TMPDIR",
                "/scratch/tmp",
                "--setenv",
                "XDG_CACHE_HOME",
                "/scratch/cache",
                "--setenv",
                "PYTHONDONTWRITEBYTECODE",
                "1",
                "--setenv",
                "TZ",
                "UTC",
                "--chdir",
                "/scratch",
            ])
            .arg("--ro-bind")
            .arg(input)
            .arg("/input")
            .arg("--ro-bind")
            .arg(wrapper.as_os_str())
            .arg("/verification-runner")
            .args(["--remount-ro", "/", "--remount-ro", "/proc"])
            .args(["--", "/verification-runner"])
            .arg(fs::read_link("/proc/self/ns/mnt")?)
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    #[cfg(target_os = "macos")]
    let (mut command, _scratch_guard) = {
        let scratch = tempfile::tempdir()?;
        let home = scratch.path().join("home");
        let tmp = scratch.path().join("tmp");
        let cache = scratch.path().join("cache");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&tmp)?;
        fs::create_dir_all(&cache)?;
        let mut command = Command::new(wrapper.as_os_str());
        let candidate_dir = scratch.path().join("candidate");
        command
            .env_clear()
            .env("PATH", crate::process::DEFAULT_HOST_PATH)
            .env("LANG", "C.UTF-8")
            .env("HOME", &home)
            .env("TMPDIR", &tmp)
            .env("XDG_CACHE_HOME", &cache)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("TZ", "UTC")
            .env("CAOR_VERIFY_INPUT", input)
            .env("CAOR_VERIFY_CANDIDATE", &candidate_dir)
            .current_dir(scratch.path())
            .arg("host-unsandboxed-macos-v1")
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        (command, scratch)
    };
    crate::managed::seal_child_handles(&mut command);
    // The tmpfs bounds total writable bytes on Linux. These limits apply to each
    // process and are inherited; no cgroup-wide CPU/memory claim is made.
    unsafe {
        command.pre_exec(|| {
            #[cfg(target_os = "linux")]
            let limits = [
                (libc::RLIMIT_FSIZE, 32 * 1024 * 1024),
                (libc::RLIMIT_NOFILE, 256),
                (libc::RLIMIT_AS, 1024 * 1024 * 1024),
            ];
            #[cfg(not(target_os = "linux"))]
            let limits = [
                (libc::RLIMIT_FSIZE, 32 * 1024 * 1024),
                (libc::RLIMIT_NOFILE, 256),
            ];
            for (resource, limit) in limits {
                let value = libc::rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                };
                if libc::setrlimit(resource, &value) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    checkpoint("verification_before_launch")?;
    if cancelled()? {
        return Ok(ProcessEvidence::empty(Outcome::Cancelled));
    }
    let started = Instant::now();
    let Ok(mut child) = command.spawn() else {
        return Ok(ProcessEvidence::empty(Outcome::InfrastructureFailure));
    };
    let mut stdout = child.stdout.take().context("verifier stdout")?;
    let mut stderr = child.stderr.take().context("verifier stderr")?;
    let collected = (|| -> Result<ProcessEvidence> {
        for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error().into());
            }
        }
        checkpoint("verification_running")?;
        let mut result = ProcessEvidence::empty(Outcome::EvidenceIncomplete);
        loop {
            let out_done = count_pipe(
                &mut stdout,
                &mut result.stdout_bytes,
                OUTPUT_LIMIT - result.stderr_bytes,
            )?;
            let within_budget = result.stdout_bytes + result.stderr_bytes <= OUTPUT_LIMIT;
            let err_done = within_budget
                && count_pipe(
                    &mut stderr,
                    &mut result.stderr_bytes,
                    OUTPUT_LIMIT - result.stdout_bytes,
                )?;
            if result.stdout_bytes + result.stderr_bytes > OUTPUT_LIMIT {
                result.outcome = Outcome::ResourceLimitExceeded;
                result.output_limited = true;
                break;
            }
            if cancelled()? {
                checkpoint("verification_cancelling")?;
                result.outcome = Outcome::Cancelled;
                break;
            }
            if out_done
                && err_done
                && let Some(status) = child.try_wait()?
            {
                let (outcome, exit, signal) = match status.code() {
                    Some(0) => (Outcome::Passed, Some(0), None),
                    Some(201) => (Outcome::Failed, None, None),
                    Some(202) => (Outcome::InputModified, None, None),
                    Some(203) => (Outcome::EvidenceIncomplete, None, None),
                    Some(204) => (Outcome::InfrastructureFailure, None, None),
                    Some(205) => (Outcome::ResourceLimitExceeded, None, None),
                    Some(code @ 129..=192) => (Outcome::Signaled, None, Some(code - 128)),
                    // Bubblewrap itself uses exit 1 on namespace/setup errors.
                    // A verifier's actual 1 is remapped by the trusted wrapper.
                    Some(1) | None => (Outcome::InfrastructureFailure, None, None),
                    Some(206) => (Outcome::Failed, Some(1), None),
                    Some(code) => (Outcome::Failed, Some(code), None),
                };
                result.outcome = outcome;
                result.exit_code = exit;
                result.signal = signal;
                break;
            }
            if started.elapsed() >= Duration::from_millis(timeout_ms) {
                result.outcome = Outcome::TimedOut;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        result.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    })();
    if child.try_wait()?.is_none() {
        #[cfg(target_os = "macos")]
        {
            if let Ok(pid) = i32::try_from(child.id())
                && pid > 1
            {
                // SAFETY: `child` is live and unreaped, and `seal_child_handles` called `setsid()`.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
        }
        #[cfg(not(target_os = "macos"))]
        child.kill()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait()?.is_none() {
            ensure!(
                Instant::now() < deadline,
                "verifier containment did not terminate"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // Require closure of the inherited pipes after namespace teardown.
        let mut discarded = 0;
        loop {
            if count_pipe(&mut stdout, &mut discarded, OUTPUT_LIMIT)?
                && count_pipe(&mut stderr, &mut discarded, OUTPUT_LIMIT)?
            {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "verifier descendants retain output descriptors"
            );
            discarded = 0;
            thread::sleep(Duration::from_millis(10));
        }
    }
    collected
}
