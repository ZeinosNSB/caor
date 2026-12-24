use super::*;

// All Git subprocess observations precede the write lock. Recheck directory
// identities, history and the mutable gates under the lock for every effect.
pub struct Dispatch {
    id: i64,
    generation: String,
    repository: Result<ApprovedRepository>,
    writers: BTreeMap<i64, Result<()>>,
    repo_id: i64,
    base: String,
    policy: AutomationPolicy,
    runtime: Value,
    profiles: Value,
    verifier: Value,
}

pub fn dispatch_context(db: &Connection) -> Result<Option<Dispatch>> {
    let row = db
        .query_row(
            "SELECT r.id,r.generation,r.policy_revision,p.repo_id,r.base_oid,p.policy,
                r.runtime_snapshot,r.profile_snapshots,r.verifier_snapshot
         FROM automation_run r JOIN automation_policy p
           ON p.generation=r.generation AND p.revision=r.policy_revision
         JOIN history h ON h.generation=r.generation AND h.mode='active' AND h.recovery_id IS NULL",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((id, generation, revision, repo_id, base, policy, runtime, profiles, verifier)) = row
    else {
        return Ok(None);
    };
    let repository = checked_repository(db, &generation, revision);
    let mut stmt = db.prepare_cached(
        "SELECT a.id,w.worktree_path,COALESCE(l.start_oid,?1)
         FROM attempt a
         JOIN managed_writer_ready w ON w.attempt_id=a.id
         LEFT JOIN automation_task_lineage l
           ON l.task_id=a.task_id AND l.task_rev=a.task_rev AND l.start_oid IS NOT NULL
         WHERE a.state='queued' AND a.cancel_requested=0",
    )?;
    let ready_writers = stmt
        .query_map([&base], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let writers = ready_writers
        .into_iter()
        .map(|(attempt, path, expected_start)| {
            let proof = (|| -> Result<()> {
                git_operations::worker_worktree_scope(db, attempt)?;
                require(
                    git::git(Path::new(&path), &["rev-parse", "HEAD"])? == expected_start,
                    "OWNERSHIP_UNPROVEN",
                    "worktree start commit changed",
                )
            })();
            (attempt, proof)
        })
        .collect::<BTreeMap<_, _>>();
    Ok(Some(Dispatch {
        id,
        writers,
        repository,
        generation,
        repo_id,
        base,
        policy: serde_json::from_str(&policy)?,
        runtime: serde_json::from_str(&runtime)?,
        profiles: serde_json::from_str(&profiles)?,
        verifier: serde_json::from_str(verifier.as_deref().unwrap_or("null"))?,
    }))
}

impl Dispatch {
    fn gate(&self, engine: &Engine, db: &Connection, provision: Option<&str>) -> Result<()> {
        let history = History::load(db)?;
        require(
            history.mode == "active"
                && history.id.generation == self.generation
                && !external_mutation_held(db)?
                && !engine.restore_quarantined(),
            "RECOVERY_HOLD",
            "automatic effects require active original history",
        )?;
        require(
            !crate::operator_lifecycle::objective_is_completed(db)?,
            "OBJECTIVE_COMPLETED",
            "objective already completed",
        )?;
        require(
            scheduler::status(db)?["paused"] == false,
            "PAUSED",
            "scheduler is paused",
        )?;
        let (runtime, observed) = runtime_preflight(engine, &self.policy, &self.profiles)?;
        if required_providers(&self.profiles)?.contains(&ProviderId::Omp) {
            let used: i64 = db.query_row(
                "SELECT provider_requests_used FROM automation_run WHERE id=?1",
                [self.id],
                |r| r.get(0),
            )?;
            require(
                observed >= used,
                "PROVIDER_BUDGET_UNAVAILABLE",
                "relay request counter is missing or decreased",
            )?;
        }
        require(
            snapshot_matches(&self.runtime, &runtime),
            "PROVIDER_RUNTIME_CHANGED",
            "restore the approved provider runtime",
        )?;
        require(
            serde_json::to_value(verifier(engine, &self.policy)?)? == self.verifier,
            "VERIFIER_CHANGED",
            "restore the approved verifier",
        )?;
        let repo = self.repository.as_ref().map_err(|_| {
            Rejected(
                "OWNERSHIP_UNPROVEN",
                "the approved repository identity changed",
            )
        })?;
        require(
            RepositoryIdentity::observe(&repo.checkout, &repo.git_common_dir)? == repo.identity,
            "OWNERSHIP_UNPROVEN",
            "the approved repository identity changed",
        )?;
        if let Some(root) = &self.policy.provision_root {
            require(
                root.starts_with(engine.state_root())
                    && root.canonicalize().is_ok_and(|p| p == *root && p.is_dir()),
                "INVALID_PROVISION_ROOT",
                "restore the approved private worktree directory",
            )?;
        }
        require(
            !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_run WHERE state='uncertain')",
                [],
                |r| r.get::<_, bool>(0),
            )?,
            "RECOVERY_HOLD",
            "provider ownership requires reconciliation",
        )?;
        if let Some(id) = provision {
            let owns_fence=db.query_row(
                "SELECT EXISTS(SELECT 1 FROM git_repo_fence WHERE repo_id=?1 AND operation_id=?2)
                  AND NOT EXISTS(SELECT 1 FROM managed_worktree WHERE repo_id=?1 AND phase='quarantined')",
                params![self.repo_id,id],|r|r.get(0),
            )?;
            require(
                owns_fence,
                "RECOVERY_HOLD",
                "worktree provision lost repository ownership",
            )?;
        } else {
            git_operations::check_repo_unfenced(db, self.repo_id)?;
        }
        crate::maintenance::check_command_budget(db, engine.state_root(), 1)?;
        Ok(())
    }

    fn supervisor_profile(&self, db: &Connection) -> Result<()> {
        require(
            managed_profile(db, &self.policy.supervisor_profile_id, "supervisor")?
                == self.profiles["supervisor"],
            "PROFILE_RUNTIME_MISMATCH",
            "restore the approved Supervisor profile",
        )?;
        Ok(())
    }

    pub fn request_supervisor(&self, engine: &Engine, db: &Connection) -> Result<Value> {
        self.gate(engine, db, None)?;
        self.supervisor_profile(db)?;
        let provider = provider_id_of(&self.profiles["supervisor"])?;
        let updated = db.execute(
            "UPDATE automation_run SET supervisor_turns_used=supervisor_turns_used+1
             WHERE id=?1 AND supervisor_turns_used<?2",
            params![self.id, self.policy.limits.max_supervisor_turns],
        )?;
        require(
            updated == 1,
            "SUPERVISOR_LIMIT",
            "Supervisor turn budget exhausted",
        )?;
        let grant = crate::engine::issue_grant(db, GrantScope::Supervisor)?;
        let result = provider_runs::request(
            db,
            provider,
            grant["grant_id"].as_i64().context("Supervisor grant")?,
            false,
            false,
        )?;
        db.execute(
            "INSERT INTO automation_supervisor_run(automation_run_id,provider_run_id) VALUES (?1,?2)",
            params![self.id,result["run_id"].as_i64()],
        )?;
        Ok(result)
    }

    fn worker_gate(
        &self,
        db: &Connection,
        task: i64,
        attempt: Option<i64>,
    ) -> Result<(i64, RoleScope, String, ProviderId)> {
        let row = db
            .query_row(
                "SELECT t.revision,s.scope,s.worker_profile FROM task t
             JOIN automation_task_revision s ON s.task_id=t.id AND s.task_rev=t.revision
             WHERE t.id=?1 AND s.run_id=?2 AND ((?3 IS NULL AND t.state='ready')
               OR (t.state='queued' AND EXISTS(
                SELECT 1 FROM attempt a JOIN effect e ON e.attempt_id=a.id
                WHERE a.id=?3 AND a.task_id=t.id AND a.task_rev=t.revision
                  AND a.cancel_requested=0 AND a.state='queued'
                  AND e.state='pending' AND e.native_provider=json_extract(s.worker_profile,'$.provider'))))",
                params![task, self.id, attempt],
                |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?;
        let Some((revision, scope, profile)) = row else {
            return reject("STALE_ATTEMPT", "automatic assignment is no longer current");
        };
        if let Some(block) = scheduler::dependency_blockers(db, task, 1)?
            .into_iter()
            .next()
        {
            return block.reject();
        }
        let profile: Value = serde_json::from_str(&profile)?;
        let provider = provider_id_of(&profile)?;
        let id = profile["id"].as_str().context("approved Worker profile")?;
        require(
            self.profiles["workers"]
                .as_array()
                .is_some_and(|p| p.contains(&profile))
                && managed_profile(db, id, "worker")? == profile,
            "PROFILE_RUNTIME_MISMATCH",
            "restore the approved Worker profile",
        )?;
        let status = scheduler::status(db)?;
        let capacity = status["worker_capacity"]
            .as_i64()
            .context("scheduler capacity")?
            .min(self.policy.limits.worker_capacity.into());
        let extra = i64::from(attempt.is_none());
        require(
            scheduler::occupied_slots(db)? + extra <= capacity,
            "CAPACITY",
            "Worker capacity is full",
        )?;
        let (total, occupied): (i64, i64) = db.query_row(
            &format!(
                "SELECT count(*),
                count(*) FILTER(WHERE json_extract(s.worker_profile,'$.id')=?1 AND live)
             FROM (SELECT a.*,({} OR EXISTS(
                 SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                 WHERE g.attempt_id=a.id AND {})) live FROM attempt a) a
             JOIN automation_task_revision s ON s.task_id=a.task_id AND s.task_rev=a.task_rev
             WHERE s.run_id=?2",
                crate::recovery::ACTIVE_ATTEMPT,
                crate::recovery::OCCUPIED_RUN
            ),
            params![id, self.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        require(
            total + extra <= self.policy.limits.max_attempts.into(),
            "ATTEMPT_LIMIT",
            "automatic attempt budget exhausted",
        )?;
        require(
            occupied + extra
                <= profile["max_concurrency"]
                    .as_i64()
                    .context("profile capacity")?,
            "CAPACITY",
            "Worker profile capacity is full",
        )?;
        let scope: RoleScope = serde_json::from_str(&scope)?;
        if let Some(attempt) = attempt {
            let (kind,work_scope,repo,base):(String,Option<String>,Option<i64>,Option<String>)=db.query_row(
                "SELECT a.scope_kind,w.work_scope,w.repo_id,w.base_oid FROM attempt a
                 LEFT JOIN git_worktree w ON w.attempt_id=a.id AND w.worktree_path=a.worktree_path WHERE a.id=?1",
                [attempt],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            let matches = match &scope {
                RoleScope::ReadOnly | RoleScope::ReadOnlyValidation => {
                    kind == "read_only" && work_scope.is_none()
                }
                RoleScope::Worktree { paths } => {
                    kind == "worktree"
                        && repo == Some(self.repo_id)
                        && base.as_ref() == Some(&self.base)
                        && work_scope == Some(git::normalize_scope(&paths.join(","))?)
                }
            };
            require(
                matches,
                "LAUNCH_SCOPE_CHANGED",
                "worktree does not match the pinned assignment",
            )?;
        }
        if let RoleScope::Worktree { paths } = &scope {
            let requested_scope = git::normalize_scope(&paths.join(","))?;
            let mut stmt = db.prepare(&format!(
                "SELECT s.scope
                 FROM (SELECT a.*,({} OR EXISTS(
                     SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                     WHERE g.attempt_id=a.id AND {})) live FROM attempt a) a
                 JOIN automation_task_revision s ON s.task_id=a.task_id AND s.task_rev=a.task_rev
                 WHERE s.run_id=?1 AND a.scope_kind='worktree' AND a.id IS NOT ?2 AND live",
                crate::recovery::ACTIVE_ATTEMPT,
                crate::recovery::OCCUPIED_RUN
            ))?;
            let held_scopes = stmt
                .query_map(params![self.id, attempt], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for raw in held_scopes {
                let held_scope: RoleScope = serde_json::from_str(&raw)?;
                let overlaps = match held_scope {
                    RoleScope::Worktree { paths: held_paths } => {
                        let held_norm = git::normalize_scope(&held_paths.join(","))?;
                        git::scopes_overlap(&requested_scope, &held_norm)
                    }
                    RoleScope::ReadOnly | RoleScope::ReadOnlyValidation => true,
                };
                require(
                    !overlaps,
                    "CAPACITY",
                    "another writer holds an overlapping scope",
                )?;
            }
        }
        Ok((revision, scope, id.to_owned(), provider))
    }

    fn writer_ready(&self, attempt: i64) -> Result<()> {
        require(
            matches!(self.writers.get(&attempt), Some(Ok(()))),
            "WORKTREE_HOLD",
            "waiting for proven worktree ownership",
        )
    }

    fn worker(
        &self,
        engine: &Engine,
        db: &Connection,
        task: i64,
        attempt: Option<i64>,
    ) -> Result<()> {
        self.gate(engine, db, None)?;
        let (revision, scope, profile, provider) = self.worker_gate(db, task, attempt)?;
        if let Some(attempt) = attempt {
            self.writer_ready(attempt)?;
            let resource: Option<String> = db
                .query_row(
                    "SELECT resource_id FROM managed_writer_ready WHERE attempt_id=?1",
                    [attempt],
                    |r| r.get(0),
                )
                .optional()?;
            require(
                resource.is_some(),
                "WORKTREE_HOLD",
                "waiting for proven worktree ownership",
            )?;
            provider_runs::request_worker(
                db,
                provider,
                attempt,
                revision,
                resource.as_deref(),
                false,
            )?;
            return Ok(());
        }
        let work_scope = match &scope {
            RoleScope::ReadOnly | RoleScope::ReadOnlyValidation => WorkScope::ReadOnly,
            RoleScope::Worktree { .. } => {
                let root = self
                    .policy
                    .provision_root
                    .as_ref()
                    .context("writer provision root")?;
                let ordinal: i64 = db.query_row(
                    "SELECT count(*)+1 FROM attempt WHERE task_id=?1",
                    [task],
                    |r| r.get(0),
                )?;
                let path = root.join(format!(
                    "run-{}-task-{task}-rev-{revision}-attempt-{ordinal}",
                    self.id
                ));
                WorkScope::Worktree {
                    path: path.to_str().context("worktree path")?.into(),
                }
            }
        };
        let attempt = scheduler::admit_assignment(
            db,
            scheduler::AssignmentSpec {
                supervisor_grant_id: None,
                task_id: task,
                task_rev: revision,
                role: &WorkerRole::Reader,
                provider: Some(provider),
                work_scope: Some(&work_scope),
                profile_id: Some(&profile),
                offline_provider: true,
            },
        )?;
        if let (WorkScope::Worktree { path }, RoleScope::Worktree { paths }) = (work_scope, scope) {
            let command = Command::GitWorktreePrepare {
                repo_path: self
                    .policy
                    .repo_path
                    .to_str()
                    .context("repository path")?
                    .into(),
                worktree_path: path,
                branch: format!("caor/{}/attempt-{attempt}", self.generation),
                base_rev: Some(self.base.clone()),
                attempt_id: Some(attempt),
                work_scope: Some(paths.join(",")),
                retention_policy: Some(self.policy.worktree_retention_policy.clone()),
            };
            let history = History::load(db)?;
            let op = history::opaque_id()?;
            let request = format!("auto-provision-{op}");
            let encoded = serde_json::to_string(&command)?;
            git_operations::check_async_capacity(db)?;
            crate::maintenance::check_command_budget(
                db,
                engine.state_root(),
                self.generation.len() + "operator".len() + request.len() + encoded.len(),
            )?;
            let receipt = json!({"v":1,"ok":true,"request_id":request,"history":history.id,
                "disposition":"accepted","result":{"phase":"planned","operation_id":op}});
            history::record(
                db,
                &self.generation,
                "operator",
                &request,
                &encoded,
                &receipt,
            )?;
            git_operations::admit(
                db,
                &op,
                git_operations::Admission {
                    actor: Actor::Operator,
                    principal: "operator",
                    request: &request,
                    history: &history,
                    root: engine.state_root(),
                    command: &command,
                },
            )?;
        } else {
            if crate::verification::review_candidate(db, attempt)?.is_some() {
                crate::verification::check_review(db, engine.state_root(), attempt, None)?;
            }
            provider_runs::request_worker(db, provider, attempt, revision, None, false)?;
        }
        Ok(())
    }

    fn blocker(
        &self,
        db: &Connection,
        entity: i64,
        attempt: Option<i64>,
        error: Option<&anyhow::Error>,
    ) -> Result<()> {
        if let Some(error) = error {
            let rejected = error.downcast_ref::<Rejected>().unwrap_or(&Rejected(
                "RECOVERY_HOLD",
                "automatic admission requires ownership review",
            ));
            db.execute(
                "INSERT INTO automation_blocker VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(run_id,entity) DO UPDATE SET attempt_id=excluded.attempt_id,
                   code=excluded.code,message=excluded.message
                 WHERE attempt_id IS NOT excluded.attempt_id OR code<>excluded.code OR message<>excluded.message",
                params![self.id, entity, attempt, rejected.code(), rejected.message()],
            )?;
        } else {
            db.execute(
                "DELETE FROM automation_blocker WHERE run_id=?1 AND entity=?2",
                params![self.id, entity],
            )?;
        }
        Ok(())
    }
}

const PENDING: &str = "SELECT 0 AS entity,NULL AS attempt FROM automation_launch_intent WHERE state='pending'
 UNION ALL SELECT t.id,a.id FROM task t JOIN automation_task_revision s ON s.task_id=t.id AND s.task_rev=t.revision
 LEFT JOIN attempt a ON a.task_id=t.id AND a.task_rev=t.revision AND a.state='queued' AND a.cancel_requested=0
 WHERE t.state='ready' OR (t.state='queued' AND a.id IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM git_operation o JOIN git_worktree w ON w.id=o.worktree_id
    WHERE w.attempt_id=a.id AND o.kind='provision' AND o.phase IN ('planned','claimed'))
 AND NOT EXISTS(
 SELECT 1 FROM provider_run r JOIN agent_grant g ON r.grant_id=g.id WHERE g.attempt_id=a.id))
 ORDER BY entity";

fn observed_requests(engine: &Engine) -> Option<i64> {
    let runtime = engine.automation_runtime.as_ref()?;
    crate::relay_budget::relay_ledger(
        engine.state_root(),
        runtime.max_requests_total.into(),
        runtime.max_requests_per_run.into(),
    )["used"]
        .as_i64()
}

pub fn admit_next(engine: &Engine) -> Result<bool> {
    if git_operations::failpoint("automation_staged").is_err() {
        return Ok(false);
    }
    let mut db = engine.connect()?;
    let Some(used)=db.query_row(
        "SELECT provider_requests_used FROM automation_run r JOIN history h ON h.generation=r.generation
         WHERE h.mode='active' AND h.recovery_id IS NULL",[],|r|r.get::<_,i64>(0)
    ).optional()? else {return Ok(false)};
    // The lock-protected relay ledger is authoritative. Keep a monotone
    // high-water mark for restart and reject a missing or regressed ledger.
    if let Some(posts) = observed_requests(engine)
        && posts > used
    {
        db.execute(
            "UPDATE automation_run SET provider_requests_used=?1 WHERE provider_requests_used<?1",
            [posts],
        )?;
    }
    if crate::race::maybe_evaluate_open(engine)? {
        return Ok(true);
    }
    if !db.query_row(&format!("SELECT EXISTS({PENDING})"), [], |r| {
        r.get::<_, bool>(0)
    })? {
        return maybe_schedule_integration(engine, &db);
    }
    let Some(context) = dispatch_context(&db)? else {
        return Ok(false);
    };
    let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let pending = tx
        .prepare_cached(PENDING)?
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (entity, attempt) in pending {
        if attempt.is_some() && git_operations::failpoint("automation_provisioned").is_err() {
            continue;
        }
        let save = tx.savepoint()?;
        let result = if entity == 0 {
            context.request_supervisor(engine, &save).map(|_| ())
        } else {
            context.worker(engine, &save, entity, attempt)
        };
        match result {
            Ok(()) => {
                if entity == 0 {
                    save.execute(
                        "UPDATE automation_launch_intent SET state='bound' WHERE run_id=?1",
                        [context.id],
                    )?;
                }
                context.blocker(&save, entity, attempt, None)?;
                save.commit()?;
                tx.commit()?;
                return Ok(true);
            }
            Err(error) => {
                drop(save);
                context.blocker(&tx, entity, attempt, Some(&error))?;
            }
        }
    }
    tx.commit()?;
    maybe_schedule_integration(engine, &db)
}

pub fn maybe_schedule_integration(engine: &Engine, db: &Connection) -> Result<bool> {
    if engine.restore_quarantined()
        || external_mutation_held(db)?
        || crate::operator_lifecycle::objective_is_completed(db)?
        || scheduler::status(db)?["paused"] != false
    {
        return Ok(false);
    }
    let has_recovery_hold: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM recovery_hold JOIN history USING(generation) WHERE mode<>'historical')",
        [],
        |r| r.get(0),
    )?;
    if has_recovery_hold {
        return Ok(false);
    }
    let has_uncertain: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM provider_run WHERE state='uncertain')",
        [],
        |r| r.get(0),
    )?;
    if has_uncertain {
        return Ok(false);
    }
    let run_row: Option<(i64, String, String, String, i64)> = db
        .query_row(
            "SELECT r.id, r.generation, r.base_oid, r.verifier_snapshot, p.repo_id
             FROM automation_run r
             JOIN automation_policy p
               ON p.generation = r.generation AND p.revision = r.policy_revision
             JOIN history h
               ON h.generation = r.generation AND h.mode = 'active' AND h.recovery_id IS NULL
             WHERE r.verifier_snapshot IS NOT NULL AND r.verifier_snapshot <> 'null'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((run_id, generation, base_oid, verifier_json, repo_id)) = run_row else {
        return Ok(false);
    };
    if git_operations::check_repo_unfenced(db, repo_id).is_err() {
        return Ok(false);
    }
    let active_writer: bool = db.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1 FROM task t
                 JOIN automation_task_revision s ON s.task_id=t.id AND s.task_rev=t.revision
                 WHERE s.run_id=?1
                   AND json_extract(s.scope,'$.kind')='worktree'
                   AND t.state IN ('ready','queued','active','cancelling')
             ) OR EXISTS(
                 SELECT 1 FROM (SELECT a.*,({} OR EXISTS(
                     SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                     WHERE g.attempt_id=a.id AND {})) live FROM attempt a) a
                 JOIN automation_task_revision s ON s.task_id=a.task_id AND s.task_rev=a.task_rev
                 WHERE s.run_id=?1 AND a.scope_kind='worktree' AND a.live
             )",
            crate::recovery::ACTIVE_ATTEMPT,
            crate::recovery::OCCUPIED_RUN
        ),
        [run_id],
        |r| r.get(0),
    )?;
    if active_writer {
        return Ok(false);
    }
    let mut stmt = db.prepare_cached(
        "SELECT a.task_id, a.task_rev, r.id, a.id, c.worktree_id, c.commit_oid, w.work_scope
         FROM automation_task_revision s
         JOIN task t ON t.id = s.task_id AND t.revision = s.task_rev
         JOIN attempt a ON a.task_id = t.id AND a.task_rev = t.revision
           AND a.state = 'reported' AND a.cancel_requested = 0
         JOIN delegation d ON d.attempt_id = a.id
         JOIN report r ON r.id = d.final_report_id AND r.attempt_id = a.id AND r.kind = 'final'
         JOIN report_candidate c ON c.report_id = r.id AND c.attempt_id = a.id AND c.generation = ?2
         JOIN git_worktree w ON w.id = c.worktree_id AND w.attempt_id = a.id
           AND w.base_oid = ?3 AND w.candidate_oid = c.commit_oid AND w.work_scope IS NOT NULL
         JOIN managed_worktree m ON m.worktree_id = w.id
           AND m.owner_generation = ?2 AND m.owner_attempt_id = a.id AND m.phase = 'usable'
         JOIN automatic_verification v ON v.report_id = r.id
         JOIN automation_run u ON u.id = ?1
           AND json_extract(v.profile, '$.argv') = json_extract(u.verifier_snapshot, '$.test_argv')
           AND json_extract(v.profile, '$.timeout_ms') IS json_extract(u.verifier_snapshot, '$.timeout_ms')
         WHERE s.run_id = ?1
           AND json_extract(s.scope, '$.kind') = 'worktree'
           AND NOT EXISTS (SELECT 1 FROM report_rejection re WHERE re.report_id = r.id)
           AND NOT EXISTS (SELECT 1 FROM attempt n WHERE n.task_id = t.id AND n.id > a.id)
           AND EXISTS (
               SELECT 1 FROM verification_seal vs
               JOIN git_operation o ON o.operation_id = vs.operation_id
                 AND o.kind = 'verify' AND o.phase = 'applied'
               JOIN verification_evidence e ON e.operation_id = vs.operation_id
                 AND e.outcome = 'passed'
               WHERE vs.task_id = a.task_id AND vs.task_rev = a.task_rev
                 AND vs.attempt_id = a.id AND vs.worktree_id = w.id
                 AND vs.generation = ?2 AND vs.base_oid = ?3
                 AND vs.commit_oid = c.commit_oid AND vs.profile = v.profile
           )
         ORDER BY a.task_id, a.task_rev, r.id",
    )?;
    let inputs = stmt
        .query_map(params![run_id, generation, base_oid], |r| {
            Ok(crate::git_integration::IntegrationInput {
                task_id: r.get(0)?,
                task_rev: r.get(1)?,
                report_id: r.get(2)?,
                attempt_id: r.get(3)?,
                worktree_id: r.get(4)?,
                commit_oid: r.get(5)?,
                work_scope: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let superseded = crate::operator_lifecycle::superseded_tasks(db)?;
    let inputs: Vec<_> = inputs
        .into_iter()
        .filter(|input| !superseded.contains(&input.task_id))
        .collect();
    if inputs.len() < 2 {
        return Ok(false);
    }
    let (input_digest, inputs_json) =
        crate::git_integration::compute_input_digest(&base_oid, &inputs);
    let already_exists: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM automation_integration
             WHERE run_id = ?1 AND input_digest = ?2
         )",
        params![run_id, input_digest],
        |r| r.get(0),
    )?;
    if already_exists {
        return Ok(false);
    }
    let verifier_val: Value = serde_json::from_str(&verifier_json)?;
    let argv: Option<Vec<String>> = verifier_val
        .get("test_argv")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    let timeout_ms: Option<u64> = verifier_val.get("timeout_ms").and_then(Value::as_u64);
    let profile = crate::verification::Profile::new(argv, timeout_ms)?;
    let mut write_conn = engine.connect()?;
    let tx = write_conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let still_exists: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM automation_integration
             WHERE run_id = ?1 AND input_digest = ?2
         )",
        params![run_id, input_digest],
        |r| r.get(0),
    )?;
    if still_exists {
        return Ok(false);
    }
    let integration_id: i64 = tx.query_row(
        "INSERT INTO automation_integration(run_id, generation, base_oid, input_digest, inputs_json, outcome)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending')
         RETURNING id",
        params![run_id, generation, base_oid, input_digest, inputs_json],
        |r| r.get(0),
    )?;
    let op_id = match git_operations::enqueue_integration(
        &tx,
        engine.state_root(),
        integration_id,
        run_id,
        base_oid,
        inputs,
        profile,
    ) {
        Ok(op) => op,
        Err(error)
            if error
                .downcast_ref::<Rejected>()
                .is_some_and(|r| r.typed_code().is_deferrable_admission()) =>
        {
            drop(tx);
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    tx.execute(
        "UPDATE automation_integration SET operation_id = ?1 WHERE id = ?2",
        params![op_id, integration_id],
    )?;
    tx.commit()?;
    Ok(true)
}

pub fn continue_if_ready(engine: &Engine) -> Result<bool> {
    if git_operations::failpoint("automation_staged").is_err() {
        return Ok(false);
    }
    let mut db = engine.connect()?;
    let active_bound: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM automation_run r
             JOIN history h ON h.generation=r.generation AND h.mode='active' AND h.recovery_id IS NULL
             JOIN automation_launch_intent i ON i.run_id=r.id AND i.state='bound'
         )",
        [],
        |r| r.get(0),
    )?;
    if !active_bound {
        return Ok(false);
    }
    let Some(context) = dispatch_context(&db)? else {
        return Ok(false);
    };
    let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::supervisor_continuation::supersede_stale(&tx)?;
    if crate::operator_lifecycle::proposal_blocks_supervisor(&tx)? {
        context.blocker(&tx, 0, None, None)?;
        tx.commit()?;
        return Ok(false);
    }
    let next_wake: Option<i64> = tx
        .query_row(
            "SELECT id FROM supervisor_continuation
             WHERE generation=?1 AND state='pending'
             ORDER BY event_seq LIMIT 1",
            [&context.generation],
            |r| r.get(0),
        )
        .optional()?;
    let Some(wake_id) = next_wake else {
        context.blocker(&tx, 0, None, None)?;
        tx.commit()?;
        return Ok(false);
    };
    let save = tx.savepoint()?;
    let result = (|| -> Result<()> {
        crate::supervisor_continuation::require_vacant(&save)?;
        context.gate(engine, &save, None)?;
        context.supervisor_profile(&save)?;
        let provider = provider_id_of(&context.profiles["supervisor"])?;
        crate::supervisor_continuation::claim(&save, wake_id, provider)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            context.blocker(&save, 0, None, None)?;
            save.commit()?;
            tx.commit()?;
            Ok(true)
        }
        Err(error) => {
            drop(save);
            context.blocker(&tx, 0, None, Some(&error))?;
            tx.commit()?;
            Ok(false)
        }
    }
}

