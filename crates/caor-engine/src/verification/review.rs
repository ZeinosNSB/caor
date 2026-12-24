use super::*;

pub fn outcome_status(outcome: &str) -> &'static str {
    match outcome {
        "passed" => "verified",
        "failed" | "input_modified" | "resource_limit_exceeded" | "signaled" | "timed_out" => {
            "failed"
        }
        _ => "inconclusive",
    }
}

pub fn status_for_attempt(
    db: &Connection,
    attempt_id: i64,
    report_id: Option<i64>,
) -> Result<Value> {
    let attempt_row = db
        .query_row(
            "SELECT a.task_id, a.task_rev, a.state, a.scope_kind,
                    (SELECT r.id FROM report r WHERE r.attempt_id=a.id AND r.kind='final' ORDER BY r.id DESC LIMIT 1),
                    t.revision=a.task_rev AND EXISTS(
                        SELECT 1 FROM attempt_identity i JOIN history h ON h.generation=i.origin_generation
                        WHERE i.attempt_id=a.id AND h.mode='active')
             FROM attempt a JOIN task t ON t.id=a.task_id WHERE a.id=?1",
            [attempt_id],
            |r| Ok((
                r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, bool>(5)?,
            )),
        )
        .optional()?;
    let Some((task_id, task_rev, attempt_state, scope_kind, latest_final, current_attempt)) =
        attempt_row
    else {
        return Ok(json!({
            "state": "missing",
            "pending": false,
            "can_accept": false,
            "required": false,
        }));
    };
    let final_report_id = report_id.or(latest_final);
    let disposition = match final_report_id {
        Some(rid) => crate::operator_lifecycle::report_disposition(db, rid)?,
        None => None,
    };
    let accepted = disposition == Some("accepted");
    let active_generation: Option<String> = db
        .query_row(
            "SELECT generation FROM history WHERE mode='active' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;

    let wt_row: Option<(i64, Option<String>, String)> = match final_report_id {
        Some(rid) => db
            .query_row(
                "SELECT w.id, COALESCE(c.commit_oid, w.candidate_oid), w.state
                 FROM git_worktree w
                 LEFT JOIN report_candidate c ON c.report_id=?2
                 WHERE w.attempt_id=?1 AND (c.worktree_id IS NULL OR c.worktree_id=w.id)
                 ORDER BY w.id DESC LIMIT 1",
                params![attempt_id, rid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?,
        None => db
            .query_row(
                "SELECT w.id, w.candidate_oid, w.state
                 FROM git_worktree w WHERE w.attempt_id=?1 ORDER BY w.id DESC LIMIT 1",
                [attempt_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?,
    };

    let Some((worktree_id, candidate_oid, worktree_state)) = wt_row else {
        let state = if let Some(disposition) = disposition {
            disposition
        } else if final_report_id.is_some() {
            "reported"
        } else {
            attempt_state.as_str()
        };
        let can_accept = current_attempt
            && final_report_id.is_some()
            && disposition.is_none()
            && attempt_state == "reported";
        return Ok(json!({
            "state": state,
            "status": "not_required",
            "required": false,
            "pending": false,
            "can_accept": can_accept,
            "accepted": accepted,
            "attempt_id": attempt_id,
            "task_id": task_id,
            "task_rev": task_rev,
            "scope_kind": scope_kind,
            "report_id": final_report_id,
            "generation": active_generation,
            "candidate_oid": Value::Null,
            "verification_operation_id": Value::Null,
            "verification_outcome": Value::Null,
            "verification_phase": Value::Null,
        }));
    };

    let automatic: Option<(String, String)> = if let (Some(report), Some(generation)) =
        (final_report_id, &active_generation)
    {
        db.query_row(
            "SELECT v.disposition,v.profile FROM automatic_verification v JOIN report_candidate c USING(report_id)
             WHERE v.report_id=?1 AND c.generation=?2",
            params![report, generation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    } else {
        None
    };
    let policy = automatic.as_ref().map(|(_, profile)| profile);
    let op_row: Option<(String, String, Option<String>, String)> =
        match (&candidate_oid, &active_generation) {
            (Some(oid), Some(generation)) => db
                .query_row(
                    "SELECT o.operation_id, o.phase, e.outcome, s.generation
                 FROM git_operation o
                 JOIN verification_seal s USING(operation_id)
                 LEFT JOIN verification_evidence e USING(operation_id)
                 WHERE o.kind='verify'
                   AND s.worktree_id=?1
                   AND s.generation=?2
                   AND s.attempt_id=?3
                   AND s.task_id=?4
                   AND s.task_rev=?5
                   AND s.commit_oid=?6
                   AND (?7 IS NULL OR s.profile=?7)
                 ORDER BY s.resource_epoch DESC, o.rowid DESC LIMIT 1",
                    params![
                        worktree_id,
                        generation,
                        attempt_id,
                        task_id,
                        task_rev,
                        oid,
                        policy
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?,
            _ => None,
        };

    let automatic = automatic.as_ref().map(|(disposition, _)| {
        if disposition == "queued" && op_row.is_some() {
            "admitted"
        } else {
            disposition.as_str()
        }
    });
    let (verification_status, pending, op_id, phase, outcome, matched_gen) = match op_row {
        Some((oid, ph, Some(out), generation)) => (
            outcome_status(&out),
            false,
            Some(oid),
            Some(ph),
            Some(out),
            Some(generation),
        ),
        Some((oid, ph, None, generation)) if matches!(ph.as_str(), "planned" | "claimed") => {
            ("pending", true, Some(oid), Some(ph), None, Some(generation))
        }
        Some((oid, ph, None, generation)) if ph == "unresolved" => (
            "inconclusive",
            false,
            Some(oid),
            Some(ph),
            None,
            Some(generation),
        ),
        Some((oid, ph, None, generation)) => (
            "missing",
            false,
            Some(oid),
            Some(ph),
            None,
            Some(generation),
        ),
        None if automatic == Some("failed") => ("inconclusive", false, None, None, None, None),
        None if automatic == Some("queued")
            && disposition.is_none()
            && attempt_state == "reported" =>
        {
            ("pending", true, None, Some("queued".to_owned()), None, None)
        }
        None => ("missing", false, None, None, None, None),
    };

    let eligible_for_accept = current_attempt
        && matches!(outcome.as_deref(), Some("passed" | "scope_only"))
        && phase.as_deref() == Some("applied")
        && matches!(worktree_state.as_str(), "verified" | "retained")
        && final_report_id.is_some()
        && attempt_state == "reported"
        && disposition.is_none();

    let review_state = if let Some(disposition) = disposition {
        disposition
    } else if final_report_id.is_none() {
        attempt_state.as_str()
    } else {
        match verification_status {
            "pending" => "verification_pending",
            "verified" => "verified",
            "failed" => "verification_failed",
            "inconclusive" => "verification_inconclusive",
            _ => "verification_missing",
        }
    };

    Ok(json!({
        "state": review_state,
        "status": verification_status,
        "required": true,
        "pending": pending,
        "can_accept": eligible_for_accept,
        "accepted": accepted,
        "attempt_id": attempt_id,
        "task_id": task_id,
        "task_rev": task_rev,
        "scope_kind": scope_kind,
        "worktree_id": worktree_id,
        "worktree_state": worktree_state,
        "report_id": final_report_id,
        "generation": active_generation,
        "matched_generation": matched_gen,
        "candidate_oid": candidate_oid,
        "verification_operation_id": op_id,
        "verification_outcome": outcome,
        "verification_phase": phase,
        "automatic_verification": automatic,
    }))
}

pub fn has_pending_for_report(db: &Connection, attempt_id: i64, report_id: i64) -> Result<bool> {
    let status = status_for_attempt(db, attempt_id, Some(report_id))?;
    Ok(status["pending"].as_bool().unwrap_or(false))
}

#[cfg(test)]
pub fn any_pending_for_reported_attempts(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM attempt a
            JOIN history h ON h.mode='active'
            JOIN git_worktree w ON w.attempt_id=a.id
            JOIN git_operation o ON o.kind='verify' AND o.worktree_id=w.id AND o.generation=h.generation
            JOIN verification_seal s ON s.operation_id=o.operation_id
            LEFT JOIN report r ON r.id=(SELECT MAX(id) FROM report WHERE attempt_id=a.id AND kind='final')
            LEFT JOIN report_candidate c ON c.report_id=r.id
            WHERE a.state='reported'
              AND o.phase IN ('planned','claimed')
              AND s.attempt_id=a.id
              AND s.task_id=a.task_id
              AND s.task_rev=a.task_rev
              AND s.commit_oid=COALESCE(c.commit_oid, w.candidate_oid)
              AND (c.worktree_id IS NULL OR c.worktree_id=w.id)
        )",
        [],
        |r| r.get(0),
    )?)
}

/// True when a reported attempt requires independent verification for a committed
/// candidate and that verification is either pending (`planned`/`claimed`) or not
/// yet scheduled (no `verify` operation recorded for the active generation, task
/// revision, attempt, and candidate OID).
///
/// Keeps `status == "missing"` (unscheduled) distinct from `status == "pending"`
/// (running), and does not wait for read-only (`not_required`), candidate-less,
/// `abandoned`, `unresolved`, `inconclusive`, `failed`, or `verified` attempts.
pub fn any_awaiting_verification_for_reported_attempts(db: &Connection) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT a.id FROM attempt a WHERE a.state='reported'
           AND NOT EXISTS(SELECT 1 FROM report r JOIN report_rejection x ON x.report_id=r.id
                          WHERE r.attempt_id=a.id AND r.kind='final')",
    )?;
    let ids = stmt
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for attempt_id in ids {
        let status = status_for_attempt(db, attempt_id, None)?;
        if is_awaiting_verification(&status) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn is_awaiting_verification(status: &Value) -> bool {
    if status["required"].as_bool() != Some(true) {
        return false;
    }
    if status["pending"].as_bool() == Some(true) {
        return true;
    }
    status["status"].as_str() == Some("missing")
        && status["candidate_oid"].as_str().is_some()
        && status["verification_operation_id"].is_null()
}

pub fn guard_review_worktree(db: &Connection, attempt: i64, report: i64) -> Result<Option<i64>> {
    let mut stmt = db.prepare_cached(
        "SELECT w.id FROM git_worktree w
         LEFT JOIN report_candidate c ON c.report_id=?2
         WHERE w.attempt_id=?1 AND (c.worktree_id IS NULL OR c.worktree_id=w.id) LIMIT 2",
    )?;
    let matches = stmt
        .query_map(params![attempt, report], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match matches.as_slice() {
        [worktree] => {
            crate::git_delivery::guard_repo_for_worktree(db, *worktree)?;
            Ok(Some(*worktree))
        }
        [] => Ok(None),
        _ => reject(
            "VERIFICATION_FAILED",
            "report does not identify one managed worktree",
        ),
    }
}

pub fn for_review(
    db: &Connection,
    root: &Path,
    attempt: i64,
    report: i64,
) -> Result<Option<(String, String)>> {
    let Some(worktree) = guard_review_worktree(db, attempt, report)? else {
        return Ok(None);
    };
    let status = status_for_attempt(db, attempt, Some(report))?;
    let operation = if status["automatic_verification"].is_null() {
        None
    } else {
        require(
            status["verification_outcome"] == "passed",
            "VERIFICATION_FAILED",
            "the Operator-configured verification must pass for this report",
        )?;
        Some(
            status["verification_operation_id"]
                .as_str()
                .context("verification operation")?,
        )
    };
    require_proof(db, root, worktree, operation).map(Some)
}

pub fn require_review(
    db: &Connection,
    root: &Path,
    worktree: i64,
    report: i64,
    candidate: &str,
) -> Result<()> {
    let operation = db
        .query_row(
            "SELECT operation_id FROM review_verification WHERE report_id=?1",
            [report],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let Some(operation) = operation else {
        return reject(
            "VERIFICATION_FAILED",
            "review is not bound to sealed candidate evidence",
        );
    };
    let (_, oid) = require_proof(db, root, worktree, Some(&operation))?;
    require(
        oid == candidate,
        "STALE_CANDIDATE_OID",
        "review is for another candidate",
    )
}

pub(super) fn run_diagnostic(
    scratch: &Path,
    source: &Path,
    argv: &[String],
    timeout: u64,
    cancelled: impl FnMut() -> Result<bool>,
) -> Result<ProcessEvidence> {
    let profile = Profile::new(Some(argv.to_vec()), Some(timeout))?;
    let files = git_bytes(
        source,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        1024 * 1024,
    )?;
    let mut remaining = INPUT_LIMIT;
    let names: std::collections::BTreeSet<_> = files
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .collect();
    ensure!(
        names.len() <= 4096,
        "diagnostic input entry budget exceeded"
    );
    for name in names {
        let relative = Path::new(std::ffi::OsStr::from_bytes(name));
        ensure!(
            relative
                .components()
                .all(|c| matches!(c,Component::Normal(value)
            if !value.as_bytes().eq_ignore_ascii_case(b".git"))),
            "invalid diagnostic input path"
        );
        let source_path = source.join(relative);
        let source_path = match source_path.canonicalize() {
            Ok(path) if path == source_path => path,
            Ok(_) => anyhow::bail!("diagnostic input contains unsupported symlink"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let metadata = fs::symlink_metadata(&source_path)?;
        ensure!(
            metadata.is_file() && metadata.len() <= remaining as u64,
            "invalid or oversized diagnostic input"
        );
        let source_file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(source_path)?;
        ensure!(
            source_file.metadata()?.is_file(),
            "diagnostic input changed"
        );
        let destination = scratch.join(relative);
        fs::create_dir_all(destination.parent().context("diagnostic input parent")?)?;
        let mut destination = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(metadata.permissions().mode() & 0o755)
            .open(destination)?;
        let size = io::copy(
            &mut source_file.take(remaining as u64 + 1),
            &mut destination,
        )? as usize;
        ensure!(size <= remaining, "diagnostic input byte budget exceeded");
        remaining -= size;
    }
    run(
        scratch,
        profile.argv.as_deref(),
        timeout,
        cancelled,
        failpoint,
    )
}

pub fn diagnostic(
    input: &Path,
    argv: &[String],
    mut cancelled: impl FnMut() -> Result<bool>,
) -> Result<Option<i32>> {
    if cancelled()? {
        return Ok(None);
    }
    let scratch = tempfile::tempdir()?;
    Ok(run_diagnostic(scratch.path(), input, argv, 20_000, cancelled)?.exit_code)
}

pub fn check_combined_proof(
    db: &Connection,
    root: &Path,
    repo: &Path,
    delivery: i64,
    oid: &str,
) -> Result<()> {
    let outcome_clause = "AND (e.outcome='passed' OR (e.outcome='scope_only' AND NOT EXISTS(
            SELECT 1 FROM attempt a
            JOIN automation_task_revision tr ON tr.task_id=a.task_id AND tr.task_rev=a.task_rev
            JOIN automation_run ar ON ar.id=tr.run_id
            WHERE a.id=g.attempt_id AND ar.verifier_snapshot IS NOT NULL AND ar.verifier_snapshot<>'null')))";
    let sql = format!(
        "SELECT o.operation_id,s.tree_oid,e.artifact_sha256,e.artifact_bytes
         FROM delivery_verification d JOIN git_delivery g ON g.id=d.delivery_id
         JOIN verification_evidence e USING(operation_id) JOIN verification_seal s USING(operation_id)
         JOIN git_operation o USING(operation_id) JOIN history h ON h.generation=o.generation
         WHERE h.mode='active' AND o.phase='applied' AND d.delivery_id=?1 AND s.commit_oid=?2
           AND s.attempt_id=g.attempt_id AND s.worktree_id=g.worktree_id
           {outcome_clause}"
    );
    let binding = db
        .query_row(&sql, params![delivery, oid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, u32>(3)? as usize,
            ))
        })
        .optional()?;
    let Some((operation, tree_oid, digest, bytes)) = binding else {
        return reject(
            "VERIFICATION_FAILED",
            "combined candidate requires durable verification evidence",
        );
    };
    let manifest = load(root, &operation, &digest, bytes).ok();
    require(
        manifest.is_some_and(|m| m.seal.commit == oid && m.seal.tree == tree_oid)
            && tree(repo, oid)? == tree_oid,
        "VERIFICATION_FAILED",
        "combined evidence is absent or invalid",
    )
}

pub fn tree_matches(repo: &Path, oid: &str, expected: &str) -> Result<bool> {
    Ok(tree(repo, oid)? == expected)
}
