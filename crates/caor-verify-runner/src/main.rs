//! Trusted launcher for the disposable verification checkout.
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(target_os = "linux")]
const INPUT: &str = "/input";
#[cfg(target_os = "linux")]
const CANDIDATE: &str = "/scratch/candidate";

fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let to = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), to)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported candidate input",
            ));
        }
    }
    Ok(())
}

/// Verifies that every entry from `source` (`/input`) remains intact and
/// byte-identical in `target` (`/scratch/candidate`). Newly created scratch or
/// cache files in `target` are allowed because verification runs in a
/// disposable copy and never writes back to the worktree.
fn same_tree(source: &Path, target: &Path) -> io::Result<bool> {
    let target_meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !target_meta.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let candidate = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            if !same_tree(&entry.path(), &candidate)? {
                return Ok(false);
            }
        } else {
            let actual = match fs::symlink_metadata(&candidate) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => return Err(err),
            };
            let expected = entry.metadata()?;
            if !actual.is_file()
                || actual.len() != expected.len()
                || actual.mode() != expected.mode()
            {
                return Ok(false);
            }
            let mut left = BufReader::new(File::open(entry.path())?);
            let mut right = BufReader::new(File::open(candidate)?);
            let mut a = [0; 8192];
            let mut b = [0; 8192];
            let mut remaining = expected.len();
            while remaining != 0 {
                let count = remaining.min(a.len() as u64) as usize;
                left.read_exact(&mut a[..count])?;
                right.read_exact(&mut b[..count])?;
                if a[..count] != b[..count] {
                    return Ok(false);
                }
                remaining -= count as u64;
            }
        }
    }
    Ok(true)
}

fn check(argv: &[OsString]) -> io::Result<i32> {
    let (program, args) = argv.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    #[cfg(target_os = "linux")]
    let (input_buf, candidate_buf) = (
        std::path::PathBuf::from(INPUT),
        std::path::PathBuf::from(CANDIDATE),
    );
    #[cfg(not(target_os = "linux"))]
    let (input_buf, candidate_buf) = (
        std::env::var_os("CAOR_VERIFY_INPUT")
            .map(std::path::PathBuf::from)
            .ok_or(io::ErrorKind::InvalidInput)?,
        std::env::var_os("CAOR_VERIFY_CANDIDATE")
            .map(std::path::PathBuf::from)
            .ok_or(io::ErrorKind::InvalidInput)?,
    );
    let input = input_buf.as_path();
    let candidate = candidate_buf.as_path();
    copy_tree(input, candidate)?;
    let status = Command::new(program)
        .args(args)
        .current_dir(candidate)
        .stdin(Stdio::null())
        .status()?;
    // PID 1 is Bubblewrap's reaper on Linux. A live child makes the evidence incomplete
    // even if the namespace subsequently removes the child.
    #[cfg(target_os = "linux")]
    for entry in fs::read_dir("/proc")? {
        if let Ok(pid) = entry?.file_name().to_string_lossy().parse::<u32>()
            && pid != 1
            && pid != std::process::id()
        {
            return Ok(203);
        }
    }
    if !same_tree(input, candidate)? {
        return Ok(202);
    }
    Ok(match (status.code(), status.signal()) {
        (Some(0), _) => 0,
        (Some(1), _) => 206,
        (Some(code @ 2..=125), _) => code,
        (_, Some(signal @ 1..=64)) => 128 + signal,
        _ => 201,
    })
}

fn run(host_mount_namespace: &Path, argv: &[OsString]) -> i32 {
    #[cfg(target_os = "linux")]
    if !fs::read_link("/proc/self/ns/mnt").is_ok_and(|ns| ns != host_mount_namespace) {
        return 204;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = host_mount_namespace;
    check(argv).unwrap_or_else(|error| match error.kind() {
        io::ErrorKind::FileTooLarge | io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            205
        }
        _ => 204,
    })
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let Some(namespace) = args.next() else {
        std::process::exit(204);
    };
    std::process::exit(run(Path::new(&namespace), &args.collect::<Vec<_>>()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_pair() -> (PathBuf, PathBuf) {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "caor-verify-runner-test-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub/b.txt"), b"world").unwrap();
        copy_tree(&src, &dst).unwrap();
        (src, dst)
    }

    fn cleanup(src: &Path) {
        if let Some(base) = src.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }

    #[test]
    fn same_tree_accepts_identical_trees() {
        let (src, dst) = temp_pair();
        assert!(same_tree(&src, &dst).unwrap());
        cleanup(&src);
    }

    #[test]
    fn same_tree_allows_disposable_side_file_in_target() {
        let (src, dst) = temp_pair();
        fs::write(dst.join("generated.txt"), b"scratch").unwrap();
        assert!(same_tree(&src, &dst).unwrap());
        cleanup(&src);
    }

    #[test]
    fn same_tree_allows_disposable_side_dir_in_target() {
        let (src, dst) = temp_pair();
        fs::create_dir(dst.join("sub/verifier-cache")).unwrap();
        assert!(same_tree(&src, &dst).unwrap());
        cleanup(&src);
    }

    #[test]
    fn same_tree_rejects_deleted_file_in_target_without_error() {
        let (src, dst) = temp_pair();
        fs::remove_file(dst.join("sub/b.txt")).unwrap();
        assert!(!same_tree(&src, &dst).unwrap());
        cleanup(&src);
    }

    #[test]
    fn same_tree_rejects_modified_content() {
        let (src, dst) = temp_pair();
        fs::write(dst.join("a.txt"), b"hellX").unwrap();
        assert!(!same_tree(&src, &dst).unwrap());
        cleanup(&src);
    }
}
