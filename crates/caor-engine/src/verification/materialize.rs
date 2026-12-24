use super::*;

pub(super) fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn read_object(repo: &Path, kind: &str, oid: &str, limit: usize) -> Result<Vec<u8>> {
    ensure!(valid_oid(oid), "invalid Git object OID");
    let bytes = git_bytes(repo, &["cat-file", kind, oid], limit)?;
    let header = format!("{kind} {}\0", bytes.len());
    let digest = if oid.len() == 40 {
        let mut hash = sha1::Sha1::new();
        hash.update(header);
        hash.update(&bytes);
        format!("{:x}", hash.finalize())
    } else {
        let mut hash = Sha256::new();
        hash.update(header);
        hash.update(&bytes);
        format!("{:x}", hash.finalize())
    };
    ensure!(
        digest == oid,
        "object contents differ from recorded Git OID"
    );
    Ok(bytes)
}

pub(super) fn tree(path: &Path, commit: &str) -> Result<String> {
    let bytes = read_object(path, "commit", commit, 64 * 1024)?;
    let first = bytes
        .split(|b| *b == b'\n')
        .next()
        .context("missing commit tree")?;
    let oid = std::str::from_utf8(first)?
        .strip_prefix("tree ")
        .context("missing commit tree")?;
    ensure!(
        valid_oid(oid) && oid.len() == commit.len(),
        "invalid tree OID"
    );
    Ok(oid.into())
}

pub(super) fn git_bytes(path: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    let bytes = bounded_git(path, args, limit, false)?;
    ensure!(bytes.len() <= limit, "candidate exceeds input byte budget");
    Ok(bytes)
}

pub fn git_diff_bytes(path: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    bounded_git(path, args, limit, true)
}

