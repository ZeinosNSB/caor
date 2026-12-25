use super::*;

pub fn dispatch_error(id: &str, error: anyhow::Error) -> Result<Value> {
    if let Some(item) = error.downcast_ref::<crate::worker_roles::PlanItemRejection>() {
        let mut reply = failure(Some(id), item.reason.0, item.reason.1);
        reply["error"]["item_key"] = json!(item.key);
        return Ok(reply);
    }
    if let Some(err) = error.downcast_ref::<crate::judgment::JudgmentError>() {
        return Ok(failure(Some(id), err.code, &err.message));
    }
    if let Some(rejected) = error.downcast_ref::<Rejected>() {
        return Ok(failure(Some(id), rejected.code(), rejected.message()));
    }
    Err(error)
}

pub(super) fn validate_judge_attempt(db: &Connection, principal: &Principal) -> Result<i64> {
    let attempt_id = principal.attempt.ok_or(Rejected(
        "DENIED",
        "judge.evaluate requires an active worker attempt",
    ))?;
    let item = visible_assignment(db, principal.actor, attempt_id)?;
    require(
        item.state == "active",
        "STALE_ATTEMPT",
        "judge attempt must be active",
    )?;
    let has_cap = item.worker_role.as_ref().is_some_and(|r| {
        r.capabilities
            .contains(&crate::role_registry::RoleCapability::JudgmentTypesafe)
    });
    require(
        has_cap,
        "DENIED",
        "assigned worker role does not have judgment_typesafe capability",
    )?;
    Ok(attempt_id)
}

