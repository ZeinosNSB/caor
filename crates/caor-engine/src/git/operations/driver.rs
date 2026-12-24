use super::*;

pub(super) fn for_path(db: &Connection, path: &Path) -> Result<i64> {
    let path = path.to_str().context("expected a UTF-8 worktree path")?;
    db.query_row(
        "SELECT id FROM git_worktree WHERE worktree_path=?1",
        [path],
        |r| r.get(0),
    )
    .optional()?
    .map_or_else(|| reject("NOT_FOUND", "worktree has no managed owner"), Ok)
}

pub fn dir_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = fs::symlink_metadata(path)?;
    ensure!(info.is_dir(), "expected a real directory for Git identity");
    Ok((info.dev(), info.ino()))
}

pub(super) fn registered(worktree: &Path, expected_common: &Path) -> Result<Registration> {
    let (root, common) = git::canonicalize_repo(worktree)?;
    ensure!(
        root == worktree && common == expected_common,
        "worktree repository changed"
    );
    let git_dir =
        PathBuf::from(git::git(&root, &["rev-parse", "--absolute-git-dir"])?).canonicalize()?;
    ensure!(
        git_dir.parent() == Some(expected_common.join("worktrees").as_path()),
        "unexpected Git worktree administrative directory"
    );
    let pointer = fs::read_to_string(git_dir.join("gitdir"))?;
    ensure!(
        Path::new(pointer.trim()) == root.join(".git"),
        "Git registration does not point to the worktree"
    );
    ensure!(
        database_file_identity(&root.join(".git")).is_ok(),
        "missing worktree registration file"
    );
    Ok(Registration {
        directory: dir_identity(&root)?,
        git_directory: dir_identity(&git_dir)?,
        git_dir,
    })
}

pub(super) fn check_registration(
    worktree: &Path,
    common: &Path,
    resource: &str,
    expected: &Registration,
) -> Result<()> {
    ensure!(
        registered(worktree, common)? == *expected,
        "worktree registration identity changed"
    );
    ensure!(
        fs::read_to_string(expected.git_dir.join("orchestration-owner"))? == resource,
        "worktree resource marker mismatch"
    );
    Ok(())
}

pub(super) fn observe_owned(plan: &Plan) -> Result<()> {
    let expected = plan
        .registration
        .as_ref()
        .context("missing registered owner")?;
    check_registration(&plan.worktree, &plan.common, &plan.resource, expected)
}

