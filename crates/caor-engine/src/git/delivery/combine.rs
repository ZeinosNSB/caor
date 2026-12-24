use super::*;

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct CombinePlan {
    pub delivery: i64,
    pub worktree: i64,
    pub report: i64,
    pub original: String,
    pub target: String,
    pub expected: String,
    pub profile: crate::verification::Profile,
}

pub fn combine_profile_from_snapshot(
    raw_snapshot: Option<&str>,
    test_argv: Option<Vec<String>>,
) -> Result<crate::verification::Profile> {
    let Some(raw) = raw_snapshot else {
        return crate::verification::Profile::new(test_argv, None);
    };
    let snap: Value = serde_json::from_str(raw)?;
    if snap.is_null() {
        return crate::verification::Profile::new(test_argv, None);
    }
    let Some(arr) = snap["test_argv"].as_array().filter(|a| !a.is_empty()) else {
        return reject(
            "VERIFICATION_REQUIRED",
            "active Run verifier snapshot is missing test_argv",
        );
    };
    let Some(required_argv) = arr
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .map(|items| items.into_iter().map(str::to_owned).collect::<Vec<_>>())
    else {
        return reject(
            "VERIFICATION_REQUIRED",
            "active Run verifier snapshot test_argv must contain only strings",
        );
    };
    if let Some(ref supplied) = test_argv {
        require(
            supplied == &required_argv,
            "VERIFICATION_REQUIRED",
            "combined verification must use the active Run verifier command",
        )?;
    }
    let required_timeout = snap["timeout_ms"].as_u64();
    crate::verification::Profile::new(Some(required_argv), required_timeout)
}

pub fn plan_combine(
    db: &Connection,
    state_root: &Path,
    delivery_id: i64,
    combine_worktree_path: &Path,
    test_argv: Option<Vec<String>>,
) -> Result<CombinePlan> {
    let row = db
        .query_row(
            "SELECT d.worktree_id, d.attempt_id, d.report_id, d.review_report_id, d.base_oid,
                    d.candidate_oid, d.target_ref, d.expected_old_oid, d.effect_state,
                    d.conflict_detected, r.canonical_root, r.git_common_dir,d.requires_combined_candidate
             FROM git_delivery d
             JOIN git_worktree w ON w.id = d.worktree_id
             JOIN git_repo r ON r.id = w.repo_id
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
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, bool>(12)?,
                ))
            },
        )
        .optional()?;
    let Some((
        wt_id,
        attempt_id,
        report_id,
        _review_report_id,
        _base_oid,
        candidate_oid,
        target_ref,
        expected_old_oid,
        effect_state,
        conflict_detected,
        repo_root_s,
        common_dir_s,
        requires_combined,
    )) = row
    else {
        return reject("NOT_FOUND", "git_delivery not found");
    };
    guard_repo_for_worktree(db, wt_id)?;
    crate::verification::require_review(db, state_root, wt_id, report_id, &candidate_oid)?;
    require(
        effect_state == "previewed" && requires_combined,
        "INVALID_STATE",
        "git_delivery must be previewed before combining",
    )?;
    require(
        conflict_detected == 0,
        "CONFLICT_DETECTED",
        "cannot combine delivery with unresolved merge conflict",
    )?;
    require(
        !is_zero_oid(&expected_old_oid),
        "INVALID_STATE",
        "target_ref has no prior OID to combine with",
    )?;

    let repo_root = Path::new(&repo_root_s);
    let common_dir = Path::new(&common_dir_s);
    let actual_old_oid = resolve_ref_oid(repo_root, &target_ref)?;
    require(
        actual_old_oid == expected_old_oid,
        "CAS_MISMATCH",
        "target_ref moved since preview",
    )?;

    let requested = planned_worktree_path(combine_worktree_path)?;
    require(
        requested != repo_root
            && !requested.starts_with(repo_root)
            && !requested.starts_with(common_dir),
        "CONTAINMENT_VIOLATION",
        "combine_worktree_path must be isolated outside main repository and .git",
    )?;
    let run_verifier: Option<Option<String>> = db
        .query_row(
            "SELECT r.verifier_snapshot
             FROM attempt a
             JOIN automation_task_revision s ON s.task_id=a.task_id AND s.task_rev=a.task_rev
             JOIN automation_run r ON r.id=s.run_id
             WHERE a.id=?1",
            [attempt_id],
            |r| r.get(0),
        )
        .optional()?;
    let profile = combine_profile_from_snapshot(run_verifier.flatten().as_deref(), test_argv)?;
    Ok(CombinePlan {
        delivery: delivery_id,
        worktree: wt_id,
        report: report_id,
        original: candidate_oid,
        target: target_ref,
        expected: expected_old_oid,
        profile,
    })
}

