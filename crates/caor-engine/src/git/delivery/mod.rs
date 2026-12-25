use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::engine::{reject, require};
use crate::protocol::Actor;

mod apply;
mod combine;
mod diff;
mod draft;

pub use apply::{
    applied_completion_delivery, completion_options, delivery_reconcile, delivery_status,
    preflight_cleanup, preflight_ref_apply,
};
pub use combine::{
    CombinePlan, combine_profile_from_snapshot, perform_combine, plan_combine, revalidate_combined,
    settle_combined,
};
#[cfg(test)]
pub(crate) use diff::apply_u0_hunks as remap_line_range_from_diff_for_test;
pub use diff::{FileDiffStat, LineRemap, git_diff_numstat, inspect_candidate, remap_line_range};
pub use draft::{
    AuthoredDraft, author_candidate, delivery_preview, plan_candidate_commit, revalidate_draft,
    settle_draft,
};

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

fn is_zero_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b == b'0')
}

pub fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = git_raw(cwd, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn sanitized_git_command(cwd: &Path) -> Command {
    let mut cmd = Command::new("/usr/bin/git");
    for (key, _) in std::env::vars_os() {
        if key.as_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-C")
        .arg(cwd);
    cmd
}

pub fn git_raw(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    sanitized_git_command(cwd)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?}", args))
}

pub fn require_direct_ref(repo: &Path, reference: &str) -> Result<()> {
    let out = git_raw(repo, &["symbolic-ref", "--quiet", "--", reference])?;
    require(
        out.status.code() == Some(1),
        "CONTAINMENT_VIOLATION",
        "delivery target must be a direct ref",
    )
}

pub fn resolve_ref_oid(repo_root: &Path, reference: &str) -> Result<String> {
    let out = git_raw(
        repo_root,
        &["rev-parse", "--verify", "--end-of-options", reference],
    )?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Ok(ZERO_OID.to_string())
    }
}

pub fn is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    if is_zero_oid(ancestor) {
        return Ok(true);
    }
    Ok(git_raw(
        repo_root,
        &[
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            ancestor,
            descendant,
        ],
    )?
    .status
    .success())
}

pub fn canonicalize_repo(repo_path: &Path) -> Result<(PathBuf, PathBuf)> {
    require(
        repo_path.is_dir(),
        "INVALID_REQUEST",
        "repo_path does not exist",
    )?;
    let top_raw = git(repo_path, &["rev-parse", "--show-toplevel"])?;
    let common_raw = git(repo_path, &["rev-parse", "--git-common-dir"])?;
    let canonical_root = std::fs::canonicalize(Path::new(&top_raw))
        .with_context(|| format!("failed to canonicalize repo root {top_raw}"))?;
    let common_path = Path::new(&common_raw);
    let common_abs = if common_path.is_absolute() {
        common_path.to_path_buf()
    } else {
        repo_path.join(common_path)
    };
    let git_common_dir = std::fs::canonicalize(&common_abs).with_context(|| {
        format!(
            "failed to canonicalize git common dir {}",
            common_abs.display()
        )
    })?;
    Ok((canonical_root, git_common_dir))
}

pub fn primary_checkout(repo_path: &Path) -> Result<PathBuf> {
    let output = git_raw(repo_path, &["worktree", "list", "--porcelain", "-z"])?;
    let root = output
        .stdout
        .split(|&byte| byte == 0)
        .next()
        .filter(|_| output.status.success())
        .and_then(|field| field.strip_prefix(b"worktree "))
        .context("resolve primary Git checkout")?;
    Ok(Path::new(OsStr::from_bytes(root)).canonicalize()?)
}

pub fn recovery_inventory(root: &Path, common: &Path) -> Value {
    match canonicalize_repo(root) {
        Ok((actual_root, actual_common)) if actual_root == root && actual_common == common => {
            match git(root, &["worktree", "list", "--porcelain"]) {
                Ok(registrations) => {
                    let refs = git(
                        root,
                        &[
                            "for-each-ref",
                            "--format=%(refname) %(objectname)",
                            "refs/orchestration/",
                        ],
                    )
                    .ok();
                    json!({"status":"observed","registrations":registrations,"orchestration_refs":refs})
                }
                Err(_) => json!({"status":"unavailable"}),
            }
        }
        _ => json!({"status":"identity_unverified"}),
    }
}