pub(super) fn observe_repo(plan: &Plan) -> Result<()> {
    let (root, common) = git::canonicalize_repo(&plan.repository)?;
    ensure!(
        root == plan.repository
            && common == plan.common
            && dir_identity(&common)? == plan.repo_directory,
        "repository common-dir identity changed"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(super) enum Observation {
    Applied(Value, Option<Registration>),
    Absent(Value),
}

pub(super) fn perform(engine: &Engine, plan: &Plan, id: &str) -> Result<Observation> {
    observe_repo(plan)?;
    if !matches!(&plan.action, Action::Provision { .. }) {
        observe_owned(plan)?;
    }
    failpoint("before_effect")?;
    let result = match &plan.action {
        Action::Provision { result } => {
            ensure!(
                !plan.worktree.try_exists()?,
                "reserved worktree path already exists"
            );
            let parent = plan.worktree.parent().context("missing worktree parent")?;
            fs::create_dir_all(parent)?;
            ensure!(parent.canonicalize()? == parent, "worktree parent changed");
            let branch = result["branch"].as_str().context("branch")?;
            let base = result["base_oid"].as_str().context("base")?;
            let start = result["start_oid"].as_str().unwrap_or(base);
            git::git(
                &plan.repository,
                &[
                    "-c",
                    "core.fsync=all",
                    "worktree",
                    "add",
                    "-b",
                    branch,
                    plan.worktree.to_str().context("worktree path")?,
                    start,
                ],
            )?;
            failpoint("git_added_before_registration")?;
            failpoint("effect_completed")?;
            let registration = registered(&plan.worktree, &plan.common)?;
            ensure!(
                git::git(&plan.worktree, &["rev-parse", "HEAD"])? == start
                    && git::git(&plan.worktree, &["symbolic-ref", "HEAD"])?
                        == format!("refs/heads/{branch}"),
                "new worktree does not match reserved branch and start commit"
            );
            let mut marker = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(registration.git_dir.join("orchestration-owner"))?;
            marker.write_all(plan.resource.as_bytes())?;
            marker.sync_all()?;
            File::open(&registration.git_dir)?.sync_all()?;
            File::open(&plan.common)?.sync_all()?;
            Observation::Applied(result.clone(), Some(registration))
        }
        Action::Verify {
            base,
            attempt,
            head,
            seal,
            ..
        } => {
            ensure!(
                git::git(&plan.worktree, &["rev-parse", "HEAD"])? == *head,
                "verification candidate changed before execution"
            );
            let seal = seal
                .as_deref()
                .context("legacy verification has no candidate seal")?;
            let db = engine.connect()?;
            let observation = git::observe_verifier(&db, &plan.worktree, base, *attempt)?;
            drop(db);
            let evidence = verification::execute(
                engine,
                verification::Execution {
                    operation: id,
                    repo: &plan.repository,
                    worktree: Some(&plan.worktree),
                    seal,
                    scope_observation: observation,
                },
            )?;
            ensure!(
                evidence["head_oid"] == *head,
                "verification candidate changed"
            );
            observe_owned(plan)?;
            Observation::Applied(evidence, None)
        }
        Action::Combine { combine } => {
            let result = git::perform_combine(engine, id, &plan.repository, combine)?;
            observe_owned(plan)?;
            Observation::Applied(result, None)
        }
        Action::Integrate { integrate } => {
            let result = crate::git_integration::perform_integration(
                engine,
                id,
                &plan.repository,
                integrate,
            )?;
            observe_owned(plan)?;
            Observation::Applied(result, None)
        }
        Action::Author { draft } => {
            let result = git::author_candidate(&plan.worktree, draft)?;
            observe_owned(plan)?;
            Observation::Applied(result, None)
        }
        Action::Cleanup { branch } => {
            let db = engine.connect()?;
            git::preflight_cleanup(&db, &plan.repository, &plan.worktree, Some(branch))?;
            drop(db);
            git::git(
                &plan.repository,
                &[
                    "worktree",
                    "remove",
                    "--",
                    plan.worktree.to_str().context("worktree path")?,
                ],
            )?;
            File::open(plan.worktree.parent().context("worktree parent")?)?.sync_all()?;
            File::open(&plan.common)?.sync_all()?;
            failpoint("effect_completed")?;
            ensure!(
                !plan.worktree.try_exists()?
                    && !plan
                        .registration
                        .as_ref()
                        .context("missing registration")?
                        .git_dir
                        .try_exists()?,
                "worktree removal is incomplete"
            );
            Observation::Applied(
                json!({"removed":true,"worktree_path":plan.worktree,"branch_retained":branch}),
                None,
            )
        }
        Action::RefApply {
            delivery,
            target,
            old,
            candidate,
        } => {
            let db = engine.connect()?;
            let mut checked = git::preflight_ref_apply(&db, engine.state_root(), *delivery)?;
            drop(db);
            ensure!(
                checked["target_ref"] == *target
                    && checked["expected_old_oid"] == *old
                    && checked["result_oid"] == *candidate,
                "delivery preconditions changed"
            );
            if git::resolve_ref_oid(&plan.repository, target)? != *old {
                return Ok(Observation::Absent(
                    json!({"code":"CAS_MISMATCH","message":"expected ref moved before invocation"}),
                ));
            }
            let msg = format!("orchestration operation {id}");
            let update_out = git::git_raw(
                &plan.repository,
                &[
                    "-c",
                    "core.fsync=all",
                    "update-ref",
                    "--no-deref",
                    "--create-reflog",
                    "-m",
                    &msg,
                    target,
                    candidate,
                    old,
                ],
            )?;
            if !update_out.status.success() {
                if git::resolve_ref_oid(&plan.repository, target)? != *old {
                    return Ok(Observation::Absent(
                        json!({"code":"CAS_MISMATCH","message":"expected ref moved during CAS update"}),
                    ));
                }
                let stderr = String::from_utf8_lossy(&update_out.stderr);
                anyhow::bail!("git update-ref failed: {}", stderr.trim());
            }
            failpoint("effect_completed")?;
            git::require_direct_ref(&plan.repository, target)?;
            ensure!(
                git::resolve_ref_oid(&plan.repository, target)? == *candidate,
                "ref observation differs after CAS"
            );
            checked
                .as_object_mut()
                .expect("delivery object")
                .remove("repo_path");
            Observation::Applied(checked, None)
        }
    };
    observe_repo(plan)?;
    Ok(result)
}

#[derive(Serialize, Deserialize)]
pub(super) struct DriverReceipt {
    pub(super) operation: String,
    pub(super) generation: String,
    pub(super) instance: String,
    pub(super) observation: Observation,
}

pub(super) fn receipt_directory(root: &Path) -> PathBuf {
    root.join("git-operation-receipts")
}

pub(super) fn publish_observation(
    root: &Path,
    id: &str,
    generation: &str,
    instance: &str,
    observation: &Observation,
) -> Result<()> {
    let directory = receipt_directory(root);
    fs::create_dir_all(&directory)?;
    let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
    // The directory is private and never mounted into worker runtimes.
    serde_json::to_writer(
        temp.as_file_mut(),
        &json!({"operation":id,"generation":generation,
        "instance":instance,"observation":observation}),
    )?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(directory.join(format!("{id}.json")))?;
    File::open(&directory)?.sync_all()?;
    File::open(root)?.sync_all()?;
    Ok(())
}

pub fn drive(engine: &Engine, id: &str, instance: &str, accepted: Value) -> Result<Value> {
    failpoint("intent_committed")?;
    let mut db = engine.connect()?;
    let automatic=db.query_row("SELECT w.attempt_id FROM git_operation o JOIN git_worktree w ON w.id=o.worktree_id
        WHERE o.operation_id=?1 AND o.kind='provision' AND o.request_id='auto-provision-'||o.operation_id",[id],|r|r.get::<_,i64>(0)).optional()?;
    let context = if automatic.is_some() {
        crate::automation::dispatch_context(&db)?
    } else {
        None
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row: Option<(String, i64, String, String)> = tx
        .query_row(
            "SELECT o.plan,o.worktree_id,o.generation,o.request_id FROM git_operation o
         JOIN history h ON h.generation=o.generation AND h.mode='active'
         JOIN managed_worktree m ON m.worktree_id=o.worktree_id AND m.fencing_epoch=o.expected_epoch
             AND m.owner_generation=o.generation AND m.phase IN ('planned','usable')
         JOIN git_repo_fence f ON f.operation_id=o.operation_id
         WHERE o.phase='planned' AND o.operation_id=?1
           AND (o.kind<>'verify' OR EXISTS (SELECT 1 FROM verification_seal s WHERE s.operation_id=o.operation_id))
           AND (o.kind='cleanup' OR m.owner_attempt_id IS NULL
               OR (o.kind='verify' AND o.principal='operator'
                   AND o.request_id='auto-verify-' || o.operation_id)
               OR EXISTS (
               SELECT 1 FROM attempt a WHERE a.id=m.owner_attempt_id
                  AND a.cancel_requested=0 AND a.state NOT IN ('cancelling','cancelled','failed')))
           AND (o.principal IN ('operator','supervisor') OR (o.principal='worker' AND o.kind='author')
               OR EXISTS (
               SELECT 1 FROM agent_grant g JOIN grant_identity gi ON gi.grant_id=g.id
               WHERE 'grant:'||g.id=o.principal AND g.revoked=0 AND gi.origin_generation=o.generation
                   AND ((g.role='supervisor' AND o.kind='verify') OR
                     (g.role='worker' AND o.kind='author' AND g.attempt_id=m.owner_attempt_id
                       AND EXISTS(SELECT 1 FROM attempt a JOIN task t ON t.id=a.task_id
                         WHERE a.id=g.attempt_id AND a.task_rev=g.task_rev AND t.revision=g.task_rev
                           AND a.state IN ('queued','active','reported'))))))",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((serialized, worktree, generation, request)) = row else {
        return Ok(accepted);
    };
    if automatic.is_some() {
        let context = context.context("automatic provision requires active history")?;
        if !context.claim_allowed(engine, &tx, automatic, Some(id))? {
            tx.commit()?;
            // A temporary hold preserves the planned receipt and repository fence.
            return Ok(json!({"disposition":"deferred"}));
        }
    }
    let plan: Plan = serde_json::from_str(&serialized)?;
    if request == format!("auto-verify-{id}")
        && let Action::Verify {
            seal: Some(seal), ..
        } = &plan.action
        && let Some(report) =
            verification::automatic::stale_at_claim(&tx, id, seal, &plan.worktree)?
    {
        observe_repo(&plan)?;
        observe_owned(&plan)?;
        // The immediate transaction still owns the planned intent and fence.
        // Use the existing transition states without publishing a claim.
        tx.execute(
            "UPDATE git_operation SET phase='claimed',claim_instance=?2 WHERE operation_id=?1",
            params![id, instance],
        )?;
        tx.execute(
            r#"UPDATE git_operation SET phase='absent',claim_instance=NULL,
                 evidence='{"reason":"automatic_verification_stale_before_claim"}'
               WHERE operation_id=?1"#,
            [id],
        )?;
        tx.execute("DELETE FROM git_repo_fence WHERE operation_id=?1", [id])?;
        tx.execute(
            "UPDATE automatic_verification SET disposition='failed' WHERE report_id=?1",
            [report],
        )?;
        let mut reply = failure(
            Some(&request),
            "STALE_VERIFICATION",
            "automatic verification was superseded before execution",
        );
        reply["operation_id"] = json!(id);
        reply["history"] = accepted["history"].clone();
        update_reply(&tx, id, &reply)?;
        event(&tx, "git.operation_settled", worktree, id)?;
        tx.commit()?;
        return Ok(reply);
    }
    tx.execute("UPDATE git_operation SET phase='claimed',claim_instance=?2 WHERE operation_id=?1 AND phase='planned'",
        params![id,instance])?;
    event(&tx, "git.operation_claimed", worktree, id)?;
    failpoint("before_claim_commit")?;
    tx.commit()?;
    failpoint("claim_committed")?;

    ensure!(
        engine.history_id()?.generation == generation,
        "history changed after claim"
    );
    require_claim(&db, id, &generation, instance, false)?;
    let mut observation = perform(engine, &plan, id);
    if matches!(
        &plan.action,
        Action::Verify { .. }
            | Action::Author { .. }
            | Action::Combine { .. }
            | Action::Integrate { .. }
    ) && let Ok(result) = &observation
        && let Err(error) = revalidate_observation(&plan, result)
    {
        observation = Err(error);
    }
    if observation
        .as_ref()
        .is_err_and(|error| error.is::<InjectedFailure>())
    {
        return Err(observation.err().context("expected injected failure")?);
    }
    if let Ok(result) = &observation {
        publish_observation(engine.state_root(), id, &generation, instance, result)?;
        failpoint("observed")?;
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let cancelled = matches!(&observation, Ok(Observation::Applied(result, _))
        if result["verification_outcome"]=="cancelled");
    require_claim(&tx, id, &generation, instance, cancelled)?;
    let mut refs_to_prune = Vec::new();
    let reply = complete(
        &tx,
        Completion {
            id,
            worktree,
            request: &request,
            plan: &plan,
            accepted: &accepted,
            root: engine.state_root(),
        },
        observation,
        &mut refs_to_prune,
    )?;
    failpoint("before_settle_commit")?;
    tx.commit()?;
    for (repo_root, ref_name) in refs_to_prune {
        let _ = std::process::Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "update-ref",
                "-d",
                &ref_name,
            ])
            .current_dir(&repo_root)
            .output();
    }
    failpoint("receipt_publication")?;
    Ok(reply)
}

pub(super) fn require_claim(
    db: &Connection,
    id: &str,
    generation: &str,
    instance: &str,
    cancelled: bool,
) -> Result<()> {
    let valid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_operation o
        JOIN history h ON h.generation=o.generation AND h.mode='active'
        JOIN managed_worktree m ON m.worktree_id=o.worktree_id AND m.owner_generation=o.generation
             AND m.fencing_epoch=o.expected_epoch
        JOIN git_repo_fence f ON f.operation_id=o.operation_id
        WHERE o.operation_id=?1 AND o.generation=?2 AND o.phase='claimed' AND o.claim_instance=?3
           AND ((o.kind IN ('verify','combine','integrate') AND ?4) OR o.kind='cleanup' OR m.owner_attempt_id IS NULL OR EXISTS (
               SELECT 1 FROM attempt a WHERE a.id=m.owner_attempt_id
                  AND a.cancel_requested=0 AND a.state NOT IN ('cancelling','cancelled','failed')))
           AND (o.principal IN ('operator','supervisor') OR (o.principal='worker' AND o.kind='author')
               OR EXISTS (
               SELECT 1 FROM agent_grant g JOIN grant_identity gi ON gi.grant_id=g.id
               WHERE 'grant:'||g.id=o.principal AND g.revoked=0 AND gi.origin_generation=o.generation
                   AND ((g.role='supervisor' AND o.kind='verify') OR
                     (g.role='worker' AND o.kind='author' AND g.attempt_id=m.owner_attempt_id
                       AND EXISTS(SELECT 1 FROM attempt a JOIN task t ON t.id=a.task_id
                         WHERE a.id=g.attempt_id AND a.task_rev=g.task_rev AND t.revision=g.task_rev
                           AND a.state IN ('queued','active','reported')))))))",
        params![id, generation, instance, cancelled],
        |r| r.get(0),
    )?;
    ensure!(valid, "Git operation lost its current claim");
    Ok(())
}

pub(super) struct Completion<'a> {
    pub(super) id: &'a str,
    pub(super) worktree: i64,
    pub(super) request: &'a str,
    pub(super) plan: &'a Plan,
    pub(super) accepted: &'a Value,
    pub(super) root: &'a Path,
}

