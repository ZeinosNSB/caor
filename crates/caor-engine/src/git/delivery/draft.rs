use super::*;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct AuthoredDraft {
    pub worktree_id: i64,
    pub head: String,
    pub branch: String,
    pub base: String,
    pub scope: String,
    pub message: String,
    pub name: String,
    pub email: String,
}

pub fn plan_candidate_commit(
    db: &Connection,
    actor: Actor,
    worktree_path: &Path,
    message: &str,
    attempt_id: Option<i64>,
    author_name: Option<&str>,
    author_email: Option<&str>,
) -> Result<AuthoredDraft> {
    require(
        !message.trim().is_empty() && message.len() <= 1024,
        "INVALID_REQUEST",
        "commit message must be 1–1024 bytes",
    )?;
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
            "SELECT w.id, w.attempt_id, w.base_oid, w.work_scope, w.state, w.branch
             FROM git_worktree w
             WHERE w.worktree_path=?1",
            params![wt_str],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((wt_id, rec_attempt, base_oid, scope, wt_state, branch)) = row else {
        return reject("NOT_FOUND", "worktree reservation not found");
    };
    require(
        wt_state != "cleaned",
        "INVALID_STATE",
        "cannot commit in cleaned worktree",
    )?;
    if actor == Actor::Worker {
        require(
            attempt_id.is_some() && attempt_id == rec_attempt,
            "DENIED",
            "worker can only commit in its assigned worktree",
        )?;
    } else if let Some(aid) = attempt_id {
        require(
            rec_attempt == Some(aid),
            "INVALID_REQUEST",
            "attempt_id does not match worktree reservation",
        )?;
    }

    let other_author: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_worktree w JOIN git_repo_fence f USING(repo_id)
         JOIN git_operation o ON o.operation_id=f.operation_id
         WHERE w.id=?1 AND o.worktree_id<>w.id AND o.kind='author'
           AND o.phase IN ('planned','claimed'))",
        [wt_id],
        |r| r.get(0),
    )?;
    require(
        !other_author,
        "GIT_AUTHOR_BUSY",
        "another worktree is authoring a candidate in this repository",
    )?;
    guard_repo_for_worktree(db, wt_id)?;
    let (modified_files, _) = check_porcelain_and_diff_scope(&wt_canon, &base_oid, &scope)?;
    require(
        !modified_files.is_empty(),
        "INVALID_STATE",
        "no changes in worktree to commit",
    )?;

    require(
        git(&wt_canon, &["symbolic-ref", "HEAD"])? == format!("refs/heads/{branch}"),
        "STALE_CANDIDATE_OID",
        "worktree no longer points to its reserved branch",
    )?;
    Ok(AuthoredDraft {
        worktree_id: wt_id,
        head: git(&wt_canon, &["rev-parse", "HEAD"])?,
        branch,
        base: base_oid,
        scope,
        message: message.to_owned(),
        name: author_name.unwrap_or("Orchestration Worker").to_owned(),
        email: author_email
            .unwrap_or("worker@orchestration.local")
            .to_owned(),
    })
}