// Resolve existing ancestors without provisioning directories before T1.
pub fn planned_worktree_path(path: &Path) -> Result<PathBuf> {
    require(
        path.is_absolute()
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_))),
        "INVALID_REQUEST",
        "worktree needs an absolute normalized path",
    )?;
    require(
        !path.try_exists()?,
        "CONFLICT_DETECTED",
        "worktree path already exists",
    )?;
    let ancestor = path
        .ancestors()
        .find(|p| p.exists())
        .context("no existing ancestor")?;
    Ok(ancestor.canonicalize()?.join(path.strip_prefix(ancestor)?))
}

pub fn scratch_repo(source: &Path, directory: &Path) -> Result<PathBuf> {
    git(
        directory,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "clone",
            "--quiet",
            "--shared",
            "--no-checkout",
            "--",
            source.to_str().context("repository path")?,
            "candidate",
        ],
    )?;
    Ok(directory.join("candidate"))
}

pub fn normalize_scope(scope: &str) -> Result<String> {
    let trimmed = scope.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(".".to_string());
    }
    let mut normalized_items = Vec::new();
    let mut has_root = false;
    for item in trimmed.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if item == "." {
            has_root = true;
            continue;
        }
        require(
            !item.starts_with('/') && !item.contains('\0') && !item.contains('\\'),
            "INVALID_SCOPE",
            "work_scope must be a relative POSIX path inside the repository",
        )?;
        let mut parts = Vec::new();
        for comp in Path::new(item).components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(s) => {
                    let s = s.to_str().context("work_scope must be valid UTF-8")?;
                    require(
                        !s.eq_ignore_ascii_case(".git"),
                        "INVALID_SCOPE",
                        "work_scope cannot target .git metadata",
                    )?;
                    parts.push(s.to_string());
                }
                _ => return reject("INVALID_SCOPE", "work_scope cannot escape repository root"),
            }
        }
        if parts.is_empty() {
            has_root = true;
        } else {
            normalized_items.push(parts.join("/"));
        }
    }
    if has_root || normalized_items.is_empty() {
        Ok(".".to_string())
    } else {
        Ok(normalized_items.join(","))
    }
}

pub fn scopes_overlap(a: &str, b: &str) -> bool {
    if a == "." || b == "." {
        return true;
    }
    for sa in a.split(',') {
        let pa = Path::new(sa);
        for sb in b.split(',') {
            let pb = Path::new(sb);
            if pa.starts_with(pb) || pb.starts_with(pa) {
                return true;
            }
        }
    }
    false
}

fn path_in_scope(rel_file: &str, scope: &str) -> bool {
    if scope == "." {
        return true;
    }
    let pf = Path::new(rel_file);
    scope.split(',').any(|s| pf.starts_with(Path::new(s)))
}