pub(super) fn dispatch(
    db: &Connection,
    principal: &Principal,
    command: &Command,
    provider: &FakeProvider,
    engine: &Engine,
) -> Result<Value> {
    use Command::*;
    let offline_provider = engine.offline_provider;
    let state_root = engine.state_root();
    let actor = principal.actor;
    let allowed = match command {
        Describe | ReceiptGet { .. } => true,
        StorageStatus => actor == Actor::Operator,
        Open { .. }
        | AutomationPolicySet { .. }
        | AutomationRun { .. }
        | WorkerRoleUpsert(_)
        | OperatorCreateTask { .. }
        | Providers
        | PlanOmp { .. }
        | PlanProvider { .. }
        | StartProvider { .. }
        | StartTrustedNative { .. }
        | LaunchWorker { .. }
        | ProviderRun { .. }
        | StopProvider { .. }
        | ReviewQueue { .. }
        | Snapshot
        | Events { .. }
        | Abandon { .. }
        | ReconcileObservation { .. }
        | IssueGrant { .. }
        | RevokeGrant { .. }
        | ObserveSession { .. }
        | SchedulerExplain { .. }
        | RecoveryAttemptGet { .. }
        | ConfigureScheduler { .. }
        | PauseScheduler { .. }
        | ResumeScheduler
        | CancelAttempt { .. }
        | ProfileUpsert(_)
        | TypeSafeConfigSet(_)
        | ObjectiveProfiles { .. }
        | AttachExternalSupervisor { .. }
        | DetachExternalSupervisor
        | GitWorktreePrepare { .. }
        | GitWorktreeCleanup { .. }
        | GitDeliveryPreview { .. }
        | GitDeliveryCombine { .. }
        | GitDeliveryApply { .. }
        | GitDeliveryReconcile { .. }
        | OperationStatus { .. }
        | GitOperationInspect { .. }
        | GitOperationAbandon { .. }
        | GitOperationReconcile { .. }
        | Accept { .. }
        | ApproveCompletion { .. }
        | RequestCompletionChanges { .. }
        | SupervisorContinue { .. }
        | InterventionList { .. }
        | InterventionAnswer { .. }
        | SupervisorContinuationList { .. }
        | RejectReview { .. }
        | FindingCreate { .. }
        | FindingResolve { .. }
        | FindingSendToAgent { .. } => actor == Actor::Operator,
        AutomationPlan { .. }
        | CreateTask { .. }
        | FollowUp { .. }
        | FanOut { .. }
        | Assign { .. }
        | BeginHandoff { .. }
        | SupervisorContinuationAck { .. }
        | ProposeCompletion { .. } => actor == Actor::Supervisor,
        ReviseTask { .. }
        | AddDependency { .. }
        | GroupStatus { .. }
        | RaceCreate(_)
        | RaceStatus { .. }
        | RaceResolve(_)
        | PollHandoff { .. }
        | SchedulerStatus
        | ProfileList
        | GitWorktreeVerify { .. }
        | GitDeliveryStatus { .. }
        | SupervisorBriefing
        | WorkerRoleList { .. }
        | ActivityList { .. }
        | FindingList { .. } => actor == Actor::Operator || actor == Actor::Supervisor,
        GitCandidateCommit { .. } => actor == Actor::Operator || actor == Actor::Worker,
        InterventionAsk { .. } => principal.grant_id.is_some(),
        Report { .. } | CandidateInspect { .. } | JudgeEvaluate(_) => actor == Actor::Worker,
        Inbox { .. } | Ack { .. } | Message { .. } => actor.peer().is_some(),
        Objective | Roles | Assignment { .. } | InspectResult { .. } | Delegation { .. } => true,
    };
    require(allowed, "DENIED", "operation is outside the channel's role")?;
    if matches!(
        command,
        CreateTask { .. }
            | OperatorCreateTask { .. }
            | FollowUp { .. }
            | FanOut { .. }
            | Assign { .. }
            | BeginHandoff { .. }
            | IssueGrant { .. }
            | LaunchWorker { .. }
            | StartProvider { .. }
            | StartTrustedNative { .. }
            | AttachExternalSupervisor { .. }
            | SupervisorContinue { .. }
            | ReviseTask { .. }
            | AddDependency { .. }
    ) {
        let automatic: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_run WHERE objective_id=1)",
            [],
            |row| row.get(0),
        )?;
        require(
            !automatic,
            "AUTO_PLAN_REQUIRED",
            "automatic tasks require the automation plan and its pinned inputs",
        )?;
    }
    if matches!(
        command,
        GitWorktreePrepare { .. }
            | GitWorktreeVerify { .. }
            | GitWorktreeCleanup { .. }
            | GitCandidateCommit { .. }
            | GitDeliveryPreview { .. }
            | GitDeliveryCombine { .. }
            | GitDeliveryApply { .. }
            | GitDeliveryReconcile { .. }
            | InterventionAsk { .. }
            | InterventionAnswer { .. }
            | SupervisorContinue { .. }
            | StartProvider { .. }
            | StartTrustedNative { .. }
            | LaunchWorker { .. }
            | StopProvider { .. }
            | ObserveSession { .. }
            | AttachExternalSupervisor { .. }
            | Abandon { .. }
            | ReconcileObservation { .. }
    ) {
        require(
            !external_mutation_held(db)?,
            "RECOVERY_HOLD",
            "external mutations remain fenced for restored history",
        )?;
    }
    if let CancelAttempt { attempt_id, .. }
    | Accept { attempt_id, .. }
    | RejectReview { attempt_id, .. } = command
    {
        ensure_current_attempt(db, *attempt_id)?;
    }
    match command {
        Open { goal, criterion } => {
            validate_text(goal)?;
            validate_text(criterion)?;
            let inserted = db.execute(
                "INSERT OR IGNORE INTO objective VALUES (1,?1,?2)",
                params![goal, criterion],
            )?;
            require(
                inserted == 1,
                "CONFLICT",
                "this fixture already has an objective",
            )?;
            event(db, "objective.opened", 1)?;
            objective(db)
        }
        AutomationPolicySet { policy } => crate::automation::set_policy(engine, db, policy),
        AutomationRun {
            goal,
            expected_policy_revision,
        } => crate::automation::start(engine, db, goal, *expected_policy_revision),
        AutomationPlan { tasks } => {
            let run_id = crate::automation::supervisor_run_for_grant(db, principal.grant_id)?
                .ok_or(Rejected(
                    "AUTO_SUPERVISOR_REQUIRED",
                    "bound automatic Supervisor required",
                ))?;
            let registry = engine.role_registry()?;
            crate::worker_roles::plan_with_registry(db, &registry, run_id, tasks)
        }
        WorkerRoleUpsert(spec) => {
            let registry = engine.role_registry()?;
            crate::worker_roles::upsert_with_registry(db, spec, &registry)
        }
        TypeSafeConfigSet(update) => {
            let (_spec, status) = crate::judgment::save_from_ui(engine.state_root(), update)?;
            event(db, "typesafe.config_updated", 1)?;
            Ok(status)
        }
        JudgeEvaluate(_) => reject(
            "UNAVAILABLE",
            "judge evaluation must run via 3-phase handler",
        ),
        WorkerRoleList {
            section,
            after,
            query,
        } => {
            let registry = engine.role_registry()?;
            crate::worker_roles::list_with_registry(
                db,
                &registry,
                actor == Actor::Operator,
                crate::automation::supervisor_run_for_grant(db, principal.grant_id)?,
                *section,
                after.as_deref(),
                query.as_deref(),
            )
        }
        Objective => objective(db),
        ProposeCompletion {
            summary,
            report_ids,
        } => propose_completion(db, summary, report_ids),
        ApproveCompletion {
            proposal_id,
            deliveries,
        } => operator_lifecycle::approve_completion(db, *proposal_id, deliveries),
        RequestCompletionChanges {
            proposal_id,
            reason,
        } => operator_lifecycle::request_changes(db, *proposal_id, reason),
        Roles => {
            let mut roles = json!([SUPERVISOR, WORKER]);
            if offline_provider {
                roles[0]["runner"] = crate::provider_catalog::offline_runner(Actor::Supervisor);
                roles[1]["runner"] = crate::provider_catalog::offline_runner(Actor::Worker);
            }
            let mut description = json!({"roles":roles});
            if offline_provider {
                description["native_assignment_routing"] = json!({
                    "providers": ["codex", "antigravity", "claude", "omp"],
                    "selection": "task.assign.provider",
                    "launch": "provider requires a configured runtime and Operator admission",
                });
            }
            Ok(description)
        }
        Providers => Ok(crate::provider_catalog::discover()),
        PlanOmp {
            grant_id,
            cli_version,
            operations,
        } => plan_omp(db, *grant_id, cli_version, operations),
        PlanProvider {
            provider,
            grant_id,
            cli_version,
            operations,
        } => match provider {
            crate::protocol::ProviderId::Omp => plan_omp(db, *grant_id, cli_version, operations),
            _ => reject(
                "PROVIDER_UNVERIFIED",
                "this provider needs an isolated scoped MCP handshake",
            ),
        },
        StartProvider { provider, grant_id } | StartTrustedNative { provider, grant_id } => {
            require(
                offline_provider,
                "PROVIDER_DISABLED",
                "the daemon has no offline provider launcher",
            )?;
            let trusted = matches!(command, StartTrustedNative { .. });
            require(
                !trusted || engine.trusted_codex,
                "PROVIDER_DISABLED",
                "Trusted Native Codex is not configured",
            )?;
            require(
                trusted || *provider != ProviderId::Codex || !engine.trusted_codex,
                "PROVIDER_DISABLED",
                "use explicit Trusted Native start for this Codex configuration",
            )?;
            if let Some(blocker) = engine.omp_budget_exhausted_blocker(provider.name()) {
                return blocker.reject();
            }
            crate::provider_run_store::request(
                db,
                *provider,
                *grant_id,
                engine.read_only_omp_rehearsal,
                trusted,
            )
        }
        LaunchWorker {
            provider,
            mode,
            attempt_id,
            task_rev,
            resource_id,
        } => {
            if let Some(blocker) = engine.provider_runtime_blocker(provider.name(), Some(mode)) {
                return blocker.reject();
            }
            if let Some(blocker) = engine.omp_budget_exhausted_blocker(provider.name()) {
                return blocker.reject();
            }
            crate::provider_run_store::request_worker(
                db,
                *provider,
                *attempt_id,
                *task_rev,
                resource_id.as_deref(),
                *provider == ProviderId::Codex && engine.trusted_codex,
            )
        }
        ProviderRun { run_id } => crate::provider_run_store::inspect(db, *run_id),
        StopProvider { run_id } => crate::provider_run_store::request_stop(db, *run_id),
        CreateTask {
            brief,
            criterion,
            profile_id,
        }
        | OperatorCreateTask {
            brief,
            criterion,
            profile_id,
        } => {
            if let Some(pid) = profile_id {
                crate::profiles::require_worker_for_objective(db, pid)?;
            }
            let id = create_task(db, brief, criterion)?;
            if let Some(pid) = profile_id {
                db.execute(
                    "UPDATE task SET profile_id=?2 WHERE id=?1",
                    params![id, pid],
                )?;
            }
            Ok(json!({"task_id":id,"task_rev":1,"state":"ready"}))
        }
        FollowUp {
            source_attempt_id,
            source_report_id,
            brief,
            criterion,
            reason,
        } => {
            validate_text(reason)?;
            let eligible: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM delegation d JOIN attempt a ON a.id=d.attempt_id
                 JOIN task t ON t.id=a.task_id LEFT JOIN task_follow_up f ON f.task_id=t.id
                 WHERE d.attempt_id=?1 AND d.final_report_id=?2 AND d.supervisor_objective_id=1
                   AND t.objective_id=1 AND a.task_rev=t.revision AND f.task_id IS NULL)",
                params![source_attempt_id, source_report_id],
                |r| r.get(0),
            )?;
            require(
                eligible,
                "CONFLICT",
                "follow-up requires the exact final report of an original task",
            )?;
            let already_followed: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_follow_up WHERE source_report_id=?1)",
                [source_report_id],
                |r| r.get(0),
            )?;
            require(
                !already_followed,
                "CONFLICT",
                "this report already has a follow-up task",
            )?;
            let verification_pending = crate::verification::has_pending_for_report(
                db,
                *source_attempt_id,
                *source_report_id,
            )?;
            require(
                !verification_pending,
                "CONFLICT",
                "independent verification is still pending for this candidate; wait for settlement before creating a follow-up",
            )?;
            let id = create_task(db, brief, criterion)?;
            db.execute(
                "INSERT INTO task_follow_up VALUES (?1,?2,?3)",
                params![id, source_report_id, reason],
            )?;
            event(db, "task.follow_up_created", id)?;
            Ok(
                json!({"task_id":id,"task_rev":1,"state":"ready","source_report_id":source_report_id}),
            )
        }
        ReviseTask {
            task_id,
            expected_rev,
            brief,
            criterion,
        } => crate::scheduler::revise_task(db, *task_id, *expected_rev, brief, criterion),
        AddDependency {
            task_id,
            depends_on_task_id,
            required_rev,
            kind,
        } => crate::scheduler::add_dependency(
            db,
            *task_id,
            *depends_on_task_id,
            *required_rev,
            *kind,
        ),
        FanOut { name, tasks } => crate::scheduler::fan_out(db, name, tasks),
        GroupStatus { group_id } => crate::scheduler::group_status(db, *group_id),
        RaceCreate(spec) => {
            require(
                matches!(actor, Actor::Supervisor | Actor::Operator),
                "DENIED",
                "race.create requires Supervisor or Operator",
            )?;
            crate::race::create(engine, db, spec)
        }
        RaceStatus { group_id } => crate::race::status(db, *group_id),
        RaceResolve(spec) => {
            require(
                matches!(actor, Actor::Supervisor | Actor::Operator),
                "DENIED",
                "race.resolve requires Supervisor or Operator",
            )?;
            crate::race::resolve(db, actor, spec)
        }
        Assign {
            task_id,
            task_rev,
            role,
            provider,
            work_scope,
            profile_id,
        } => {
            let id = crate::scheduler::admit_assignment(
                db,
                crate::scheduler::AssignmentSpec {
                    supervisor_grant_id: principal.grant_id,
                    task_id: *task_id,
                    task_rev: *task_rev,
                    role,
                    provider: *provider,
                    work_scope: work_scope.as_ref(),
                    profile_id: profile_id.as_deref(),
                    offline_provider,
                },
            )?;
            Ok(json!({"attempt_id":id,"state":"queued"}))
        }
        BeginHandoff {
            task_id,
            task_rev,
            role,
            provider,
            work_scope,
            timeout_ms,
        } => crate::scheduler::begin_handoff(
            db,
            crate::scheduler::AssignmentSpec {
                supervisor_grant_id: principal.grant_id,
                task_id: *task_id,
                task_rev: *task_rev,
                role,
                provider: *provider,
                work_scope: work_scope.as_ref(),
                profile_id: None,
                offline_provider,
            },
            *timeout_ms,
        ),
        PollHandoff { wait_id } => crate::scheduler::poll_handoff(db, *wait_id),
        CancelAttempt {
            attempt_id,
            expected_state,
            reason,
        } => crate::scheduler::cancel_attempt(db, *attempt_id, expected_state.as_deref(), reason),
        ConfigureScheduler {
            worker_capacity,
            max_fan_out,
        } => crate::scheduler::configure(db, *worker_capacity, *max_fan_out),
        PauseScheduler { reason } => crate::scheduler::pause(db, reason.as_deref()),
        ResumeScheduler => crate::scheduler::resume(db),
        SchedulerStatus => crate::scheduler::status(db),
        SchedulerExplain {
            task_id,
            attempt_id,
        } => {
            let history = History::load(db)?;
            let evidence = engine.admission_evidence(db, &history, attempt_id.is_some())?;
            Ok(serde_json::to_value(SchedulerExplanation {
                history: &history.id,
                task_id: *task_id,
                attempt_id: *attempt_id,
                admission: engine.explain_admission(db, &evidence, *task_id, *attempt_id)?,
            })?)
        }
        SupervisorContinue {
            continuation_id,
            provider,
        } => {
            if let Some(blocker) = engine.provider_runtime_blocker(provider.name(), None) {
                return blocker.reject();
            }
            if let Some(blocker) = engine.omp_budget_exhausted_blocker(provider.name()) {
                return blocker.reject();
            }
            crate::supervisor_continuation::claim(db, *continuation_id, *provider)
        }
        SupervisorContinuationAck {
            continuation_id,
            through_event_seq,
        } => {
            let Some(grant) = principal.grant_id else {
                return reject("DENIED", "a scoped Supervisor grant is required");
            };
            crate::supervisor_continuation::ack(db, *continuation_id, *through_event_seq, grant)
        }
        InterventionAsk {
            attempt_id,
            question,
            choices,
        } => {
            let reply = crate::intervention::ask(
                db,
                principal.grant_id.expect("scoped grant checked"),
                *attempt_id,
                question,
                choices,
            )?;
            if let Some(id) = attempt_id {
                crate::liveness::mark_blocked(
                    db,
                    *id,
                    "intervention_ask",
                    crate::liveness::now_secs(),
                )?;
            }
            Ok(reply)
        }
        InterventionAnswer {
            intervention_id,
            choice_id,
        } => crate::intervention::answer(db, *intervention_id, choice_id),
        InterventionList { after_id, limit } => {
            crate::intervention::list(db, after_id.unwrap_or(0), limit.unwrap_or(20))
        }
        SupervisorBriefing => crate::scheduler::supervisor_briefing(
            db,
            actor == Actor::Operator || principal.grant_id.is_some(),
        ),
        SupervisorContinuationList { after_id, limit } => {
            crate::supervisor_continuation::list(db, after_id.unwrap_or(0), limit.unwrap_or(20))
        }
        ProfileList => crate::profiles::list(db),
        ProfileUpsert(spec) => crate::profiles::upsert(db, spec),
        ObjectiveProfiles {
            supervisor_profile_id,
            default_worker_profile_id,
            allow_external_scoped,
            authorize_writable_workers,
        } => {
            objective(db)?;
            if let Some(sup_id) = supervisor_profile_id {
                if *allow_external_scoped {
                    crate::profiles::require_external_scoped(db, sup_id, "supervisor")?;
                } else {
                    crate::profiles::require_admitted(db, sup_id, "supervisor")?;
                }
            }
            if let Some(wrk_id) = default_worker_profile_id {
                if *authorize_writable_workers {
                    let is_managed_writer: bool = db
                        .query_row(
                            "SELECT role='worker' AND provider IN ('omp','codex','antigravity') AND work_scope='worktree' AND enabled=1 FROM agent_profile WHERE id=?1",
                            [wrk_id],
                            |r| r.get(0),
                        )
                        .optional()?
                        .unwrap_or(false);
                    if !is_managed_writer {
                        crate::profiles::require_admitted(db, wrk_id, "worker")?;
                    }
                } else {
                    crate::profiles::require_admitted(db, wrk_id, "worker")?;
                }
            }
            db.execute(
                "INSERT INTO objective_profile(objective_id,supervisor_profile_id,default_worker_profile_id,writable_authorized)
                 VALUES (1,?1,?2,?3)
                 ON CONFLICT(objective_id) DO UPDATE SET
                    supervisor_profile_id=COALESCE(excluded.supervisor_profile_id,objective_profile.supervisor_profile_id),
                    default_worker_profile_id=COALESCE(excluded.default_worker_profile_id,objective_profile.default_worker_profile_id),
                    writable_authorized=CASE WHEN excluded.writable_authorized=1 THEN 1 ELSE objective_profile.writable_authorized END",
                params![supervisor_profile_id, default_worker_profile_id, i64::from(*authorize_writable_workers)],
            )?;
            event(db, "objective.profiles_updated", 1)?;
            let (sup, wrk, auth): (Option<String>, Option<String>, i64) = db.query_row(
                "SELECT supervisor_profile_id, default_worker_profile_id, writable_authorized
                 FROM objective_profile WHERE objective_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            Ok(json!({
                "objective_id": 1,
                "supervisor_profile_id": sup,
                "default_worker_profile_id": wrk,
                "writable_authorized": auth != 0,
            }))
        }
        AttachExternalSupervisor {
            profile_id,
            cli_version,
            session_id,
            replace,
        } => {
            objective(db)?;
            validate_text(cli_version)?;
            validate_text(session_id)?;
            require(
                !cli_version.trim().is_empty()
                    && cli_version.len() <= 64
                    && !session_id.trim().is_empty()
                    && session_id.len() <= 128
                    && session_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b)),
                "INVALID_REQUEST",
                "invalid cli_version or session_id for external supervisor",
            )?;
            let (provider, model, reasoning_effort) =
                crate::profiles::require_external_scoped(db, profile_id, "supervisor")?;
            let existing: Option<i64> = db
                .query_row(
                    "SELECT id FROM agent_grant WHERE role='supervisor' AND revoked=0 ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if existing.is_some() && !*replace {
                return reject(
                    "CONFLICT",
                    "an active supervisor grant already exists; pass replace=true to replace it",
                );
            }
            if *replace && let Some(id) = existing {
                db.execute(
                    "UPDATE agent_grant SET revoked=1 WHERE id=?1
                     AND NOT EXISTS(SELECT 1 FROM provider_run WHERE grant_id=?1)
                     AND NOT EXISTS(SELECT 1 FROM provider_session s WHERE s.grant_id=?1
                        AND NOT EXISTS(SELECT 1 FROM agent_profile p WHERE p.id=s.profile_revision
                          AND p.provider=s.provider AND p.role='supervisor' AND p.lifecycle_mode='external_scoped'))",
                    [id],
                )?;
            }
            crate::supervisor_continuation::require_vacant(db)?;
            let grant_val = issue_grant(db, GrantScope::Supervisor)?;
            let grant_id = grant_val["grant_id"]
                .as_i64()
                .context("missing issued supervisor grant_id")?;
            db.execute(
                "INSERT INTO provider_session(grant_id,provider,profile_revision,cli_version,session_id)
                 VALUES (?1,?2,?3,?4,?5)",
                params![grant_id, provider, profile_id, cli_version, session_id],
            )?;
            db.execute(
                "INSERT INTO objective_profile(objective_id,supervisor_profile_id)
                 VALUES (1,?1)
                 ON CONFLICT(objective_id) DO UPDATE SET supervisor_profile_id=excluded.supervisor_profile_id",
                [profile_id],
            )?;
            event(db, "supervisor.external_attached", grant_id)?;
            Ok(json!({
                "grant_id": grant_id,
                "grant": grant_val["grant"],
                "profile_id": profile_id,
                "provider": provider,
                "model": model,
                "reasoning_effort": reasoning_effort,
                "cli_version": cli_version,
                "session_id": session_id,
                "managed_admission": false,
                "permitted_ops": [
                    "objective.get",
                    "role.discover",
                    "supervisor.briefing",
                    "intervention.ask",
                    "task.create",
                    "task.fan_out",
                    "task.depend",
                    "task.revise",
                    "task.assign",
                    "task.follow_up",
                    "group.status",
                    "inbox.list",
                    "result.get",
                    "delegation.get",
                    "git.delivery_status",
                    "objective.propose_completion"
                ],
            }))
        }
        DetachExternalSupervisor => {
            objective(db)?;
            let revoked = db.execute(
                "UPDATE agent_grant SET revoked=1 WHERE role='supervisor' AND revoked=0",
                [],
            )?;
            event(db, "supervisor.external_detached", revoked as i64)?;
            Ok(json!({"detached": revoked > 0, "revoked_grants": revoked}))
        }
        GitWorktreePrepare { .. }
        | GitWorktreeVerify { .. }
        | GitWorktreeCleanup { .. }
        | GitCandidateCommit { .. }
        | GitDeliveryCombine { .. }
        | GitDeliveryApply { .. } => unreachable!("durable operation at ingress"),
        GitDeliveryPreview {
            attempt_id,
            report_id,
            target_ref,
            base_oid,
            candidate_oid,
            expected_old_oid,
        } => crate::git_delivery::delivery_preview(
            db,
            state_root,
            *attempt_id,
            *report_id,
            target_ref,
            base_oid,
            candidate_oid,
            expected_old_oid.as_deref(),
        ),
        GitOperationReconcile { .. } => unreachable!("reconciliation handled at ingress"),
        RecoveryAttemptGet { attempt_id } => Ok(serde_json::to_value(
            crate::recovery::held_attempt(db, *attempt_id)?,
        )?),
        OperationStatus { operation_id } => crate::git_operations::status(db, operation_id),
        GitOperationInspect { operation_id } => crate::git_operations::inspect(db, operation_id),
        GitOperationAbandon {
            operation_id,
            reason,
        } => crate::git_operations::abandon(db, operation_id, reason),
        GitDeliveryReconcile {
            delivery_id,
            action,
        } => {
            let res = crate::git_delivery::delivery_reconcile(db, *delivery_id, action)?;
            event(db, "git.delivery_reconciled", *delivery_id)?;
            Ok(res)
        }
        GitDeliveryStatus {
            delivery_id,
            attempt_id,
        } => crate::git_delivery::delivery_status(db, *delivery_id, *attempt_id),
        Assignment { attempt_id } => Ok(serde_json::to_value(visible_assignment(
            db,
            actor,
            *attempt_id,
        )?)?),
        Inbox { after_seq, limit } => {
            validate_page(*after_seq, *limit)?;
            // Only a resolved Worker grant has an attempt. A trusted legacy
            // Worker can still read ordinary mail but cannot match a reply.
            let mut query = db.prepare(
                "SELECT id,attempt_id,kind,body,ack FROM inbox
                WHERE recipient=?1 AND id>?2 AND (?4 IS NULL OR attempt_id=?4)
                  AND (kind<>'intervention.answered' OR attempt_id=?4)
                ORDER BY id LIMIT ?3",
            )?;
            let items = query.query_map(params![actor.name(),after_seq,limit,principal.attempt], |r|
                Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,bool>(4)?)))?
                .map(|row| -> Result<Value> {
                    let (id,attempt,kind,body,ack) = row?;
                    Ok(json!({"message_id":id,"attempt_id":attempt,"kind":kind,"body":serde_json::from_str::<Value>(&body)?,"acknowledged":ack}))
                }).collect::<Result<Vec<_>>>()?;
            let cursor = items
                .last()
                .and_then(|item| item["message_id"].as_i64())
                .unwrap_or(*after_seq);
            Ok(json!({"items":items,"next_after_seq":cursor}))
        }
        Ack { message_id } => {
            let updated = db.execute(
                "UPDATE inbox SET ack=1 WHERE id=?1 AND recipient=?2 AND ack=0
                    AND (kind<>'intervention.answered' OR attempt_id=?3)",
                params![message_id, actor.name(), principal.attempt],
            )?;
            if updated == 1 {
                event(db, "message.acknowledged", *message_id)?;
            } else {
                let exists: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM inbox WHERE id=?1 AND recipient=?2
                        AND (kind<>'intervention.answered' OR attempt_id=?3))",
                    params![message_id, actor.name(), principal.attempt],
                    |r| r.get(0),
                )?;
                require(exists, "NOT_FOUND", "message is outside this inbox")?;
            }
            Ok(json!({"message_id":message_id,"acknowledged":true}))
        }
        Message { attempt_id, text } => {
            validate_text(text)?;
            let item = visible_assignment(db, actor, *attempt_id)?;
            require(
                item.state == "active",
                "STALE_ATTEMPT",
                "follow-up requires an active assignment",
            )?;
            let recipient = actor.peer().expect("message requires agent channel");
            let id = mail(db, *attempt_id, recipient, "message", json!({"text":text}))?;
            event(db, "message.sent", id)?;
            Ok(json!({"message_id":id}))
        }
        CandidateInspect {
            attempt_id,
            path,
            cursor,
        } => {
            let grant = principal
                .grant_id
                .ok_or(Rejected("DENIED", "reviewer grant required"))?;
            crate::verification::check_review(db, engine.state_root(), *attempt_id, Some(grant))?;
            let candidate = crate::verification::review_candidate(db, *attempt_id)?
                .context("review assignment")?;
            crate::git_delivery::inspect_candidate(
                db,
                &candidate,
                *attempt_id,
                grant,
                path.as_deref(),
                cursor.as_deref(),
            )
        }
        Report {
            attempt_id,
            task_id,
            task_rev,
            kind,
            summary,
            review_verdict,
            output,
        } => {
            validate_text(summary)?;
            let item = visible_assignment(db, actor, *attempt_id)?;
            require(
                item.state == "active" && item.task_id == *task_id && item.task_rev == *task_rev,
                "STALE_ATTEMPT",
                "attempt must be active and match task identity and revision",
            )?;
            require(
                review_verdict.is_some()
                    == (item.candidate.is_some() && *kind == ReportKind::Final),
                "INVALID_REQUEST",
                "review_verdict is required only for final candidate review",
            )?;
            let expected_contract = item
                .worker_role
                .as_ref()
                .and_then(|role| role.output_contract);
            let validated_output = if let Some(contract) = expected_contract {
                if *kind == ReportKind::Final {
                    let raw_output = output.as_ref().ok_or(Rejected(
                        "MISSING_OUTPUT_CONTRACT",
                        "final report for this role requires a structured 'output' object",
                    ))?;
                    Some(caor_protocol::output_contracts::validate_role_output(
                        contract,
                        raw_output,
                        review_verdict
                            .as_ref()
                            .and_then(|v| serde_json::to_value(v).ok())
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .as_deref(),
                    )?)
                } else if let Some(raw_output) = output.as_ref() {
                    Some(caor_protocol::output_contracts::validate_role_output(
                        contract, raw_output, None,
                    )?)
                } else {
                    None
                }
            } else {
                None
            };
            if item.candidate.is_some() {
                let grant = principal
                    .grant_id
                    .ok_or(Rejected("DENIED", "reviewer grant required"))?;
                crate::verification::check_review(
                    db,
                    engine.state_root(),
                    *attempt_id,
                    Some(grant),
                )?;
            }
            db.execute(
                "INSERT INTO report(attempt_id,kind,summary) VALUES (?1,?2,?3)",
                params![attempt_id, kind.name(), summary],
            )?;
            let report = db.last_insert_rowid();
            if let Some(validated) = validated_output {
                db.execute(
                    "INSERT INTO report_structured_output(report_id,contract,status,payload)
                     VALUES (?1,?2,?3,?4)",
                    params![
                        report,
                        validated.contract.as_str(),
                        validated.status.as_str(),
                        validated.payload_json,
                    ],
                )?;
                if let Some(cand) = &item.candidate
                    && validated.contract
                        == caor_protocol::output_contracts::OutputContractKind::Reviewer
                    && let Ok(parsed) = serde_json::from_str::<
                        caor_protocol::output_contracts::RoleOutput,
                    >(&validated.payload_json)
                    && let caor_protocol::output_contracts::RoleSpecificOutput::Reviewer {
                        findings,
                        ..
                    } = parsed.result
                {
                    let author = format!("reviewer-attempt-{attempt_id}");
                    if let Err(err) = crate::findings::ingest_from_reviewer_report(
                        db,
                        &crate::findings::ReviewerIngestTarget {
                            report_id: report,
                            task_id: cand.task_id,
                            attempt_id: cand.attempt_id,
                            task_rev: cand.task_rev,
                            candidate_oid: &cand.candidate_oid,
                            author_id: &author,
                        },
                        &findings,
                    ) {
                        tracing::warn!(
                            report_id = report,
                            error = %err,
                            "failed to ingest structured findings from reviewer report"
                        );
                    }
                }
            }
            if let Some(verdict) = review_verdict {
                db.execute("INSERT INTO automation_review_verdict(report_id,reviewer_attempt,verdict) VALUES(?1,?2,?3)",
                    params![report,attempt_id,json!(verdict).as_str()])?;
            }
            if *kind == ReportKind::Final {
                db.execute(
                    "UPDATE attempt SET state='reported' WHERE id=?1",
                    [attempt_id],
                )?;
                db.execute("UPDATE task SET state='reported' WHERE id=?1", [task_id])?;
                db.execute(
                    "INSERT INTO report_candidate
                     SELECT ?1,m.owner_attempt_id,m.owner_generation,w.id,w.candidate_oid
                     FROM git_worktree w JOIN managed_worktree m ON m.worktree_id=w.id
                     JOIN history h ON h.generation=m.owner_generation AND h.mode='active'
                     JOIN attempt a ON a.id=m.owner_attempt_id
                     WHERE m.owner_attempt_id=?2 AND m.phase='usable'
                       AND (w.worktree_path=a.worktree_path OR
                           (a.worktree_path IS NULL AND
                            (SELECT count(*) FROM git_worktree WHERE attempt_id=?2)=1))",
                    params![report, attempt_id],
                )?;
                if let Some(commit_oid) = db
                    .query_row(
                        "SELECT commit_oid FROM report_candidate WHERE report_id=?1 AND commit_oid IS NOT NULL",
                        [report],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                {
                    crate::verification::automatic::check_head_moved(db, *attempt_id, &commit_oid)?;
                }
                if let Some(config) = &engine.automatic_verification {
                    crate::verification::automatic::enqueue(db, report, config)?;
                }
                let updated = db.execute("UPDATE delegation SET final_report_id=?2 WHERE attempt_id=?1 AND final_report_id IS NULL",
                    params![attempt_id,report])?;
                if updated != 1 {
                    bail!("missing or finalized delegation for active attempt");
                }
                crate::scheduler::settle_wait_on_report(db, *attempt_id)?;
            }
            mail(
                db,
                *attempt_id,
                Actor::Supervisor,
                "report",
                json!({"report_id":report,"kind":kind}),
            )?;
            let seq = history::event_seq(db, "report.submitted", report)?;
            if *kind == ReportKind::Final && item.scope_kind == "read_only" {
                let is_auto: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM automation_task_revision WHERE task_id=?1 AND task_rev=?2)",
                    params![task_id, task_rev],
                    |r| r.get(0),
                )?;
                if is_auto {
                    crate::supervisor_continuation::record_wake(
                        db,
                        crate::supervisor_continuation::WakeSource {
                            event_seq: seq,
                            event: crate::supervisor_continuation::WakeEvent::ReportSubmitted(
                                crate::supervisor_continuation::ReportSource {
                                    report_id: report,
                                    attempt_id: *attempt_id,
                                    task_id: *task_id,
                                    task_rev: *task_rev,
                                    candidate_oid: None,
                                },
                            ),
                        },
                    )?;
                }
            }
            let mut result = json!({"report_id":report,"kind":kind,
                "state":if *kind == ReportKind::Final {"reported"} else {"active"}});
            if let Some(verdict) = review_verdict {
                result["review_verdict"] = json!(verdict);
                result["candidate"] = json!(item.candidate);
            }
            Ok(result)
        }
        InspectResult { attempt_id } => {
            let item = visible_assignment(db, actor, *attempt_id)?;
            let mut query = db.prepare(
                "SELECT r.id,r.kind,r.summary
                FROM report r
                WHERE r.attempt_id=?1 ORDER BY (r.kind='final') DESC,r.id DESC LIMIT 20",
            )?;
            let mut rows = query.query([attempt_id])?;
            let mut reports = Vec::new();
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let kind: String = row.get(1)?;
                let disposition = report_disposition(db, id)?;
                let structured: Option<String> = db
                    .query_row(
                        "SELECT payload FROM report_structured_output WHERE report_id=?1",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let mut entry = json!({
                    "report_id":id, "kind":kind, "summary":row.get::<_,String>(2)?,
                    "accepted":disposition == Some("accepted"),
                    "disposition":if kind == "final" { Some(disposition.unwrap_or("pending")) } else { disposition },
                });
                if let Some(payload) = structured
                    && let Ok(parsed) = serde_json::from_str::<Value>(&payload)
                {
                    entry["output"] = parsed;
                }
                reports.push(entry);
            }
            if let Some(candidate) = item.candidate {
                let vote:Option<(i64,String)>=db.query_row("SELECT report_id,verdict FROM automation_review_verdict WHERE reviewer_attempt=?1",[attempt_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((id, verdict)) = vote
                    && let Some(report) = reports.iter_mut().find(|r| r["report_id"] == id)
                {
                    report["review_verdict"] = json!(verdict);
                    report["candidate"] = json!(candidate);
                }
            }
            let final_report_id = reports
                .iter()
                .find(|r| r["kind"] == "final")
                .and_then(|r| r["report_id"].as_i64());
            let verification =
                crate::verification::status_for_attempt(db, *attempt_id, final_report_id)?;
            Ok(
                json!({"attempt_id":attempt_id,"state":item.state,"reports":reports,"verification":verification}),
            )
        }
        Delegation { attempt_id } => {
            let item = visible_assignment(db, actor, *attempt_id)?;
            let (objective_id, final_report_id): (i64, Option<i64>) = db.query_row(
                "SELECT supervisor_objective_id, final_report_id FROM delegation WHERE attempt_id=?1",
                [attempt_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let verification =
                crate::verification::status_for_attempt(db, *attempt_id, final_report_id)?;
            Ok(
                json!({"objective_id":objective_id,"supervisor":"supervisor",
                "task_id":item.task_id,"task_rev":item.task_rev,"attempt_id":attempt_id,
                "state":item.state,"final_report_id":final_report_id,"follow_up":item.follow_up,
                "verification":verification}),
            )
        }
        Accept {
            attempt_id,
            report_id,
            candidate_oid,
        } => {
            let item = assignment(db, *attempt_id)?;
            let matches: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM report WHERE id=?1 AND attempt_id=?2 AND kind='final')",
                params![report_id,attempt_id], |r| r.get(0))?;
            require(
                item.state == "reported" && matches,
                "CONFLICT",
                "acceptance requires the exact final report",
            )?;
            require(
                db.query_row(
                    "SELECT revision=?2 FROM task WHERE id=?1",
                    params![item.task_id, item.task_rev],
                    |r| r.get(0),
                )?,
                "CONFLICT",
                "review requires the current task revision",
            )?;
            require(
                report_disposition(db, *report_id)? != Some("rejected"),
                "CONFLICT",
                "report was already rejected",
            )?;
            let evidence =
                crate::verification::for_review(db, state_root, *attempt_id, *report_id)?;
            let reported: Option<Option<String>> = db
                .query_row(
                    "SELECT commit_oid FROM report_candidate WHERE report_id=?1",
                    [report_id],
                    |r| r.get(0),
                )
                .optional()?;
            require(
                reported != Some(None),
                "VERIFICATION_FAILED",
                "managed final report was submitted without an authored candidate",
            )?;
            require(
                candidate_oid
                    .iter()
                    .chain(reported.iter().flatten())
                    .all(|expected| evidence.as_ref().is_some_and(|(_, oid)| oid == expected)),
                "STALE_CANDIDATE_OID",
                "review and final report must refer to the verified candidate",
            )?;
            let previous: Option<String> = db.query_row(
                "SELECT s.commit_oid FROM review_verification r JOIN verification_seal s USING(operation_id)
                 WHERE r.report_id=?1", [report_id], |r| r.get(0),
            ).optional()?;
            require(
                previous
                    .as_ref()
                    .is_none_or(|oid| evidence.as_ref().is_some_and(|(_, actual)| oid == actual)),
                "STALE_CANDIDATE_OID",
                "review was already bound to another candidate",
            )?;
            let fresh = db.execute("INSERT OR IGNORE INTO review VALUES (?1)", [report_id])? == 1;
            if let Some((operation, _)) = &evidence {
                db.execute(
                    "INSERT OR IGNORE INTO review_verification VALUES (?1,?2,?3)",
                    params![report_id, attempt_id, operation],
                )?;
            }
            if fresh {
                db.execute(
                    "UPDATE task SET state='accepted' WHERE id=?1",
                    [item.task_id],
                )?;
                event(db, "review.accepted", *report_id)?;
            }
            let evidence: Option<(String, String)> = db
                .query_row(
                    "SELECT s.operation_id,s.commit_oid FROM review_verification r
                 JOIN verification_seal s USING(operation_id) WHERE r.report_id=?1",
                    [report_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(match evidence {
                Some((operation, oid)) => json!({"report_id":report_id,"accepted":true,
                    "verification_operation_id":operation,"candidate_oid":oid}),
                None => json!({"report_id":report_id,"accepted":true}),
            })
        }
        RejectReview {
            task_id,
            task_rev,
            attempt_id,
            report_id,
            reason,
        } => reject_report(db, *task_id, *task_rev, *attempt_id, *report_id, reason),
        ReviewQueue { cursor, limit } => review_queue(db, cursor.as_ref(), *limit),
        Snapshot => {
            let mut view = snapshot(db)?;
            view["automation"] = crate::automation::projection(engine, db, &History::load(db)?)?;
            Ok(view)
        }
        Describe | ReceiptGet { .. } | Events { .. } | StorageStatus => {
            unreachable!("control operations handled at ingress")
        }
        IssueGrant { scope } => {
            if matches!(scope, GrantScope::Supervisor) {
                require(
                    crate::recovery::supervisor_hold(db)?.is_none(),
                    "CONFLICT",
                    "a Supervisor grant or run is still held",
                )?;
            }
            issue_grant(db, *scope)
        }
        ObserveSession {
            grant_id,
            cli_version,
            session_id,
        } => {
            let owned: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_run WHERE grant_id=?1)",
                [grant_id],
                |row| row.get(0),
            )?;
            require(
                !owned,
                "DENIED",
                "the launcher observes sessions for its own provider runs",
            )?;
            record_session(db, *grant_id, cli_version, session_id)
        }
        RevokeGrant { grant_id } => {
            if db.execute(
                "UPDATE agent_grant SET revoked=1 WHERE id=?1 AND revoked=0",
                [grant_id],
            )? == 1
            {
                event(db, "grant.revoked", *grant_id)?;
            } else {
                let exists = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_grant WHERE id=?1)",
                    [grant_id],
                    |r| r.get(0),
                )?;
                require(exists, "NOT_FOUND", "unknown grant")?;
            }
            Ok(json!({"grant_id":grant_id,"revoked":true}))
        }
        ReconcileObservation { attempt_id } => {
            require_uncertain(db, *attempt_id)?;
            require(
                reconcile_evidence(provider, *attempt_id)? == ActivationEvidence::Present,
                "CONFLICT",
                "fake activation receipt is absent",
            )?;
            db.execute(
                "UPDATE effect SET state='observed' WHERE attempt_id=?1",
                [attempt_id],
            )?;
            record_activation(db, *attempt_id)?;
            Ok(json!({"attempt_id":attempt_id,"state":"active"}))
        }
        Abandon { attempt_id } => {
            require_uncertain(db, *attempt_id)?;
            require(
                reconcile_evidence(provider, *attempt_id)? == ActivationEvidence::Absent,
                "CONFLICT",
                "fake activation evidence exists; retain it",
            )?;
            db.execute(
                "UPDATE effect SET state='abandoned' WHERE attempt_id=?1",
                [attempt_id],
            )?;
            let cancel_requested: bool = db.query_row(
                "SELECT cancel_requested FROM attempt WHERE id=?1",
                [attempt_id],
                |r| r.get(0),
            )?;
            let next_state = if cancel_requested {
                "cancelled"
            } else {
                "failed"
            };
            db.execute(
                "UPDATE attempt SET state=?2 WHERE id=?1",
                params![attempt_id, next_state],
            )?;
            db.execute(
                "UPDATE task SET state=?2 WHERE id=(SELECT task_id FROM attempt WHERE id=?1)",
                params![attempt_id, next_state],
            )?;
            crate::scheduler::cancel_waits_for_attempt(db, *attempt_id, "effect_abandoned")?;
            event(db, "effect.abandoned", *attempt_id)?;
            Ok(json!({"attempt_id":attempt_id,"state":next_state}))
        }
        Command::ActivityList {
            attempt_id,
            tier,
            limit,
        } => {
            require(
                actor == Actor::Operator || actor == Actor::Supervisor,
                "DENIED",
                "only Operator or Supervisor may inspect attempt activity",
            )?;
            crate::activity::list(db, *attempt_id, *tier, *limit)
        }
        Command::FindingCreate {
            task_id,
            attempt_id,
            task_rev,
            candidate_oid,
            file_path,
            line_start,
            line_end,
            severity,
            description,
            recommendation,
        } => {
            require(
                actor == Actor::Operator,
                "DENIED",
                "only Operator may create review findings directly",
            )?;
            let id = crate::findings::create(
                db,
                &crate::findings::CreateFindingInput {
                    task_id: *task_id,
                    attempt_id: *attempt_id,
                    task_rev: *task_rev,
                    candidate_oid,
                    file_path,
                    line_start: *line_start,
                    line_end: *line_end,
                    anchor_context_sha256: None,
                    severity: *severity,
                    description,
                    recommendation: recommendation.as_deref(),
                    author_kind: crate::protocol::FindingAuthorKind::Operator,
                    author_id: "operator",
                    source_report_id: None,
                },
            )?;
            event(db, "finding.created", id)?;
            Ok(json!({"finding_id": id, "status": "open"}))
        }
        Command::FindingList {
            task_id,
            attempt_id,
            status,
        } => {
            require(
                actor == Actor::Operator || actor == Actor::Supervisor,
                "DENIED",
                "only Operator or Supervisor may list review findings",
            )?;
            crate::findings::list(db, *task_id, *attempt_id, *status)
        }
        Command::FindingResolve {
            finding_id,
            status,
            resolution_note,
        } => {
            require(
                actor == Actor::Operator,
                "DENIED",
                "only Operator may resolve review findings",
            )?;
            let out = crate::findings::resolve(
                db,
                *finding_id,
                *status,
                resolution_note.as_deref(),
                "operator",
            )?;
            event(db, "finding.resolved", *finding_id)?;
            Ok(out)
        }
        Command::FindingSendToAgent {
            attempt_id,
            finding_ids,
        } => {
            require(
                actor == Actor::Operator,
                "DENIED",
                "only Operator may dispatch findings to an agent",
            )?;
            let out = crate::findings::send_to_agent(db, *attempt_id, finding_ids, "operator")?;
            event(db, "finding.dispatched", *attempt_id)?;
            Ok(out)
        }
    }
}

