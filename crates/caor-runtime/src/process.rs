use std::collections::HashMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};

use crate::managed::OutputProcess;

pub const SANDBOX_HOME: &str = "/home/probe";
pub const SANDBOX_CAOR: &str = "/probe/caor";
pub const SANDBOX_AGENT_SOCK: &str = "/probe/agent.sock";
pub const SANDBOX_GRANT_FILE: &str = "/probe/grant";
pub const ENV_AGENT_SOCK: &str = "CAOR_AGENT_SOCK";
pub const ENV_GRANT_FILE: &str = "CAOR_GRANT_FILE";
pub const DEFAULT_SANDBOX_PATH: &str = "/usr/bin";

const NETWORK_SYS_PATHS: &[&str] = &[
    "/etc/hosts",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/nsswitch.conf",
];

#[derive(Default)]
pub struct SandboxSpec<'a> {
    pub network: bool,
    pub extra_sys_paths: &'a [&'a str],
    pub extra_dirs: &'a [&'a str],
    pub extra_ro_binds: &'a [(PathBuf, PathBuf)],
    pub extra_env: &'a [(&'a str, &'a str)],
    pub extra_path: &'a [&'a str],
}

pub fn resolve_bwrap() -> PathBuf {
    static BWRAP_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BWRAP_PATH
        .get_or_init(|| {
            resolve_executable(None, "bwrap").unwrap_or_else(|_| PathBuf::from("/usr/bin/bwrap"))
        })
        .clone()
}

pub fn resolve_executable(configured: Option<&Path>, name: &str) -> Result<PathBuf> {
    let is_executable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = configured {
        ensure!(
            path.is_absolute(),
            "{name} executable must be an absolute path"
        );
        ensure!(
            is_executable(path),
            "{name} executable is unavailable: {}",
            path.display()
        );
        return Ok(path.to_path_buf());
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(name))
                .find(|path| is_executable(path))
        })
        .with_context(|| format!("{name} executable not found on PATH; configure an absolute path"))
}

pub fn sandbox_executable(command: &mut Command, path: &Path, name: &str) -> PathBuf {
    if path.starts_with("/usr") && path.canonicalize().is_ok_and(|p| p.starts_with("/usr")) {
        return path.to_path_buf();
    }
    let destination = Path::new("/probe").join(name);
    command.arg("--ro-bind").arg(path).arg(&destination);
    destination
}

pub fn mount_agent_bridge(
    command: &mut Command,
    self_bin: &Path,
    socket: &Path,
    grant_file: &Path,
) {
    command
        .args(["--setenv", ENV_AGENT_SOCK, SANDBOX_AGENT_SOCK])
        .args(["--setenv", ENV_GRANT_FILE, SANDBOX_GRANT_FILE])
        .arg("--ro-bind")
        .arg(grant_file)
        .arg(SANDBOX_GRANT_FILE)
        .arg("--ro-bind")
        .arg(self_bin)
        .arg(SANDBOX_CAOR)
        .arg("--ro-bind")
        .arg(socket)
        .arg(SANDBOX_AGENT_SOCK);
}

pub fn sandbox_path(extra_path: &[&str]) -> String {
    if extra_path.is_empty() {
        return DEFAULT_SANDBOX_PATH.to_owned();
    }
    let mut parts: Vec<&str> = extra_path
        .iter()
        .copied()
        .filter(|p| !p.is_empty())
        .collect();
    parts.push(DEFAULT_SANDBOX_PATH);
    parts.join(":")
}

pub fn probe_version(path: &Path, name: &str) -> Option<String> {
    probe_version_with_env(path, name, &[], &[])
}

#[derive(Hash, PartialEq, Eq)]
struct ProbeKey {
    path: PathBuf,
    name: String,
    extra_dirs: Vec<String>,
    extra_env: Vec<(String, String)>,
    dev: Option<u64>,
    ino: Option<u64>,
    len: Option<u64>,
    modified: Option<SystemTime>,
}

const PROBE_TTL: Duration = Duration::from_secs(60);
const PROBE_MAX_ENTRIES: usize = 32;