pub fn ensure_repo_row(
    db: &Connection,
    canonical_root: &Path,
    git_common_dir: &Path,
) -> Result<i64> {
    let root_s = canonical_root
        .to_str()
        .context("canonical_root must be valid UTF-8")?;
    let common_s = git_common_dir
        .to_str()
        .context("git_common_dir must be valid UTF-8")?;
    let existing: Option<(i64,String,String)> = db.query_row(
        "SELECT id,canonical_root,git_common_dir FROM git_repo WHERE canonical_root=?1 OR git_common_dir=?2",
        params![root_s,common_s],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    if let Some((id, root, common)) = existing {
        require(
            root == root_s && common == common_s,
            "OWNERSHIP_UNPROVEN",
            "repository identity belongs to a different registration",
        )?;
        return Ok(id);
    }
    db.execute(
        "INSERT INTO git_repo(canonical_root, git_common_dir) VALUES (?1, ?2)",
        params![root_s, common_s],
    )?;
    Ok(db.last_insert_rowid())
}

fn validate_branch_name(branch_name: &str) -> Result<()> {
    require(
        !branch_name.trim().is_empty()
            && !branch_name.starts_with('-')
            && !branch_name.contains("..")
            && branch_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_/.".contains(&b)),
        "INVALID_REQUEST",
        "invalid branch name",
    )
}

fn validate_target_ref(target_ref: &str) -> Result<()> {
    require(
        target_ref.starts_with("refs/orchestration/")
            && target_ref.len() > "refs/orchestration/".len()
            && !target_ref.contains("..")
            && !target_ref.ends_with('/')
            && !target_ref.ends_with(".lock")
            && target_ref
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_/.".contains(&b)),
        "INVALID_TARGET_REF",
        "target_ref must be a valid private ref under refs/orchestration/",
    )
}

#[allow(clippy::too_many_arguments)]
pub fn reserve_worktree(
    db: &Connection,
    repo_path: &Path,
    worktree_path: &Path,
    branch_name: &str,
    base_rev: Option<&str>,
    attempt_id: Option<i64>,
    work_scope: Option<&str>,
    retention_policy: Option<&str>,
    automatic: bool,
) -> Result<Value> {
    validate_branch_name(branch_name)?;
    let (canonical_root, git_common_dir) = if automatic {
        // Dispatch verified this repository before locking. Use the pinned
        // commit and registration without running Git under the write lock.
        let common: String = db.query_row(
            "SELECT g.git_common_dir FROM automation_run r JOIN automation_policy p
             ON p.revision=r.policy_revision AND p.generation=r.generation
             JOIN git_repo g ON g.id=p.repo_id WHERE g.canonical_root=?1 AND r.base_oid=?2",
            params![repo_path.to_str(), base_rev],
            |r| r.get(0),
        )?;
        (repo_path.to_owned(), PathBuf::from(common))
    } else {
        canonicalize_repo(repo_path)?
    };
    let wt_canon = planned_worktree_path(worktree_path)?;
    require(
        wt_canon != canonical_root
            && !wt_canon.starts_with(&canonical_root)
            && !wt_canon.starts_with(&git_common_dir),
        "CONTAINMENT_VIOLATION",
        "worktree_path must be isolated outside the main repository checkout and .git directory",
    )?;

    let scope = normalize_scope(work_scope.unwrap_or("."))?;
    let retention = retention_policy.unwrap_or("retain_on_issue");
    require(
        matches!(
            retention,
            "retain" | "retain_on_issue" | "cleanup_after_delivery"
        ),
        "INVALID_REQUEST",
        "invalid retention_policy",
    )?;

    if let Some(aid) = attempt_id {
        let attempt_state: Option<String> = db
            .query_row("SELECT state FROM attempt WHERE id=?1", params![aid], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(state) = attempt_state else {
            return reject("NOT_FOUND", "attempt not found");
        };
        require(
            !matches!(state.as_str(), "cancelled" | "abandoned"),
            "INVALID_STATE",
            "cannot bind worktree to cancelled or abandoned attempt",
        )?;
    }

    let repo_id = ensure_repo_row(db, &canonical_root, &git_common_dir)?;
    crate::git_operations::check_repo_unfenced(db, repo_id)?;

    let wt_str = wt_canon
        .to_str()
        .context("worktree path must be valid UTF-8")?;
    require(
        !crate::scheduler::worktree_writer_except(db, wt_str, attempt_id)?,
        "UNRESOLVED_WORKTREE",
        "another attempt holds the proposed worktree path",
    )?;
    struct AttemptLineage {
        task_id: i64,
        task_rev: i64,
        kind: String,
        start_oid: Option<String>,
        integration_id: Option<i64>,
    }
    let lineage: Option<AttemptLineage> = if automatic {
        if let Some(aid) = attempt_id {
            db.query_row(
                "SELECT a.task_id,a.task_rev,l.kind,l.start_oid,l.integration_id
                 FROM attempt a
                 JOIN automation_task_lineage l
                   ON l.task_id=a.task_id AND l.task_rev=a.task_rev
                  AND l.kind IN ('rework','integration_fix')
                 WHERE a.id=?1",
                [aid],
                |r| {
                    Ok(AttemptLineage {
                        task_id: r.get(0)?,
                        task_rev: r.get(1)?,
                        kind: r.get(2)?,
                        start_oid: r.get(3)?,
                        integration_id: r.get(4)?,
                    })
                },
            )
            .optional()?
        } else {
            None
        }
    } else {
        None
    };
    let integration_input_attempts: std::collections::BTreeSet<i64> = match lineage.as_ref() {
        Some(l) if l.kind == "integration_fix" => {
            if let Some(int_id) = l.integration_id {
                let inputs_json: Option<String> = db
                    .query_row(
                        "SELECT inputs_json FROM automation_integration WHERE id=?1",
                        [int_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                match inputs_json {
                    Some(raw) => {
                        serde_json::from_str::<Vec<crate::git_integration::IntegrationInput>>(&raw)?
                            .into_iter()
                            .map(|input| input.attempt_id)
                            .collect()
                    }
                    None => std::collections::BTreeSet::new(),
                }
            } else {
                std::collections::BTreeSet::new()
            }
        }
        _ => std::collections::BTreeSet::new(),
    };
    let mut stmt =
        db.prepare("SELECT repo_id,attempt_id,worktree_path,work_scope,state FROM git_worktree")?;
    let existing = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for row in existing {
        let (registered_repo, other_attempt, other, other_scope, state) = row?;
        let other = Path::new(&other);
        require(
            !wt_canon.starts_with(other) && !other.starts_with(&wt_canon),
            "WORKTREE_CONFLICT",
            "worktree path overlaps a managed path or tombstone",
        )?;
        if registered_repo == repo_id && state != "cleaned" && scopes_overlap(&scope, &other_scope)
        {
            let same_task_predecessor = match (lineage.as_ref(), other_attempt) {
                (Some(l), Some(prev_attempt)) if l.kind == "rework" => db.query_row(
                    "SELECT EXISTS(
                             SELECT 1 FROM attempt a
                             WHERE a.id=?1 AND a.task_id=?2 AND a.task_rev<?3
                               AND a.state NOT IN ('queued','active','cancelling')
                         )",
                    params![prev_attempt, l.task_id, l.task_rev],
                    |r| r.get::<_, bool>(0),
                )?,
                _ => false,
            };
            let integration_input_predecessor = match other_attempt {
                Some(prev_attempt) if integration_input_attempts.contains(&prev_attempt) => db
                    .query_row(
                        "SELECT EXISTS(
                                 SELECT 1 FROM attempt a
                                 WHERE a.id=?1 AND a.state NOT IN ('queued','active','cancelling')
                             )",
                        [prev_attempt],
                        |r| r.get::<_, bool>(0),
                    )?,
                _ => false,
            };
            require(
                same_task_predecessor || integration_input_predecessor,
                "SCOPE_OVERLAP",
                "writable work_scope overlaps with an active worktree reservation",
            )?;
        }
    }

    let base_oid = if automatic {
        base_rev.context("pinned automatic base")?.to_owned()
    } else {
        let rev = base_rev.unwrap_or("HEAD");
        require(
            !rev.starts_with('-'),
            "INVALID_REQUEST",
            "invalid base revision",
        )?;
        git(
            &canonical_root,
            &["rev-parse", "--verify", "--end-of-options", rev],
        )?
    };
    let start_oid = lineage.and_then(|l| l.start_oid);
    let state = if attempt_id.is_some() {
        "active"
    } else {
        "prepared"
    };
    db.execute(
        "INSERT INTO git_worktree(repo_id, attempt_id, worktree_path, branch, base_oid, work_scope, state, retention_policy)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![repo_id, attempt_id, wt_str, branch_name, base_oid, scope, "uncertain", retention],
    )?;
    let worktree_id = db.last_insert_rowid();

    let mut result = json!({
        "worktree_id": worktree_id,
        "repo_id": repo_id,
        "repo_path": canonical_root,
        "worktree_path": wt_canon,
        "branch": branch_name,
        "base_oid": base_oid,
        "work_scope": scope,
        "state": state,
        "retention_policy": retention,
    });
    if let Some(start) = start_oid {
        result["start_oid"] = json!(start);
    }
    Ok(result)
}

fn check_porcelain_and_diff_scope(
    wt_canon: &Path,
    base_oid: &str,
    scope: &str,
) -> Result<(Vec<String>, String)> {
    let out = git_raw(
        wt_canon,
        &["status", "--porcelain=v1", "-z", "--no-renames"],
    )?;
    require(
        out.status.success(),
        "GIT_ERROR",
        "git status --porcelain failed",
    )?;
    let modified_files: Vec<_> = out
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| {
            let name = record.get(3..).context("invalid Git status record")?;
            let name = std::str::from_utf8(name).context("changed candidate path must be UTF-8")?;
            require(
                path_in_scope(name, scope),
                "SCOPE_VIOLATION",
                "worktree contains uncommitted modifications outside assigned work_scope",
            )?;
            Ok::<_, anyhow::Error>(name.to_owned())
        })
        .collect::<Result<_>>()?;

    let diff_names_out = git_raw(
        wt_canon,
        &["diff", "--no-renames", "--name-only", "-z", base_oid, "--"],
    )?;
    require(
        diff_names_out.status.success(),
        "GIT_ERROR",
        "could not inspect changed candidate paths",
    )?;
    for f in diff_names_out
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let f = std::str::from_utf8(f).context("changed candidate path must be UTF-8")?;
        require(
            path_in_scope(f, scope),
            "SCOPE_VIOLATION",
            "worktree diff touches files outside assigned work_scope",
        )?;
    }
    let diff_stat = git(wt_canon, &["diff", "--stat", base_oid])?;
    Ok((modified_files, diff_stat))
}