fn propose_completion(db: &Connection, summary: &str, report_ids: &[i64]) -> Result<Value> {
    objective(db)?;
    validate_text(summary)?;
    let provided: BTreeSet<_> = report_ids.iter().copied().collect();
    require(
        !provided.is_empty() && provided.len() == report_ids.len() && provided.len() <= 20,
        "INVALID_REQUEST",
        "supply 1–20 distinct final report IDs",
    )?;
    require(
        operator_lifecycle::reports_are_current(db, &provided)?,
        "CONFLICT",
        "the draft must cite the current final report for every task, including corrections",
    )?;
    crate::automation::check_proposal_gate(db, &provided)?;
    db.execute(
        "INSERT INTO completion_proposal(objective_id,summary) VALUES (1,?1)",
        [summary],
    )?;
    let id = db.last_insert_rowid();
    for report in report_ids {
        db.execute(
            "INSERT INTO completion_evidence VALUES (?1,?2)",
            params![id, report],
        )?;
    }
    event(db, "objective.completion_proposed", id)?;
    crate::supervisor_continuation::supersede_stale(db)?;
    Ok(json!({"proposal_id":id,"report_ids":report_ids,"state":"proposed"}))
}

fn plan_omp(
    db: &Connection,
    grant_id: i64,
    cli_version: &str,
    operations: &[String],
) -> Result<Value> {
    require(
        crate::provider_catalog::valid_cli_version(cli_version),
        "INVALID_REQUEST",
        "expected a bounded OMP CLI version observation",
    )?;
    let grant: Option<String> = db
        .query_row(
            "SELECT g.role FROM agent_grant g LEFT JOIN attempt a ON a.id=g.attempt_id
         LEFT JOIN task t ON t.id=a.task_id WHERE g.id=?1 AND g.revoked=0 AND
            (g.role='supervisor' OR (a.state IN ('queued','active') AND a.task_rev=g.task_rev
              AND t.revision=g.task_rev AND t.objective_id=g.objective_id))",
            [grant_id],
            |row| row.get(0),
        )
        .optional()?;
    let actor = match grant.as_deref() {
        Some("supervisor") => Actor::Supervisor,
        Some("worker") => Actor::Worker,
        _ => return reject("GRANT_DENIED", "launch planning requires a current grant"),
    };
    use crate::provider_catalog::OmpInvocationRole;
    let invocation_role = match actor {
        Actor::Supervisor
            if crate::automation::supervisor_run_for_grant(db, Some(grant_id))?.is_some() =>
        {
            OmpInvocationRole::AutomaticSupervisor
        }
        Actor::Supervisor => OmpInvocationRole::Supervisor,
        Actor::Worker => OmpInvocationRole::Worker,
        Actor::Operator => unreachable!("grant must be for an agent role"),
    };
    let mut plan = crate::provider_catalog::omp_plan(invocation_role, operations).ok_or(
        Rejected("DENIED", "tool selection is outside the OMP role profile"),
    )?;
    // Historical planners read this field as the version to echo when binding.
    plan["expected_cli_version"] = json!(cli_version);
    Ok(plan)
}
