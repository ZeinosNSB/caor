use super::*;

pub fn preflight_ref_apply(db: &Connection, state_root: &Path, delivery_id: i64) -> Result<Value> {
    let row = db
        .query_row(
            "SELECT d.worktree_id, d.attempt_id, d.report_id, d.review_report_id, d.base_oid, d.candidate_oid,
                    d.target_ref, d.expected_old_oid, d.effect_state, d.conflict_detected,
                    w.candidate_oid, r.canonical_root, rev.report_id
             FROM git_delivery d
             JOIN git_worktree w ON w.id = d.worktree_id
             JOIN git_repo r ON r.id = w.repo_id
             LEFT JOIN review rev ON rev.report_id = d.review_report_id
             WHERE d.id=?1",
            params![delivery_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, Option<i64>>(12)?,
                ))
            },
        )
        .optional()?;
    let Some((
        wt_id,
        _attempt_id,
        _report_id,
        _review_report_id,
        _base_oid,
        candidate_oid,
        target_ref,
        expected_old_oid,
        effect_state,
        conflict_detected,
        wt_candidate,
        repo_root_s,
        accepted_report_id,
    )) = row
    else {
        return reject("NOT_FOUND", "git_delivery not found");
    };
    require(
        effect_state == "previewed",
        "INVALID_STATE",
        "git_delivery must be in previewed state before apply",
    )?;
    require(
        conflict_detected == 0,
        "CONFLICT_DETECTED",
        "cannot apply git_delivery with unresolved conflict",
    )?;
    require(
        accepted_report_id.is_some(),
        "REVIEW_REQUIRED",
        "review acceptance is missing",
    )?;
    let repo_root = Path::new(&repo_root_s);
    require_direct_ref(repo_root, &target_ref)?;
    let wt_cand = wt_candidate.as_deref().unwrap_or("");
    let candidate_matches_or_combines = !wt_cand.is_empty()
        && (wt_cand == candidate_oid
            || (is_ancestor(repo_root, wt_cand, &candidate_oid)?
                && is_ancestor(repo_root, &expected_old_oid, &candidate_oid)?));
    require(
        candidate_matches_or_combines,
        "STALE_CANDIDATE_OID",
        "worktree candidate_oid changed since preview",
    )?;
    require(
        is_ancestor(repo_root, &expected_old_oid, &candidate_oid)?,
        "NON_FAST_FORWARD",
        "candidate_oid is not a fast-forward of target_ref; combine and verify candidates first",
    )?;

    let (path, state, _exit): (String, String, Option<i64>) = db.query_row(
        "SELECT w.worktree_path,w.state,w.verified_test_exit
         FROM git_delivery d JOIN git_worktree w ON w.id=d.worktree_id WHERE d.id=?1",
        [delivery_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    require(
        matches!(state.as_str(), "verified" | "retained")
            && crate::verification::require_review(db, state_root, wt_id, _report_id, wt_cand)
                .is_ok(),
        "VERIFICATION_FAILED",
        "delivery candidate needs fresh verification evidence",
    )?;

    let worktree = Path::new(&path);
    require(
        git(worktree, &["rev-parse", "HEAD"])? == wt_cand
            && git(worktree, &["status", "--porcelain"])?.is_empty(),
        "STALE_CANDIDATE_OID",
        "worktree moved or acquired edits after verification",
    )?;

    if wt_cand != candidate_oid {
        crate::verification::check_combined_proof(
            db,
            state_root,
            repo_root,
            delivery_id,
            &candidate_oid,
        )?;
    }

    Ok(json!({
        "repo_path": repo_root_s,
        "delivery_id": delivery_id,
        "worktree_id": wt_id,
        "target_ref": target_ref,
        "expected_old_oid": expected_old_oid,
        "result_oid": candidate_oid,
        "effect_state": "applied",
    }))
}

pub fn delivery_reconcile(db: &Connection, delivery_id: i64, action: &str) -> Result<Value> {
    require(
        matches!(action, "inspect" | "abandon"),
        "INVALID_REQUEST",
        "reconcile action must be 'inspect' or 'abandon'",
    )?;
    let row = db
        .query_row(
            "SELECT d.worktree_id, d.candidate_oid, d.target_ref, d.expected_old_oid, d.effect_state, r.canonical_root
             FROM git_delivery d
             JOIN git_worktree w ON w.id = d.worktree_id
             JOIN git_repo r ON r.id = w.repo_id
             WHERE d.id=?1",
            params![delivery_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((wt_id, candidate_oid, target_ref, expected_old_oid, effect_state, repo_root_s)) = row
    else {
        return reject("NOT_FOUND", "git_delivery not found");
    };
    guard_repo_for_worktree(db, wt_id)?;
    require(
        matches!(effect_state.as_str(), "claimed" | "uncertain"),
        "INVALID_STATE",
        "only claimed or uncertain git_delivery records can be reconciled",
    )?;

    let repo_root = Path::new(&repo_root_s);
    let actual_oid = resolve_ref_oid(repo_root, &target_ref)?;

    let (new_state, result_oid, err_reason): (&str, Option<&str>, Option<&str>) = match action {
        "abandon" => {
            require(
                actual_oid != candidate_oid,
                "EFFECT_ALREADY_APPLIED",
                "target_ref already holds candidate_oid; inspect to settle as applied",
            )?;
            (
                "abandoned",
                Some(actual_oid.as_str()),
                Some("abandoned by operator"),
            )
        }
        "inspect" => {
            if actual_oid == candidate_oid {
                db.execute(
                    "UPDATE git_worktree SET state='retained', updated_at=unixepoch() WHERE id=?1",
                    params![wt_id],
                )?;
                ("applied", Some(actual_oid.as_str()), None)
            } else if actual_oid == expected_old_oid {
                (
                    "abandoned",
                    Some(actual_oid.as_str()),
                    Some("ref remained at expected_old_oid"),
                )
            } else {
                (
                    "uncertain",
                    Some(actual_oid.as_str()),
                    Some("target_ref moved to unexpected OID"),
                )
            }
        }
        _ => unreachable!(),
    };

    db.execute(
        "UPDATE git_delivery
         SET effect_state=?2, result_oid=?3, error_reason=?4, updated_at=unixepoch()
         WHERE id=?1",
        params![delivery_id, new_state, result_oid, err_reason],
    )?;

    Ok(json!({
        "delivery_id": delivery_id,
        "target_ref": target_ref,
        "actual_oid": actual_oid,
        "effect_state": new_state,
        "error_reason": err_reason,
    }))
}

pub fn delivery_status(
    db: &Connection,
    delivery_id: Option<i64>,
    attempt_id: Option<i64>,
) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT id, worktree_id, attempt_id, report_id, review_report_id, base_oid, candidate_oid,
                target_ref, expected_old_oid, result_oid, effect_state, conflict_detected,
                conflict_detail, evidence_digest, error_reason, requires_combined_candidate
         FROM git_delivery
         WHERE (?1 IS NULL OR id=?1) AND (?2 IS NULL OR attempt_id=?2)
         ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![delivery_id, attempt_id], |r| {
            Ok(json!({
                "delivery_id": r.get::<_, i64>(0)?,
                "worktree_id": r.get::<_, i64>(1)?,
                "attempt_id": r.get::<_, i64>(2)?,
                "report_id": r.get::<_, i64>(3)?,
                "review_report_id": r.get::<_, Option<i64>>(4)?,
                "base_oid": r.get::<_, String>(5)?,
                "candidate_oid": r.get::<_, String>(6)?,
                "target_ref": r.get::<_, String>(7)?,
                "expected_old_oid": r.get::<_, String>(8)?,
                "result_oid": r.get::<_, Option<String>>(9)?,
                "effect_state": r.get::<_, String>(10)?,
                "conflict": r.get::<_, i64>(11)? != 0,
                "conflict_detail": r.get::<_, Option<String>>(12)?,
                "evidence_digest": r.get::<_, String>(13)?,
                "error_reason": r.get::<_, Option<String>>(14)?,
                "requires_combined_candidate": r.get::<_, i64>(15)? != 0,
            }))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(json!({ "deliveries": rows }))
}

pub fn preflight_cleanup(
    db: &Connection,
    repo_path: &Path,
    worktree_path: &Path,
    branch_name: Option<&str>,
) -> Result<Value> {
    let (canonical_root, common_dir) = canonicalize_repo(repo_path)?;
    let wt_canon = worktree_path.canonicalize()?;
    require(
        wt_canon != canonical_root,
        "CONTAINMENT_VIOLATION",
        "cannot remove the main repository checkout",
    )?;
    let wt_str = wt_canon.to_str().context("worktree path must be UTF-8")?;

    let row = db
        .query_row(
            "SELECT w.id,w.repo_id,w.attempt_id,w.branch,w.retention_policy,w.state,w.candidate_oid,r.canonical_root,r.git_common_dir
             FROM git_worktree w JOIN git_repo r ON r.id=w.repo_id WHERE w.worktree_path=?1",
            [wt_str],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((id, repo_id, attempt_id, branch, retention, state, candidate, root, common)) = row
    else {
        return reject("NOT_FOUND", "worktree has no ownership record");
    };
    require(
        canonical_root == Path::new(&root) && common_dir == Path::new(&common),
        "CONTAINMENT_VIOLATION",
        "requested repository does not match the worktree ownership record",
    )?;
    require(
        branch_name.is_none_or(|requested| requested == branch),
        "INVALID_REQUEST",
        "requested branch does not match the ownership record",
    )?;
    require(
        retention != "retain" && matches!(state.as_str(), "verified" | "retained"),
        "UNRESOLVED_WORKTREE",
        "worktree must be verified and eligible for cleanup",
    )?;
    let quarantined: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_worktree WHERE worktree_id=?1 AND phase='quarantined')",
        [id],
        |r| r.get(0),
    )?;
    require(
        !quarantined,
        "UNRESOLVED_WORKTREE",
        "quarantined worktree cannot be cleaned up",
    )?;
    let has_recovery_hold: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM recovery_hold rh
            JOIN history h ON h.generation=rh.generation AND h.mode<>'historical'
            WHERE (rh.kind='worktree' AND rh.subject_id=?1)
               OR (rh.kind='repository' AND rh.subject_id=?2)
               OR (?3 IS NOT NULL AND rh.kind='attempt' AND rh.subject_id=?3)
               OR (?3 IS NOT NULL AND rh.kind='provider_run' AND rh.subject_id IN (
                   SELECT pr.id FROM provider_run pr JOIN agent_grant g ON g.id=pr.grant_id
                   WHERE g.attempt_id=?3
               ))
        )",
        params![id, repo_id, attempt_id],
        |r| r.get(0),
    )?;
    require(
        !has_recovery_hold,
        "UNRESOLVED_WORKTREE",
        "worktree has an active recovery hold",
    )?;
    require(
        !crate::scheduler::worktree_writer_reserved(db, wt_str)?,
        "UNRESOLVED_WORKTREE",
        "worktree still overlaps an engine writer reservation",
    )?;
    let managed_writer: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_worktree w JOIN attempt a ON a.id=w.attempt_id
         JOIN agent_grant g ON g.attempt_id=a.id JOIN provider_run r ON r.grant_id=g.id
         WHERE w.id=?1 AND a.scope_kind='worktree')",
        [id],
        |r| r.get(0),
    )?;
    if managed_writer {
        let Some(att) = attempt_id else {
            return reject(
                "UNRESOLVED_WORKTREE",
                "managed writer tree is missing attempt ownership",
            );
        };
        let unquiesced_run: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                WHERE g.attempt_id=?1
                  AND (r.state NOT IN ('exited','failed') OR r.scope_verified<>1)
            )",
            [att],
            |r| r.get(0),
        )?;
        let active_grant: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_grant WHERE attempt_id=?1 AND revoked<>1)",
            [att],
            |r| r.get(0),
        )?;
        let active_attempt: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempt WHERE id=?1 AND state IN ('queued','active','cancelling'))",
            [att],
            |r| r.get(0),
        )?;
        let unresolved_effect: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM effect WHERE attempt_id=?1 AND state IN ('pending','claimed','uncertain'))",
            [att],
            |r| r.get(0),
        )?;
        let has_applied_delivery: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM git_delivery WHERE worktree_id=?1 AND effect_state='applied')",
            [id],
            |r| r.get(0),
        )?;
        require(
            !unquiesced_run
                && !active_grant
                && !active_attempt
                && !unresolved_effect
                && has_applied_delivery,
            "UNRESOLVED_WORKTREE",
            "managed writer tree requires quiescent verified provider runs, revoked grants, and applied delivery before cleanup",
        )?;
    }

    let blocked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_delivery WHERE worktree_id=?1
         AND effect_state IN ('pending','claimed','uncertain'))",
        [id],
        |r| r.get(0),
    )?;
    require(
        !blocked,
        "UNRESOLVED_WORKTREE",
        "delivery outcome is still unresolved",
    )?;

    let (top, actual_common) = canonicalize_repo(&wt_canon)?;
    let expected_ref = format!("refs/heads/{branch}");
    let head = git(&wt_canon, &["rev-parse", "HEAD"])?;
    require(
        top == wt_canon
            && actual_common == common_dir
            && git_raw(&wt_canon, &["symbolic-ref", "--quiet", "HEAD"]).is_ok_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == expected_ref
            })
            && candidate.as_deref() == Some(head.as_str()),
        "UNRESOLVED_WORKTREE",
        "worktree Git identity no longer matches the verified reservation",
    )?;

    let mut applied = db.prepare(
        "SELECT target_ref,result_oid FROM git_delivery WHERE worktree_id=?1 AND effect_state='applied'",
    )?;
    let mut rows = applied.query([id])?;
    let mut preserved = false;
    while let Some(row) = rows.next()? {
        let target: String = row.get(0)?;
        let result: Option<String> = row.get(1)?;
        if let Some(result) = result {
            let current = resolve_ref_oid(&canonical_root, &target)?;
            if !is_zero_oid(&current)
                && is_ancestor(&canonical_root, &head, &result)?
                && is_ancestor(&canonical_root, &result, &current)?
            {
                preserved = true;
                break;
            }
        }
    }
    require(
        preserved,
        "UNRESOLVED_WORKTREE",
        "candidate has no matching applied delivery ref",
    )?;
    require(
        git(
            &wt_canon,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignored",
            ],
        )?
        .is_empty(),
        "UNRESOLVED_WORKTREE",
        "worktree contains edits, untracked files, or ignored files",
    )?;

    Ok(
        json!({"worktree_id": id,"repo_path": canonical_root, "worktree_path": wt_canon,
        "branch_retained": branch}),
    )
}