fn ensure_git_listing(output: &std::process::Output) -> Result<()> {
    require(
        output.status.success(),
        "VERIFICATION_FAILED",
        "could not list candidate files",
    )
}

pub fn observe_verifier(
    db: &Connection,
    worktree_path: &Path,
    base_oid: &str,
    attempt_id: Option<i64>,
) -> Result<Value> {
    require(
        worktree_path.is_dir(),
        "INVALID_REQUEST",
        "worktree_path does not exist",
    )?;
    let wt_canon = std::fs::canonicalize(worktree_path)?;
    let wt_str = wt_canon
        .to_str()
        .context("worktree_path must be valid UTF-8")?;

    let row = db
        .query_row(
            "SELECT w.id, w.attempt_id, w.base_oid, w.work_scope, r.git_common_dir
             FROM git_worktree w
             JOIN git_repo r ON r.id = w.repo_id
             WHERE w.worktree_path=?1",
            params![wt_str],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;

    let scope = if let Some((_, rec_attempt, rec_base, rec_scope, expected_common)) = &row {
        if let Some(req_attempt) = attempt_id {
            require(
                *rec_attempt == Some(req_attempt),
                "DENIED",
                "worktree does not belong to requested attempt",
            )?;
        }
        require(
            base_oid == rec_base,
            "STALE_BASE_OID",
            "provided base_oid does not match recorded worktree reservation",
        )?;
        let (_, actual_common) = canonicalize_repo(&wt_canon)?;
        let actual_common_s = actual_common
            .to_str()
            .context("actual common dir must be UTF-8")?;
        require(
            actual_common_s == expected_common,
            "CONTAINMENT_VIOLATION",
            "worktree git common dir does not match registered repository",
        )?;
        rec_scope.as_str()
    } else {
        "."
    };

    let head_oid = git(&wt_canon, &["rev-parse", "HEAD"])?;
    let (modified_files, diff_stat) = check_porcelain_and_diff_scope(&wt_canon, base_oid, scope)?;

    let dirty = !modified_files.is_empty();
    let clean = !dirty
        && git(&wt_canon, &["rev-parse", "HEAD"])? == head_oid
        && git(&wt_canon, &["status", "--porcelain"])?.is_empty();
    Ok(json!({
        "worktree_path": wt_canon,
        "base_oid": base_oid,
        "head_oid": head_oid,
        "modified_files": modified_files,
        "diff_stat": diff_stat,
        "sealed": clean,
        "candidate_mode": if dirty { "working_tree_diagnostic" } else { "committed_tree" },
    }))
}

pub fn settle_verification(db: &Connection, wt_id: i64, observation: &Value) -> Result<()> {
    let head = observation["head_oid"]
        .as_str()
        .context("verification head")?;
    let verified = observation["sealed"].as_bool() == Some(true);
    let candidate = (verified && observation["base_oid"] != head).then_some(head);
    let new_state = if verified { "verified" } else { "active" };
    let diff_stat = observation["diff_stat"].as_str();
    let test_exit_code = observation["test_exit_code"].as_i64();
    db.execute(
        "UPDATE git_worktree
             SET candidate_oid=coalesce(?2,candidate_oid),
                 state=?3,
                 verified_diff_stat=?4,
                 verified_test_exit=?5,
                 verified_at=CASE WHEN ?3='verified' THEN unixepoch() ELSE NULL END,
                 updated_at=unixepoch()
             WHERE id=?1",
        params![wt_id, candidate, new_state, diff_stat, test_exit_code],
    )?;
    Ok(())
}

pub fn guard_repo_for_worktree(db: &Connection, id: i64) -> Result<()> {
    let repo: i64 = db.query_row("SELECT repo_id FROM git_worktree WHERE id=?1", [id], |r| {
        r.get(0)
    })?;
    crate::git_operations::check_repo_unfenced(db, repo)
}