impl Dispatch {
    pub fn claim_allowed(
        &self,
        engine: &Engine,
        db: &Connection,
        attempt: Option<i64>,
        provision: Option<&str>,
    ) -> Result<bool> {
        let entity = if let Some(a) = attempt {
            db.query_row("SELECT task_id FROM attempt WHERE id=?1", [a], |r| r.get(0))?
        } else {
            0
        };
        let validated = (|| -> Result<()> {
            self.gate(engine, db, provision)?;
            if let Some(attempt) = attempt {
                let (_, scope, _, _) = self.worker_gate(db, entity, Some(attempt))?;
                if crate::verification::review_candidate(db, attempt)?.is_some() {
                    crate::verification::check_review(db, engine.state_root(), attempt, None)?;
                }
                if provision.is_none() && matches!(scope, RoleScope::Worktree { .. }) {
                    self.writer_ready(attempt)?;
                    git_operations::worker_worktree_scope(db, attempt)?;
                }
            } else {
                self.supervisor_profile(db)?;
            }
            Ok(())
        })();
        self.blocker(db, entity, attempt, validated.as_ref().err())?;
        Ok(validated.is_ok())
    }
}

pub fn record_plan_blocker(
    db: &Connection,
    run_id: i64,
    task_id: Option<i64>,
    code: &str,
    message: &str,
) -> Result<()> {
    let entity = task_id.unwrap_or(0);
    db.execute(
        "INSERT INTO automation_blocker VALUES (?1,?2,NULL,?3,?4)
         ON CONFLICT(run_id,entity) DO UPDATE SET attempt_id=NULL,
           code=excluded.code,message=excluded.message
         WHERE attempt_id IS NOT NULL OR code<>excluded.code OR message<>excluded.message",
        params![run_id, entity, code, message],
    )?;
    Ok(())
}