pub fn author_candidate(path: &Path, plan: &AuthoredDraft) -> Result<Value> {
    require(
        git(path, &["rev-parse", "HEAD"])? == plan.head
            && git(path, &["symbolic-ref", "HEAD"])? == format!("refs/heads/{}", plan.branch),
        "STALE_CANDIDATE_OID",
        "draft head or reserved branch moved",
    )?;
    check_porcelain_and_diff_scope(path, &plan.base, &plan.scope)?;
    let mut add_args = vec!["-c", "core.fsync=all", "--literal-pathspecs", "add", "--"];
    add_args.extend(plan.scope.split(','));
    git(path, &add_args)?;
    crate::git_operations::failpoint("verification_author_staged")?;
    check_porcelain_and_diff_scope(path, &plan.base, &plan.scope)?;
    let tree = git(path, &["-c", "core.fsync=all", "write-tree"])?;
    let changed = git_raw(
        path,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
            &plan.base,
            &tree,
        ],
    )?;
    ensure_git_listing(&changed)?;
    for name in changed
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        require(
            path_in_scope(std::str::from_utf8(name)?, &plan.scope),
            "SCOPE_VIOLATION",
            "staged candidate tree exceeds its authorized scope",
        )?;
    }
    require(
        git(path, &["rev-parse", &format!("{}^{{tree}}", plan.head)])? != tree,
        "INVALID_STATE",
        "candidate tree must differ from its parent",
    )?;
    let out = sanitized_git_command(path)
        .env("GIT_AUTHOR_NAME", &plan.name)
        .env("GIT_AUTHOR_EMAIL", &plan.email)
        .env("GIT_COMMITTER_NAME", &plan.name)
        .env("GIT_COMMITTER_EMAIL", &plan.email)
        .args([
            "-c",
            "core.fsync=all",
            "commit-tree",
            &tree,
            "-p",
            &plan.head,
            "-m",
            &plan.message,
        ])
        .output()
        .context("failed to create candidate commit object")?;
    ensure_git_listing(&out)?;
    let candidate_oid = std::str::from_utf8(&out.stdout)?.trim().to_owned();
    let target = format!("refs/heads/{}", plan.branch);
    require_direct_ref(path, &target)?;
    require(
        git(path, &["symbolic-ref", "HEAD"])? == target,
        "STALE_CANDIDATE_OID",
        "worktree changed branch before authoring CAS",
    )?;
    git(
        path,
        &[
            "-c",
            "core.fsync=all",
            "-c",
            "core.hooksPath=/dev/null",
            "update-ref",
            "--no-deref",
            "-m",
            "orchestration candidate authoring",
            &target,
            &candidate_oid,
            &plan.head,
        ],
    )?;
    crate::git_operations::failpoint("verification_author_committed")?;
    revalidate_draft(path, plan, &candidate_oid)?;
    Ok(json!({
        "worktree_id": plan.worktree_id,
        "base_oid": plan.base,
        "candidate_oid": candidate_oid,
        "work_scope": plan.scope,
        "state": "active",
    }))
}

pub fn revalidate_draft(path: &Path, plan: &AuthoredDraft, oid: &str) -> Result<()> {
    require(
        git(path, &["rev-parse", "HEAD"])? == oid
            && git(path, &["rev-parse", "HEAD^"])? == plan.head
            && git(path, &["symbolic-ref", "HEAD"])? == format!("refs/heads/{}", plan.branch),
        "STALE_CANDIDATE_OID",
        "authored candidate does not have its expected head and parent",
    )?;
    let (dirty, _) = check_porcelain_and_diff_scope(path, &plan.base, &plan.scope)?;
    require(
        dirty.is_empty(),
        "STALE_CANDIDATE_OID",
        "authored draft acquired workspace edits",
    )
}