pub(super) fn complete(
    tx: &Connection,
    context: Completion<'_>,
    observation: Result<Observation>,
    refs_to_prune: &mut Vec<(PathBuf, String)>,
) -> Result<Value> {
    let Completion {
        id,
        worktree,
        request,
        plan,
        accepted,
        root,
    } = context;
    let mut verification_report = None;
    let mut integration_wake: Option<(i64, String, Option<String>)> = None;
    let (phase, evidence, mut reply) = match observation {
        Ok(Observation::Applied(mut payload, registration)) => {
            let current_revision = match &plan.action {
                Action::Verify { seal, .. } => {
                    let seal = seal
                        .as_deref()
                        .context("legacy verification has no candidate seal")?;
                    let current = verification::register(tx, root, id, &payload, Some(seal))?;
                    if current {
                        verification_report = supervisor_continuation::verification_report(tx, id)?;
                    } else {
                        payload["verification_current_revision"] = json!(false);
                    }
                    current
                }
                Action::Combine { combine } => {
                    ensure!(
                        verification::register(tx, root, id, &payload, None)?,
                        "combined verification revision is stale"
                    );
                    git::settle_combined(tx, root, id, combine, &payload)?;
                    if payload["sealed"] != true {
                        verification_report = supervisor_continuation::combine_report(
                            tx,
                            combine.report,
                            &combine.original,
                        )?;
                    }
                    true
                }
                Action::Integrate { integrate } => {
                    if payload.get("artifact").is_some() {
                        verification::register(tx, root, id, &payload, None)?;
                    }
                    crate::git_integration::settle_integration(tx, id, integrate, &payload)?;
                    let outcome = payload["outcome"].as_str().context("integration outcome")?;
                    if matches!(outcome, "passed" | "failed" | "conflict") {
                        let approved: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')",
                            [],
                            |r| r.get(0),
                        )?;
                        if !approved {
                            let combined_oid = payload["combined_oid"].as_str().map(str::to_owned);
                            integration_wake =
                                Some((integrate.integration_id, outcome.to_owned(), combined_oid));
                        }
                    }
                    true
                }
                _ => true,
            };
            if current_revision {
                settle(tx, worktree, plan, &payload, registration)?;
            }
            payload["operation_id"] = json!(id);
            (
                "applied",
                payload.clone(),
                json!({"v":1,"ok":true,"request_id":request,"result":payload}),
            )
        }
        Ok(Observation::Absent(evidence)) => (
            "absent",
            evidence.clone(),
            failure(
                Some(request),
                "CAS_MISMATCH",
                "expected ref moved before invocation",
            ),
        ),
        Err(error) => {
            tracing::error!(operation_id = %id, error = %format!("{error:#}"), "Git operation remains unresolved");
            let rejected = dispatch_error(request, error).ok();
            let evidence = json!({"status":"unresolved","precondition":rejected.as_ref().and_then(|r|r["error"]["code"].as_str())});
            tx.execute(
                "UPDATE managed_worktree SET phase='quarantined' WHERE worktree_id=?1",
                [worktree],
            )?;
            (
                "unresolved",
                evidence,
                failure(
                    Some(request),
                    "OUTCOME_UNKNOWN",
                    "Git operation requires reconciliation",
                ),
            )
        }
    };
    if accepted.get("history").is_some() {
        reply["history"] = accepted["history"].clone();
    }
    if reply["ok"] == false {
        reply["operation_id"] = json!(id);
    }
    tx.execute(
        "UPDATE git_operation SET phase=?2,evidence=?3 WHERE operation_id=?1",
        params![id, phase, evidence.to_string()],
    )?;
    if phase != "unresolved" {
        if !matches!(
            plan.action,
            Action::Provision { .. } | Action::Cleanup { .. }
        ) {
            tx.execute(
                "UPDATE managed_worktree SET phase='usable' WHERE worktree_id=?1",
                [worktree],
            )?;
        }
        tx.execute("DELETE FROM git_repo_fence WHERE operation_id=?1", [id])?;
    }
    update_reply(tx, id, &reply)?;
    let event_seq = event_seq(tx, "git.operation_settled", worktree, id)?;
    if let Some(report) = verification_report {
        let outcome = evidence["verification_outcome"]
            .as_str()
            .context("settled verification outcome")?;
        supervisor_continuation::record_wake(
            tx,
            WakeSource {
                event_seq,
                event: WakeEvent::Verification {
                    report,
                    operation_id: id,
                    outcome,
                },
            },
        )?;
    }
    if let Some((integration_id, outcome, combined_oid)) = integration_wake {
        let integration_event_seq = self::event_seq(tx, "integration.settled", integration_id, id)?;
        supervisor_continuation::record_wake(
            tx,
            WakeSource {
                event_seq: integration_event_seq,
                event: WakeEvent::Integration {
                    integration_id,
                    operation_id: id,
                    outcome: &outcome,
                    combined_oid: combined_oid.as_deref(),
                },
            },
        )?;
    }
    if phase == "applied" && matches!(plan.action, Action::Verify { .. } | Action::Author { .. }) {
        supervisor_continuation::supersede_stale(tx)?;
    }
    if phase == "applied" && matches!(plan.action, Action::RefApply { .. }) {
        match try_enqueue_post_delivery_cleanup(tx, root, worktree) {
            Ok(prunable) => refs_to_prune.extend(prunable),
            Err(err) => {
                tracing::warn!(worktree_id = worktree, error = %format!("{err:#}"), "post-delivery auto-cleanup deferred");
            }
        }
    }
    Ok(reply)
}