// Closure relies on the evidence retained at apply time. Cleanup can retire
// the worktree and the external ref may subsequently move.
pub fn completion_options(
    db: &Connection,
    report_id: i64,
    attempt_id: i64,
    delivery_id: Option<i64>,
) -> Result<Vec<(i64, String, String)>> {
    let combine_outcome_clause = "AND (ce.outcome='passed' OR (ce.outcome='scope_only' AND NOT EXISTS(
            SELECT 1 FROM attempt a
            JOIN automation_task_revision tr ON tr.task_id=a.task_id AND tr.task_rev=a.task_rev
            JOIN automation_run ar ON ar.id=tr.run_id
            WHERE a.id=d.attempt_id AND ar.verifier_snapshot IS NOT NULL AND ar.verifier_snapshot<>'null')))";
    let sql = format!(
        "SELECT d.id,d.target_ref,d.result_oid
         FROM git_delivery d
         JOIN review_verification rv ON rv.report_id=d.review_report_id AND rv.attempt_id=d.attempt_id
         JOIN verification_seal s ON s.operation_id=rv.operation_id
             AND s.worktree_id=d.worktree_id AND s.attempt_id=d.attempt_id
         JOIN verification_evidence e ON e.operation_id=s.operation_id
         JOIN git_operation o ON o.operation_id=s.operation_id
         WHERE d.report_id=?1 AND d.attempt_id=?2 AND (?3 IS NULL OR d.id=?3)
           AND d.review_report_id=d.report_id AND d.effect_state='applied'
           AND d.result_oid=d.candidate_oid AND d.requires_combined_candidate=0
           AND d.base_oid=s.base_oid
           AND o.phase='applied' AND o.kind='verify' AND e.outcome IN ('passed','scope_only')
           AND EXISTS(
               SELECT 1 FROM git_operation a
               WHERE a.kind='ref_apply' AND a.phase='applied' AND a.worktree_id=d.worktree_id
                 AND a.generation=s.generation
                 AND json_extract(a.plan,'$.action.kind')='ref_apply'
                 AND json_extract(a.plan,'$.action.delivery')=d.id
                 AND json_extract(a.plan,'$.action.target')=d.target_ref
                 AND json_extract(a.plan,'$.action.old')=d.expected_old_oid
                 AND json_extract(a.plan,'$.action.candidate')=d.result_oid
                 AND json_extract(a.evidence,'$.operation_id')=a.operation_id
                 AND json_extract(a.evidence,'$.effect_state')='applied'
                 AND json_extract(a.evidence,'$.delivery_id')=d.id
                 AND json_extract(a.evidence,'$.worktree_id')=d.worktree_id
                 AND json_extract(a.evidence,'$.target_ref')=d.target_ref
                 AND json_extract(a.evidence,'$.expected_old_oid')=d.expected_old_oid
                 AND json_extract(a.evidence,'$.result_oid')=d.result_oid)
           AND (d.result_oid=s.commit_oid OR EXISTS(
               SELECT 1 FROM delivery_verification v
               JOIN verification_seal c USING(operation_id)
               JOIN verification_evidence ce USING(operation_id)
               JOIN git_operation co USING(operation_id)
               WHERE v.delivery_id=d.id AND c.commit_oid=d.result_oid
                 AND c.attempt_id=d.attempt_id AND c.worktree_id=d.worktree_id
                 AND co.kind='combine' AND co.phase='applied'
                 AND json_extract(co.plan,'$.action.combine.delivery')=d.id
                 AND json_extract(co.plan,'$.action.combine.original')=s.commit_oid
                 AND json_extract(co.plan,'$.action.combine.report')=d.report_id
                 AND json_extract(co.plan,'$.action.combine.target')=d.target_ref
                 AND c.base_oid=d.expected_old_oid
                 {combine_outcome_clause}))
         ORDER BY d.id"
    );
    let mut stmt = db.prepare(&sql)?;
    let mut options = Vec::new();
    let mut rows = stmt.query(params![report_id, attempt_id, delivery_id])?;
    while let Some(row) = rows.next()? {
        let target: String = row.get(1)?;
        if validate_target_ref(&target).is_ok() {
            options.push((row.get(0)?, target, row.get(2)?));
        }
    }
    Ok(options)
}

pub fn applied_completion_delivery(
    db: &Connection,
    report_id: i64,
    attempt_id: i64,
    delivery_id: i64,
) -> Result<String> {
    match completion_options(db, report_id, attempt_id, Some(delivery_id))?.pop() {
        Some((_, _, oid)) => Ok(oid),
        None => reject(
            "CONFLICT",
            "delivery does not match applied review evidence",
        ),
    }
}