pub fn perform_combine(
    engine: &crate::engine::Engine,
    operation: &str,
    repo: &Path,
    plan: &CombinePlan,
) -> Result<Value> {
    require_direct_ref(repo, &plan.target)?;
    require(
        resolve_ref_oid(repo, &plan.target)? == plan.expected,
        "CAS_MISMATCH",
        "target ref moved before combining",
    )?;
    let scratch = tempfile::tempdir()?;
    let wt_canon = scratch_repo(repo, scratch.path())?;
    git(
        &wt_canon,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "checkout",
            "--quiet",
            "--detach",
            &plan.expected,
        ],
    )?;
    let merge_res = sanitized_git_command(&wt_canon)
        .env("GIT_AUTHOR_NAME", "Orchestration Integrator")
        .env("GIT_AUTHOR_EMAIL", "integrator@orchestration.local")
        .env("GIT_COMMITTER_NAME", "Orchestration Integrator")
        .env("GIT_COMMITTER_EMAIL", "integrator@orchestration.local")
        .args(["merge", "--no-edit", "--end-of-options", &plan.original])
        .output()?;
    require(
        merge_res.status.success(),
        "CONFLICT_DETECTED",
        "merging candidate into target_ref failed",
    )?;
    let combined_oid = git(&wt_canon, &["rev-parse", "HEAD"])?;
    require(
        is_ancestor(&wt_canon, &plan.expected, &combined_oid)?
            && is_ancestor(&wt_canon, &plan.original, &combined_oid)?,
        "FORGED_EVIDENCE",
        "combined candidate must descend from both inputs",
    )?;
    let tree_oid = git(
        &wt_canon,
        &["rev-parse", &format!("{combined_oid}^{{tree}}")],
    )?;
    crate::git_operations::failpoint("verification_before_sealing")?;
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let seal = crate::verification::Seal::capture(
        &tx,
        plan.worktree,
        &wt_canon,
        &plan.expected,
        &combined_oid,
        plan.profile.clone(),
    )?;
    seal.record(&tx, operation)?;
    crate::git_operations::failpoint("verification_after_sealing")?;
    tx.commit()?;
    let mut result = crate::verification::execute(
        engine,
        crate::verification::Execution {
            operation,
            repo: &wt_canon,
            worktree: None,
            seal: &seal,
            scope_observation: json!({}),
        },
    )?;
    result["delivery_id"] = json!(plan.delivery);
    result["target_ref"] = json!(plan.target);
    result["expected_old_oid"] = json!(plan.expected);
    result["original_candidate_oid"] = json!(plan.original);
    result["combined_oid"] = json!(combined_oid);
    result["tree_oid"] = json!(tree_oid);
    if result["sealed"] != true {
        return Ok(result);
    }
    // Import only content-addressed objects. No destination ref or FETCH_HEAD
    // is written. An interrupted database update may leave unreachable objects.
    git(
        repo,
        &[
            "-c",
            "core.fsync=all",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--",
            wt_canon.to_str().context("scratch checkout path")?,
            &combined_oid,
        ],
    )?;

    Ok(result)
}

pub fn revalidate_combined(repo: &Path, plan: &CombinePlan, result: &Value) -> Result<()> {
    if result["sealed"] != true {
        return Ok(());
    }
    let oid = result["combined_oid"]
        .as_str()
        .context("combined candidate OID")?;
    let tree = result["tree_oid"]
        .as_str()
        .context("combined candidate tree")?;
    require_direct_ref(repo, &plan.target)?;
    require(
        resolve_ref_oid(repo, &plan.target)? == plan.expected
            && crate::verification::tree_matches(repo, oid, tree)?
            && is_ancestor(repo, &plan.original, oid)?
            && is_ancestor(repo, &plan.expected, oid)?,
        "STALE_CANDIDATE_OID",
        "combined candidate or its target changed",
    )
}

pub fn settle_combined(
    db: &Connection,
    root: &Path,
    operation: &str,
    plan: &CombinePlan,
    evidence: &Value,
) -> Result<()> {
    if evidence["sealed"] != true {
        let reason = if evidence["verification_outcome"] == "inconclusive" {
            "combined_verification_inconclusive"
        } else {
            "combined_verification_failed"
        };
        db.execute(
            "UPDATE git_delivery SET error_reason=?2, updated_at=unixepoch()
             WHERE id=?1 AND effect_state='previewed' AND requires_combined_candidate=1",
            params![plan.delivery, reason],
        )?;
        return Ok(());
    }
    {
        let requires_full_verify: bool = db.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM git_delivery d
                 JOIN attempt a ON a.id=d.attempt_id
                 JOIN automation_task_revision s ON s.task_id=a.task_id AND s.task_rev=a.task_rev
                 JOIN automation_run r ON r.id=s.run_id
                 WHERE d.id=?1 AND r.verifier_snapshot IS NOT NULL AND r.verifier_snapshot<>'null'
             )",
            [plan.delivery],
            |r| r.get(0),
        )?;
        if requires_full_verify {
            require(
                evidence["verification_outcome"] == "passed",
                "VERIFICATION_REQUIRED",
                "combined candidate for an automatic Run requires passing full verification",
            )?;
        }
    }
    crate::verification::require_review(db, root, plan.worktree, plan.report, &plan.original)?;
    let oid = evidence["combined_oid"]
        .as_str()
        .context("combined candidate OID")?;
    let sha = evidence["artifact"]["sha256"]
        .as_str()
        .context("combined evidence digest")?;
    require(db.execute(
        "UPDATE git_delivery SET candidate_oid=?2,evidence_digest=?3,requires_combined_candidate=0,
          error_reason=NULL,updated_at=unixepoch()
          WHERE id=?1 AND effect_state='previewed' AND candidate_oid=?4
          AND expected_old_oid=?5 AND target_ref=?6",
        params![plan.delivery,oid,sha,plan.original,plan.expected,plan.target],
    )? == 1, "STALE_CANDIDATE_OID", "combined delivery preview changed")?;
    db.execute(
        "INSERT INTO delivery_verification VALUES (?1,?2)",
        params![plan.delivery, operation],
    )?;
    Ok(())
}