pub(super) fn try_enqueue_post_delivery_cleanup(
    db: &Connection,
    root: &Path,
    worktree: i64,
) -> Result<Vec<(PathBuf, String)>> {
    struct CleanupTarget {
        run_id: i64,
        repo_id: i64,
        attempt_id: Option<i64>,
        wt_path: String,
        branch: String,
        retention: String,
        state: String,
        repo_root: String,
    }
    let row = db
        .query_row(
            "SELECT ar.id,w.repo_id,w.attempt_id,w.worktree_path,w.branch,w.retention_policy,w.state,r.canonical_root
             FROM git_worktree w
             JOIN git_repo r ON r.id=w.repo_id
             JOIN attempt a ON a.id=w.attempt_id
             JOIN automation_task_revision tr ON tr.task_id=a.task_id AND tr.task_rev=a.task_rev
             JOIN automation_run ar ON ar.id=tr.run_id
             WHERE w.id=?1",
            [worktree],
            |r| {
                Ok(CleanupTarget {
                    run_id: r.get(0)?,
                    repo_id: r.get(1)?,
                    attempt_id: r.get(2)?,
                    wt_path: r.get(3)?,
                    branch: r.get(4)?,
                    retention: r.get(5)?,
                    state: r.get(6)?,
                    repo_root: r.get(7)?,
                })
            },
        )
        .optional()?;
    let Some(CleanupTarget {
        run_id,
        repo_id,
        attempt_id,
        wt_path,
        branch,
        retention,
        state,
        repo_root,
    }) = row
    else {
        return Ok(Vec::new());
    };
    if retention != "cleanup_after_delivery" || state == "cleaned" {
        return Ok(Vec::new());
    }
    let usable: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_worktree WHERE worktree_id=?1 AND phase='usable')",
        [worktree],
        |r| r.get(0),
    )?;
    if !usable {
        return Ok(Vec::new());
    }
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
        params![worktree, repo_id, attempt_id],
        |r| r.get(0),
    )?;
    if has_recovery_hold {
        return Ok(Vec::new());
    }
    check_repo_unfenced(db, repo_id)?;
    let command = Command::GitWorktreeCleanup {
        repo_path: repo_root.clone(),
        worktree_path: wt_path.clone(),
        branch: Some(branch.clone()),
    };
    // Verify quiescence and all cleanup preconditions before recording anything.
    git::preflight_cleanup(
        db,
        Path::new(&repo_root),
        Path::new(&wt_path),
        Some(&branch),
    )?;
    let history = History::load(db)?;
    let op = history::opaque_id()?;
    let request = format!("auto-cleanup-{op}");
    let encoded = serde_json::to_string(&command)?;
    check_async_capacity(db)?;
    crate::maintenance::check_command_budget(
        db,
        root,
        history.id.generation.len() + "operator".len() + request.len() + encoded.len(),
    )?;
    let receipt = json!({"v":1,"ok":true,"request_id":request,"history":history.id,
        "disposition":"accepted","result":{"phase":"planned","operation_id":op}});
    db.execute_batch("SAVEPOINT post_delivery_cleanup")?;
    let enqueued = (|| -> Result<()> {
        history::record(
            db,
            &history.id.generation,
            "operator",
            &request,
            &encoded,
            &receipt,
        )?;
        admit(
            db,
            &op,
            Admission {
                actor: Actor::Operator,
                principal: "operator",
                request: &request,
                command: &command,
                root,
                history: &history,
            },
        )?;
        Ok(())
    })();
    match enqueued {
        Ok(()) => db.execute_batch("RELEASE post_delivery_cleanup")?,
        Err(err) => {
            let _ = db
                .execute_batch("ROLLBACK TO post_delivery_cleanup; RELEASE post_delivery_cleanup");
            return Err(err);
        }
    }
    Ok(collect_prunable_integration_refs(
        db,
        run_id,
        Path::new(&repo_root),
    ))
}