pub fn settle_draft(db: &Connection, worktree: i64, oid: &str) -> Result<()> {
    db.execute(
        "UPDATE git_worktree SET candidate_oid=?2,state='active',verified_test_exit=NULL,
            verified_at=NULL,verified_diff_stat=NULL,updated_at=unixepoch() WHERE id=?1",
        params![worktree, oid],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn delivery_preview(
    db: &Connection,
    state_root: &Path,
    attempt_id: i64,
    report_id: i64,
    target_ref: &str,
    base_oid: &str,
    candidate_oid: &str,
    expected_old_oid: Option<&str>,
) -> Result<Value> {
    validate_target_ref(target_ref)?;

    let report_row = db
        .query_row(
            "SELECT attempt_id, kind FROM report WHERE id=?1",
            params![report_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((rep_attempt, rep_kind)) = report_row else {
        return reject("NOT_FOUND", "report not found");
    };
    require(
        rep_attempt == attempt_id && rep_kind == "final",
        "FORGED_EVIDENCE",
        "report does not match attempt_id or is not a final report",
    )?;

    let review_report_id: Option<i64> = db
        .query_row(
            "SELECT report_id FROM review WHERE report_id=?1",
            params![report_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(review_report_id) = review_report_id else {
        return reject(
            "REVIEW_REQUIRED",
            "operator review acceptance is required before delivery",
        );
    };

    let wt_row = db
        .query_row(
            "SELECT w.id, w.worktree_path, w.base_oid, w.candidate_oid, w.work_scope, w.state, w.verified_test_exit, r.canonical_root
             FROM git_worktree w
             JOIN git_repo r ON r.id = w.repo_id
             WHERE w.attempt_id=?1",
            params![attempt_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((wt_id, wt_path_s, rec_base, rec_candidate, scope, wt_state, _test_exit, repo_root_s)) =
        wt_row
    else {
        return reject("NOT_FOUND", "worktree reservation for attempt not found");
    };
    guard_repo_for_worktree(db, wt_id)?;
    require(
        base_oid == rec_base,
        "STALE_BASE_OID",
        "base_oid does not match worktree base reservation",
    )?;
    require(
        rec_candidate.as_deref() == Some(candidate_oid),
        "STALE_CANDIDATE_OID",
        "candidate_oid does not match verified worktree candidate",
    )?;
    require(
        wt_state == "verified",
        "VERIFICATION_FAILED",
        "worktree must pass independent verification after commit before delivery",
    )?;
    require(
        crate::verification::require_review(db, state_root, wt_id, review_report_id, candidate_oid)
            .is_ok(),
        "VERIFICATION_FAILED",
        "candidate needs a successful test exit or a recorded scope-only verification",
    )?;

    let wt_path = Path::new(&wt_path_s);
    let repo_root = Path::new(&repo_root_s);
    let actual_head = git(wt_path, &["rev-parse", "HEAD"])?;
    require(
        actual_head == candidate_oid,
        "FORGED_EVIDENCE",
        "worktree HEAD does not match claimed candidate_oid",
    )?;
    let (dirty_files, _) = check_porcelain_and_diff_scope(wt_path, base_oid, &scope)?;
    require(
        dirty_files.is_empty(),
        "FORGED_EVIDENCE",
        "worktree has uncommitted changes; candidate must be cleanly sealed",
    )?;
    let anc_out = git_raw(
        wt_path,
        &["merge-base", "--is-ancestor", base_oid, candidate_oid],
    )?;
    require(
        anc_out.status.success(),
        "FORGED_EVIDENCE",
        "candidate_oid is not a descendant of base_oid",
    )?;

    let tree_spec = format!("{candidate_oid}^{{tree}}");
    let tree_oid = git(repo_root, &["rev-parse", &tree_spec])?;
    let evidence_digest = format!(
        "{attempt_id}:{report_id}:{review_report_id}:{base_oid}:{candidate_oid}:{tree_oid}"
    );

    require_direct_ref(repo_root, target_ref)?;
    let actual_old_oid = resolve_ref_oid(repo_root, target_ref)?;
    if let Some(exp) = expected_old_oid {
        require(
            exp == actual_old_oid,
            "CAS_MISMATCH",
            "target_ref current OID does not match expected_old_oid",
        )?;
    }

    let fast_forward = is_ancestor(repo_root, &actual_old_oid, candidate_oid)?;

    let (conflict_detected, conflict_detail) =
        if !is_zero_oid(&actual_old_oid) && actual_old_oid != base_oid {
            let scratch = tempfile::tempdir()?;
            let isolated = scratch_repo(repo_root, scratch.path())?;
            let mt = git_raw(
                &isolated,
                &["merge-tree", "--write-tree", &actual_old_oid, candidate_oid],
            )?;
            if mt.status.success() {
                (false, None)
            } else {
                let msg = format!(
                    "{}{}",
                    String::from_utf8_lossy(&mt.stdout),
                    String::from_utf8_lossy(&mt.stderr)
                );
                (true, Some(msg.chars().take(1024).collect::<String>()))
            }
        } else {
            (false, None)
        };

    db.execute(
        "INSERT INTO git_delivery(
            worktree_id, attempt_id, report_id, review_report_id,
            base_oid, candidate_oid, target_ref, expected_old_oid,
            effect_state, conflict_detected, conflict_detail, evidence_digest,
            requires_combined_candidate
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'previewed', ?9, ?10, ?11, ?12)",
        params![
            wt_id,
            attempt_id,
            report_id,
            review_report_id,
            base_oid,
            candidate_oid,
            target_ref,
            actual_old_oid,
            i64::from(conflict_detected),
            conflict_detail,
            evidence_digest,
            i64::from(!fast_forward && !conflict_detected),
        ],
    )?;
    let delivery_id = db.last_insert_rowid();

    Ok(json!({
        "delivery_id": delivery_id,
        "worktree_id": wt_id,
        "attempt_id": attempt_id,
        "report_id": report_id,
        "review_report_id": review_report_id,
        "base_oid": base_oid,
        "candidate_oid": candidate_oid,
        "target_ref": target_ref,
        "expected_old_oid": actual_old_oid,
        "effect_state": "previewed",
        "fast_forward": fast_forward,
        "requires_combined_candidate": !fast_forward && !conflict_detected,
        "conflict": conflict_detected,
        "conflict_detail": conflict_detail,
        "evidence_digest": evidence_digest,
    }))
}