fn probe_cache() -> &'static Mutex<HashMap<ProbeKey, (Instant, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<ProbeKey, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn probe_version_with_env(
    path: &Path,
    name: &str,
    extra_dirs: &[&str],
    extra_env: &[(&str, &str)],
) -> Option<String> {
    let meta = std::fs::metadata(path).ok();
    let key = ProbeKey {
        path: path.to_path_buf(),
        name: name.to_owned(),
        extra_dirs: extra_dirs.iter().map(|s| (*s).to_owned()).collect(),
        extra_env: extra_env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        dev: meta.as_ref().map(|m| m.dev()),
        ino: meta.as_ref().map(|m| m.ino()),
        len: meta.as_ref().map(|m| m.len()),
        modified: meta.as_ref().and_then(|m| m.modified().ok()),
    };
    let lookup_now = Instant::now();
    {
        let guard = probe_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_at, version)) = guard.get(&key)
            && lookup_now.duration_since(*cached_at) < PROBE_TTL
        {
            return Some(version.clone());
        }
    }

    let mut sandbox = offline_sandbox();
    sandbox.args(["--dir", SANDBOX_HOME]);
    for dir in extra_dirs {
        sandbox.args(["--dir", dir]);
    }
    if name == "claude" && Path::new("/opt/claude-code").is_dir() {
        sandbox.args(["--ro-bind", "/opt/claude-code", "/opt/claude-code"]);
    }
    sandbox.args(["--setenv", "HOME", SANDBOX_HOME]).args([
        "--setenv",
        "PATH",
        DEFAULT_SANDBOX_PATH,
    ]);
    for (key, value) in extra_env {
        sandbox.args(["--setenv", key, value]);
    }
    sandbox.args(["--chdir", "/tmp"]);
    let executable = sandbox_executable(&mut sandbox, path, name);
    sandbox.arg(executable).arg("--version");
    let version = version_reply(&mut sandbox)?;
    let stored_at = Instant::now();
    {
        let mut guard = probe_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() >= PROBE_MAX_ENTRIES {
            guard.retain(|_, (cached_at, _)| stored_at.duration_since(*cached_at) < PROBE_TTL);
            if guard.len() >= PROBE_MAX_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(key, (stored_at, version.clone()));
    }
    Some(version)
}

pub fn valid_cli_version(version: &str) -> bool {
    !version.trim().is_empty() && version.len() <= 64 && !version.chars().any(char::is_control)
}

pub fn version_reply(command: &mut Command) -> Option<String> {
    let mut process = OutputProcess::spawn(command, Stdio::null()).ok()?;
    let line = process.messages.recv_timeout(Duration::from_secs(4)).ok()?;
    let status = process.wait_bounded(Duration::from_secs(1)).ok()?;
    let version = String::from_utf8(line).ok()?;
    (status.success() && valid_cli_version(&version)).then_some(version)
}

pub fn offline_sandbox() -> Command {
    build_sandbox(&SandboxSpec::default())
}

pub fn online_sandbox(extra_sys_paths: &[&str]) -> Command {
    build_sandbox(&SandboxSpec {
        network: true,
        extra_sys_paths,
        ..Default::default()
    })
}

pub fn build_sandbox(spec: &SandboxSpec<'_>) -> Command {
    let mut command = Command::new(resolve_bwrap());
    command.env_clear().args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--die-with-parent",
        "--new-session",
        "--as-pid-1",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]);
    if spec.network {
        command.arg("--share-net");
        for sys_path in NETWORK_SYS_PATHS.iter().chain(spec.extra_sys_paths.iter()) {
            if Path::new(sys_path).exists() {
                command.args(["--ro-bind", sys_path, sys_path]);
            }
        }
        let resolv = Path::new("/etc/resolv.conf");
        if let Ok(canon) = resolv.canonicalize() {
            command.arg("--ro-bind").arg(canon).arg("/etc/resolv.conf");
        }
    }
    for dir in spec.extra_dirs {
        command.args(["--dir", dir]);
    }
    for (src, dst) in spec.extra_ro_binds {
        command.arg("--ro-bind").arg(src).arg(dst);
    }
    for (key, value) in spec.extra_env {
        command.args(["--setenv", key, value]);
    }
    if !spec.extra_path.is_empty() {
        command.args(["--setenv", "PATH", &sandbox_path(spec.extra_path)]);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_path_prepends_extra_entries_to_default() {
        assert_eq!(sandbox_path(&[]), "/usr/bin");
        assert_eq!(sandbox_path(&["/opt/node/bin"]), "/opt/node/bin:/usr/bin");
        assert_eq!(
            sandbox_path(&["/runtime", "", "/opt/bin"]),
            "/runtime:/opt/bin:/usr/bin"
        );
    }

    #[test]
    fn resolve_bwrap_returns_absolute_path() {
        assert!(resolve_bwrap().is_absolute());
    }
}