pub fn check_proposal_gate(db: &Connection, reports: &BTreeSet<i64>) -> Result<()> {
    let Some((run_id, generation, base_oid)): Option<(i64, String, String)> = db
        .query_row(
            "SELECT id,generation,base_oid FROM automation_run WHERE objective_id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    let superseded = crate::operator_lifecycle::superseded_tasks(db)?;
    let mut worktree_inputs: Vec<crate::git_integration::IntegrationInput> = Vec::new();
    for &report_id in reports {
        let row: Option<(i64, i64, i64, String)> = db
            .query_row(
                "SELECT a.task_id,a.task_rev,a.id,json_extract(s.scope,'$.kind')
                 FROM report r
                 JOIN attempt a ON a.id=r.attempt_id
                 JOIN automation_task_revision s
                   ON s.task_id=a.task_id AND s.task_rev=a.task_rev AND s.run_id=?1
                 WHERE r.id=?2",
                params![run_id, report_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((task_id, task_rev, attempt_id, scope_kind)) = row else {
            return reject(
                "CONFLICT",
                "proposal report does not belong to the active automatic Run",
            );
        };
        if scope_kind == "worktree" {
            let proof: Option<(String, String, i64, Option<String>)> = db
                .query_row(
                    "SELECT c.commit_oid,s.operation_id,c.worktree_id,w.work_scope
                     FROM report_candidate c
                     JOIN automatic_verification v ON v.report_id=c.report_id
                     JOIN automation_run u ON u.id=?1
                       AND json_extract(v.profile,'$.argv')=json_extract(u.verifier_snapshot,'$.test_argv')
                       AND json_extract(v.profile,'$.timeout_ms') IS json_extract(u.verifier_snapshot,'$.timeout_ms')
                     JOIN git_worktree w ON w.id=c.worktree_id AND w.attempt_id=c.attempt_id
                       AND w.base_oid=?2 AND w.candidate_oid=c.commit_oid
                     JOIN verification_seal s ON s.task_id=?3 AND s.task_rev=?4
                       AND s.attempt_id=c.attempt_id AND s.worktree_id=w.id
                       AND s.generation=?5 AND s.base_oid=?2
                       AND s.commit_oid=c.commit_oid AND s.profile=v.profile
                     JOIN git_operation o ON o.operation_id=s.operation_id
                       AND o.kind='verify' AND o.phase='applied'
                     JOIN verification_evidence e ON e.operation_id=s.operation_id
                       AND e.outcome='passed'
                     WHERE c.report_id=?6 AND c.attempt_id=?7 AND c.generation=?5
                     ORDER BY s.resource_epoch DESC,o.rowid DESC LIMIT 1",
                    params![run_id, base_oid, task_id, task_rev, generation, report_id, attempt_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((commit_oid, operation_id, worktree_id, work_scope)) = proof else {
                return reject(
                    "VERIFICATION_REQUIRED",
                    "proposal requires passed sealed verification against the Run base for the current candidate",
                );
            };
            if !superseded.contains(&task_id) {
                worktree_inputs.push(crate::git_integration::IntegrationInput {
                    task_id,
                    task_rev,
                    report_id,
                    attempt_id,
                    worktree_id,
                    commit_oid,
                    work_scope: work_scope.unwrap_or_default(),
                });
            }
            // Check any candidate_verified dependency on the writer task so rework cannot skip review.
            let has_reviewer: bool = db.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM task_dependency d
                     WHERE d.depends_on_task_id=?1 AND d.kind='candidate_verified'
                 )",
                [task_id],
                |r| r.get(0),
            )?;
            if has_reviewer {
                let mut stmt = db.prepare_cached(
                    "SELECT r.id,rv.verdict
                     FROM task_dependency d
                     JOIN task rt ON rt.id=d.task_id
                     JOIN attempt ra ON ra.task_id=rt.id AND ra.task_rev=rt.revision AND ra.state='reported'
                     JOIN delegation dl ON dl.attempt_id=ra.id
                     JOIN report r ON r.id=dl.final_report_id AND r.attempt_id=ra.id AND r.kind='final'
                     JOIN automation_review_assignment b
                       ON b.reviewer_attempt=ra.id AND b.report_id=?1 AND b.operation_id=?2
                     JOIN automation_review_verdict rv ON rv.report_id=r.id AND rv.reviewer_attempt=ra.id
                     WHERE d.depends_on_task_id=?3 AND d.required_rev=?4 AND d.kind='candidate_verified'
                       AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id)
                       AND NOT EXISTS(SELECT 1 FROM attempt n WHERE n.task_id=rt.id AND n.id>ra.id)",
                )?;
                let passed = stmt
                    .query_map(params![report_id, operation_id, task_id, task_rev], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .any(|(rid, verdict)| reports.contains(&rid) && verdict == "pass");
                require(
                    passed,
                    "REVIEW_REQUIRED",
                    "proposal requires a current passing review verdict for the verified candidate",
                )?;
            }
        } else {
            let assignment: Option<(i64, String)> = db
                .query_row(
                    "SELECT report_id,operation_id FROM automation_review_assignment
                     WHERE reviewer_attempt=?1",
                    [attempt_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((reviewed_report, reviewed_op)) = assignment {
                let current_pass: bool = db.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM automation_verified_candidate v
                         JOIN automation_review_verdict rv
                           ON rv.report_id=?1 AND rv.reviewer_attempt=?2
                         WHERE v.reviewer_task=?3 AND v.reviewer_rev=?4
                           AND v.report_id=?5 AND v.operation_id=?6
                           AND rv.verdict='pass'
                     )",
                    params![
                        report_id,
                        attempt_id,
                        task_id,
                        task_rev,
                        reviewed_report,
                        reviewed_op
                    ],
                    |r| r.get(0),
                )?;
                require(
                    current_pass,
                    "REVIEW_REQUIRED",
                    "review report must be a passing verdict for the current verified candidate",
                )?;
            }
        }
    }
    if worktree_inputs.len() >= 2 {
        let (input_digest, _) =
            crate::git_integration::compute_input_digest(&base_oid, &worktree_inputs);
        let integration: Option<(String, bool)> = db
            .query_row(
                "SELECT i.outcome,
                        i.outcome = 'passed'
                        AND i.combined_oid IS NOT NULL
                        AND i.integration_ref IS NOT NULL
                        AND EXISTS (
                            SELECT 1 FROM git_operation o
                            JOIN verification_seal vs ON vs.operation_id = o.operation_id
                              AND vs.generation = ?3
                              AND vs.base_oid = ?4
                              AND vs.commit_oid = i.combined_oid
                            JOIN automation_run u ON u.id = i.run_id
                              AND json_extract(vs.profile, '$.argv') = json_extract(u.verifier_snapshot, '$.test_argv')
                              AND json_extract(vs.profile, '$.timeout_ms') IS json_extract(u.verifier_snapshot, '$.timeout_ms')
                            JOIN verification_evidence e ON e.operation_id = o.operation_id
                              AND e.outcome = 'passed'
                            WHERE o.operation_id = i.operation_id
                              AND o.kind = 'integrate'
                              AND o.phase = 'applied'
                        )
                 FROM automation_integration i
                 WHERE i.run_id = ?1 AND i.input_digest = ?2",
                params![run_id, input_digest, generation, base_oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match integration {
            None => {
                return reject(
                    "INTEGRATION_REQUIRED",
                    "proposal with multiple worktree candidates requires passed automated integration verification",
                );
            }
            Some((outcome, _)) if outcome == "pending" => {
                return reject(
                    "INTEGRATION_REQUIRED",
                    "automated integration verification is still pending for these candidates",
                );
            }
            Some((_, true)) => {}
            Some(_) => {
                return reject(
                    "INTEGRATION_FAILED",
                    "automated integration verification did not pass for these candidates",
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_providers_collects_only_policy_providers() {
        let profiles = json!({
            "supervisor": {"id": "sup", "provider": "codex"},
            "workers": [
                {"id": "w1", "provider": "antigravity"},
                {"id": "w2", "provider": "codex"}
            ]
        });
        let needed = required_providers(&profiles).unwrap();
        assert_eq!(
            needed,
            BTreeSet::from([ProviderId::Codex, ProviderId::Antigravity])
        );
        assert!(!needed.contains(&ProviderId::Omp));
    }

    #[test]
    fn provider_id_of_rejects_unknown_provider() {
        assert_eq!(
            provider_id_of(&json!({"provider": "omp"})).unwrap(),
            ProviderId::Omp
        );
        assert_eq!(
            provider_id_of(&json!({"provider": "codex"})).unwrap(),
            ProviderId::Codex
        );
        assert_eq!(
            provider_id_of(&json!({"provider": "antigravity"})).unwrap(),
            ProviderId::Antigravity
        );
        assert!(provider_id_of(&json!({"provider": "fake"})).is_err());
    }

    #[test]
    fn snapshot_matches_supports_new_map_and_legacy_flat_omp() {
        let current = json!({
            "providers": {
                "omp": {"mode": "managed_offline", "model": "fixture/default"},
                "codex": {"mode": "offline", "model": "gpt-6.2-sol"}
            }
        });
        let expected_new = current.clone();
        assert!(snapshot_matches(&expected_new, &current));

        let mut changed_codex = current.clone();
        changed_codex["providers"]["codex"]["model"] = json!("other-model");
        assert!(!snapshot_matches(&expected_new, &changed_codex));

        // Legacy flat OMP snapshot (no "providers" wrapper).
        let legacy_omp = json!({"mode": "managed_offline", "model": "fixture/default"});
        assert!(snapshot_matches(&legacy_omp, &current));

        let mut changed_omp = current;
        changed_omp["providers"]["omp"]["model"] = json!("fixture/changed");
        assert!(!snapshot_matches(&legacy_omp, &changed_omp));
    }

    #[test]
    fn suggest_default_policy_is_read_only_and_uses_registered_repo_and_profiles() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../migrations/schema.sql"))
            .unwrap();
        assert!(suggest_default_policy(&db).unwrap().is_none());
        db.execute(
            "INSERT INTO git_repo(canonical_root, git_common_dir) VALUES ('/tmp/demo', '/tmp/demo/.git')",
            [],
        )
        .unwrap();
        let suggested = suggest_default_policy(&db).unwrap().unwrap();
        assert_eq!(suggested.repo_path, PathBuf::from("/tmp/demo"));
        assert!(suggested.write_scopes.is_empty());
        assert!(!suggested.supervisor_profile_id.is_empty());
        assert!(!suggested.worker_profile_ids.is_empty());
        assert_eq!(suggested.limits.max_tasks, 8);
    }
}