pub fn prune_approved_integration_refs(db: &Connection) {
    let approved: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !approved {
        return;
    }
    let Ok(mut stmt) = db.prepare(
        "SELECT r.canonical_root, i.integration_ref
         FROM automation_integration i
         JOIN automation_run ar ON ar.id=i.run_id
         JOIN automation_policy p ON p.generation=ar.generation AND p.revision=ar.policy_revision
         JOIN git_repo r ON r.id=p.repo_id
         WHERE i.integration_ref IS NOT NULL
           AND i.integration_ref LIKE 'refs/caor/integration/%'
           AND NOT EXISTS (
               SELECT 1 FROM automation_task_lineage l
               JOIN task t ON t.id=l.task_id
               WHERE l.kind='integration_fix' AND l.integration_id=i.id
                 AND t.state NOT IN ('accepted','cancelled','failed')
           )",
    ) else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    else {
        return;
    };
    for (repo_root, ref_name) in rows.flatten() {
        let _ = std::process::Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "update-ref",
                "-d",
                &ref_name,
            ])
            .current_dir(&repo_root)
            .output();
    }
}

pub(super) fn collect_prunable_integration_refs(
    db: &Connection,
    run_id: i64,
    repo_root: &Path,
) -> Vec<(PathBuf, String)> {
    let approved: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !approved {
        return Vec::new();
    }
    let Ok(mut stmt) = db.prepare(
        "SELECT i.integration_ref
         FROM automation_integration i
         WHERE i.run_id=?1
           AND i.integration_ref IS NOT NULL
           AND i.integration_ref LIKE 'refs/caor/integration/%'
           AND NOT EXISTS (
               SELECT 1 FROM automation_task_lineage l
               JOIN task t ON t.id=l.task_id
               WHERE l.kind='integration_fix' AND l.integration_id=i.id
                 AND t.state NOT IN ('accepted','cancelled','failed')
           )",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([run_id], |r| r.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.flatten()
        .map(|ref_name| (repo_root.to_path_buf(), ref_name))
        .collect()
}