pub(super) fn bounded_git(path: &Path, args: &[&str], limit: usize, diff: bool) -> Result<Vec<u8>> {
    let mut cmd = Command::new("/usr/bin/git");
    if diff {
        use std::os::unix::process::CommandExt;
        // Stop expensive diffs even before the first output byte.
        unsafe {
            cmd.pre_exec(|| {
                for (resource, bound) in
                    [(libc::RLIMIT_CPU, 2), (libc::RLIMIT_AS, 512 * 1024 * 1024)]
                {
                    let value = libc::rlimit {
                        rlim_cur: bound,
                        rlim_max: bound,
                    };
                    if libc::setrlimit(resource, &value) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                libc::alarm(4);
                Ok(())
            });
        }
    }
    let mut child = cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("-C")
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .context("Git stdout")?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > limit {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    ensure!(
        bytes.len() > limit || status.success(),
        "Git rejected candidate input"
    );
    Ok(bytes)
}

// Read the Git tree directly. Checkout filters, export-ignore, ignored files,
// and uncommitted bytes do not participate in this materialization.
pub(super) struct CatFileBatch {
    child: CommandChild,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

pub(super) struct CommandChild(std::process::Child);

impl Drop for CommandChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl CatFileBatch {
    fn spawn(repo: &Path) -> Result<Self> {
        let mut child = Command::new("/usr/bin/git")
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["--no-optional-locks", "-C"])
            .arg(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("spawn git cat-file --batch")?;
        let stdin = child.stdin.take().context("cat-file stdin")?;
        let stdout = std::io::BufReader::new(child.stdout.take().context("cat-file stdout")?);
        Ok(Self {
            child: CommandChild(child),
            stdin,
            stdout,
        })
    }

    fn read_object(&mut self, expected_kind: &str, oid: &str, limit: usize) -> Result<Vec<u8>> {
        ensure!(valid_oid(oid), "invalid Git object OID");
        self.stdin.write_all(oid.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        let mut header_line = String::new();
        use std::io::BufRead as _;
        let n = self.stdout.read_line(&mut header_line)?;
        ensure!(n > 0, "unexpected EOF from git cat-file --batch");
        let trimmed = header_line.trim_end_matches('\n');
        let mut parts = trimmed.split(' ');
        let returned_oid = parts.next().context("missing batch OID")?;
        let kind = parts.next().context("missing batch object kind")?;
        let size_str = parts.next().context("missing batch object size")?;
        ensure!(returned_oid == oid, "cat-file batch OID mismatch");
        ensure!(
            kind == expected_kind,
            "expected Git {expected_kind}, got {kind}"
        );
        let size: usize = size_str.parse().context("invalid batch object size")?;
        ensure!(size <= limit, "Git object exceeds materialization budget");
        let mut bytes = vec![0u8; size];
        self.stdout.read_exact(&mut bytes)?;
        let mut trailing = [0u8; 1];
        self.stdout.read_exact(&mut trailing)?;
        ensure!(trailing[0] == b'\n', "malformed cat-file batch terminator");
        let header = format!("{expected_kind} {}\0", bytes.len());
        let digest = if oid.len() == 40 {
            let mut hash = sha1::Sha1::new();
            hash.update(header);
            hash.update(&bytes);
            format!("{:x}", hash.finalize())
        } else {
            let mut hash = Sha256::new();
            hash.update(header);
            hash.update(&bytes);
            format!("{:x}", hash.finalize())
        };
        ensure!(
            digest == oid,
            "object contents differ from recorded Git OID"
        );
        Ok(bytes)
    }

    fn finish(mut self) {
        let _ = self.stdin.flush();
        drop(self.stdin);
        let _ = self.child.0.wait();
    }
}

pub(super) fn materialize(repo: &Path, tree: &str, destination: &Path) -> Result<()> {
    let mut batch = CatFileBatch::spawn(repo)?;
    let mut pending = vec![(tree.to_owned(), destination.to_owned())];
    let mut tree_budget = 1024 * 1024;
    let mut blob_budget = INPUT_LIMIT;
    let mut entries = 0;
    let started = Instant::now();
    while let Some((oid, directory)) = pending.pop() {
        let bytes = batch.read_object("tree", &oid, tree_budget)?;
        tree_budget -= bytes.len();
        let mut tail = bytes.as_slice();
        while !tail.is_empty() {
            ensure!(
                entries < 4096 && started.elapsed() < Duration::from_secs(30),
                "candidate exceeds materialization budget"
            );
            entries += 1;
            let entry_end = tail
                .iter()
                .position(|byte| *byte == 0)
                .context("invalid tree entry")?;
            let (spec, rest) = tail.split_at(entry_end);
            let oid_end = 1 + oid.len() / 2;
            ensure!(rest.len() >= oid_end, "truncated tree object ID");
            let mut child_oid = String::with_capacity(oid.len());
            use std::fmt::Write as _;
            for byte in &rest[1..oid_end] {
                write!(child_oid, "{byte:02x}")?;
            }
            tail = &rest[oid_end..];
            let space = spec
                .iter()
                .position(|byte| *byte == b' ')
                .context("invalid tree mode")?;
            let mode = &spec[..space];
            let name = Path::new(std::ffi::OsStr::from_bytes(&spec[space + 1..]));
            let mut parts = name.components();
            ensure!(
                matches!(parts.next(), Some(Component::Normal(value))
                if value.as_bytes() == name.as_os_str().as_bytes()
                    && !value.as_bytes().eq_ignore_ascii_case(b".git"))
                    && parts.next().is_none(),
                "invalid Git input path"
            );
            let target = directory.join(name);
            match mode {
                b"40000" => {
                    fs::create_dir(&target)?;
                    pending.push((child_oid, target));
                }
                b"100644" | b"100755" => {
                    let blob = batch.read_object("blob", &child_oid, blob_budget)?;
                    blob_budget -= blob.len();
                    fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .mode(if mode == b"100755" { 0o755 } else { 0o644 })
                        .open(target)?
                        .write_all(&blob)?;
                }
                _ => anyhow::bail!(
                    "verification requires regular files (unsupported symlink or external dependency)"
                ),
            }
        }
    }
    batch.finish();
    Ok(())
}
