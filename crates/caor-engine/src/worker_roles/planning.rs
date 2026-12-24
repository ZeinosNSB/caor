use super::*;

#[derive(Debug)]
pub struct PlanItemRejection {
    pub key: String,
    pub task_id: Option<i64>,
    pub reason: Rejected,
}

impl std::fmt::Display for PlanItemRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.key, self.reason)
    }
}

impl std::error::Error for PlanItemRejection {}

fn item_error(key: &str, error: anyhow::Error) -> anyhow::Error {
    item_error_for_task(key, None, error)
}

fn item_error_for_task(key: &str, task_id: Option<i64>, error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<Rejected>() {
        Ok(reason) => PlanItemRejection {
            key: key.into(),
            task_id,
            reason,
        }
        .into(),
        Err(other) => other,
    }
}

struct PreparedRevision {
    task_id: i64,
    new_rev: i64,
    kind: ReviseKind,
    source_task_rev: i64,
    source_attempt_id: Option<i64>,
    source_report_id: Option<i64>,
    start_oid: Option<String>,
}

struct PreparedIntegrationFix {
    integration_id: i64,
    start_oid: String,
}

struct PreparedTask<'a> {
    spec: &'a PlanTask,
    role: RoleSnapshot,
    scope: RoleScope,
    profile: &'a Value,
    // Local dependency indices resolve to database task IDs after insertion.
    dependencies: Vec<ResolvedDependency>,
    candidate: Option<ResolvedDependency>,
    revision: Option<PreparedRevision>,
    integration_fix: Option<PreparedIntegrationFix>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ResolvedDependency {
    Local(usize),
    Existing(i64, i64),
}

fn prepare_task<'a>(
    db: &Connection,
    context: &'a PlanningContext,
    catalog: &BTreeMap<String, Preset>,
    keys: &BTreeMap<&str, usize>,
    spec: &'a PlanTask,
) -> Result<PreparedTask<'a>> {
    validate_text(&spec.brief)?;
    validate_text(&spec.criterion)?;
    let profile = context
        .profiles
        .iter()
        .find(|profile| profile["id"] == spec.worker_profile_id)
        .ok_or(Rejected(
            "PROFILE_NOT_APPROVED",
            "Worker profile is outside the pinned policy",
        ))?;
    let scope = spec.scope.normalized()?;
    let allowed = RoleScope::Worktree {
        paths: context.policy.write_scopes.clone(),
    };
    require(
        allowed.permits(&scope),
        "SCOPE_VIOLATION",
        "requested worktree paths are outside the pinned policy",
    )?;
    require(
        scope.is_read_only_like() || profile["work_scope"] == "worktree",
        "PROFILE_SCOPE_CONFLICT",
        "the Worker profile cannot write to a worktree",
    )?;
    let role = match &spec.role {
        RoleChoice::Preset { id, revision } => {
            let preset = catalog
                .get(id)
                .ok_or(Rejected("NOT_FOUND", "unknown Worker role preset"))?;
            require(
                preset.revision == *revision,
                "PRESET_REVISION_CONFLICT",
                "refresh the Worker role preset revision",
            )?;
            require(
                preset.enabled,
                "PRESET_DISABLED",
                "the Worker role preset is disabled",
            )?;
            require(
                preset.worker_profile_ids.is_empty()
                    || preset.worker_profile_ids.contains(&spec.worker_profile_id),
                "PROFILE_NOT_APPROVED",
                "the Worker role preset does not allow this profile",
            )?;
            require(
                preset.scope.permits(&scope),
                "SCOPE_VIOLATION",
                "requested worktree paths exceed the Worker role preset scope",
            )?;
            RoleSnapshot {
                name: preset.name.clone(),
                source: RoleSource::Preset {
                    id: id.clone(),
                    revision: *revision,
                },
                instructions: preset.instructions.clone(),
                output_contract: Some(preset.output_contract),
                capabilities: preset.capabilities.clone(),
            }
        }
        RoleChoice::Task { name, instructions } => {
            validate_text(name)?;
            validate_instructions(instructions)?;
            RoleSnapshot {
                name: name.clone(),
                source: RoleSource::Task,
                instructions: instructions.clone(),
                output_contract: None,
                capabilities: Vec::new(),
            }
        }
    };
    require(
        spec.dependencies.len() < MAX_PLAN_TASKS,
        "CAPACITY",
        "a task can have at most 19 dependencies",
    )?;
    let mut dependencies = BTreeSet::new();
    let mut candidate = None;
    for dependency in &spec.dependencies {
        let resolved = match dependency {
            PlanDependency::Key { key, .. } => ResolvedDependency::Local(
                *keys
                    .get(key.as_str())
                    .ok_or(Rejected("NOT_FOUND", "unknown dependency key in this plan"))?,
            ),
            PlanDependency::Task {
                task_id, task_rev, ..
            } => {
                let current: Option<i64> = db
                    .query_row(
                        "SELECT t.revision FROM task t JOIN automation_task_revision ar
                     ON ar.task_id=t.id AND ar.task_rev=t.revision
                     WHERE t.id=?1 AND t.objective_id=?2 AND ar.run_id=?3",
                        params![task_id, context.objective, context.id],
                        |row| row.get(0),
                    )
                    .optional()?;
                require(
                    current.is_some(),
                    "NOT_FOUND",
                    "dependency is outside this automatic Run",
                )?;
                require(
                    current == Some(*task_rev),
                    "REVISION_CONFLICT",
                    "refresh the dependency task revision",
                )?;
                ResolvedDependency::Existing(*task_id, *task_rev)
            }
        };
        let (PlanDependency::Key { kind, .. } | PlanDependency::Task { kind, .. }) = dependency;
        if matches!(kind, Some(PlanEdge::CandidateVerified)) {
            require(
                scope.is_read_only_like() && candidate.replace(resolved).is_none(),
                "INVALID_SCOPE",
                "a read-only reviewer or verifier may inspect one candidate",
            )?;
        }
        require(
            dependencies.insert(resolved),
            "INVALID_REQUEST",
            "duplicate dependency in plan task",
        )?;
    }
    Ok(PreparedTask {
        spec,
        role,
        scope,
        profile,
        dependencies: dependencies.into_iter().collect(),
        candidate,
        revision: None,
        integration_fix: None,
    })
}

fn verify_acyclic(tasks: &[PreparedTask<'_>]) -> Result<()> {
    fn visit(
        tasks: &[PreparedTask<'_>],
        stack: &mut [bool],
        visited: &mut [bool],
        index: usize,
    ) -> Result<()> {
        if visited[index] {
            return Ok(());
        }
        require(!stack[index], "CONFLICT", "dependency cycle detected")
            .map_err(|error| item_error(&tasks[index].spec.key, error))?;
        stack[index] = true;
        for dependency in &tasks[index].dependencies {
            if let ResolvedDependency::Local(next) = dependency {
                visit(tasks, stack, visited, *next)?;
            }
        }
        stack[index] = false;
        visited[index] = true;
        Ok(())
    }

    let mut visited = [false; MAX_PLAN_TASKS];
    let mut stack = [false; MAX_PLAN_TASKS];
    for index in 0..tasks.len() {
        visit(tasks, &mut stack, &mut visited, index)?;
    }
    Ok(())
}

/// Pure pre-insert static validation of the 7 plan safety invariants.
/// Returns `PLAN_INVALID` if any invariant is violated.
fn validate_plan_invariants(tasks: &[PreparedTask<'_>], policy: &AutomationPolicy) -> Result<()> {
    // 1. Refs resolve & no self-dependencies.
    let mut seen_keys = BTreeSet::new();
    for (idx, task) in tasks.iter().enumerate() {
        require(
            !task.spec.key.trim().is_empty() && seen_keys.insert(task.spec.key.as_str()),
            "PLAN_INVALID",
            "plan keys must be non-empty and unique",
        )?;
        for dep in &task.dependencies {
            if let ResolvedDependency::Local(target) = dep {
                require(
                    *target < tasks.len(),
                    "PLAN_INVALID",
                    "local dependency index out of bounds",
                )?;
                require(
                    *target != idx,
                    "PLAN_INVALID",
                    "task cannot depend on itself",
                )?;
            }
        }
        if let Some(ResolvedDependency::Local(target)) = task.candidate {
            require(
                target < tasks.len(),
                "PLAN_INVALID",
                "candidate dependency index out of bounds",
            )?;
            require(
                target != idx,
                "PLAN_INVALID",
                "task cannot review its own candidate",
            )?;
        }
    }

    // 2. Non-empty task contracts (brief & criterion).
    for task in tasks {
        require(
            !task.spec.brief.trim().is_empty() && !task.spec.criterion.trim().is_empty(),
            "PLAN_INVALID",
            "every plan task must specify a non-empty brief and criterion",
        )?;
    }

    // 3. Capacity / fan-out bounds.
    require(
        tasks.len() <= MAX_PLAN_TASKS,
        "PLAN_INVALID",
        "plan exceeds MAX_PLAN_TASKS capacity bound",
    )?;
    for task in tasks {
        require(
            task.dependencies.len() <= MAX_PLAN_TASKS,
            "PLAN_INVALID",
            "task dependency fan-in exceeds MAX_PLAN_TASKS",
        )?;
    }

    // 4. Scope normalization & no Git metadata targeting.
    for task in tasks {
        if let RoleScope::Worktree { paths } = &task.scope {
            require(
                !paths.is_empty() && paths.len() <= MAX_PATHS,
                "PLAN_INVALID",
                "worktree task scope must contain 1..=MAX_PATHS paths",
            )?;
            for path in paths {
                require(
                    !path.trim().is_empty()
                        && !path
                            .split('/')
                            .any(|part| part.eq_ignore_ascii_case(".git")),
                    "PLAN_INVALID",
                    "worktree scope path cannot be empty or target Git metadata",
                )?;
            }
        }
    }

    // 5. Bounded retries, reworks, and positive liveness bounds.
    require(
        policy.limits.no_progress_timeout_secs > 0
            && policy.limits.blocked_timeout_secs > 0
            && policy.limits.drive_deadline_secs > 0,
        "PLAN_INVALID",
        "liveness bounds (no_progress_timeout_secs, blocked_timeout_secs, drive_deadline_secs) must be positive",
    )?;

    // 6. Acyclic DAG (checked by `verify_acyclic` before this; keep local check pure).
    verify_acyclic(tasks)?;

    // 7. No conflicting revise + integration_fix on the same prepared task.
    for task in tasks {
        require(
            !(task.revision.is_some() && task.integration_fix.is_some()),
            "PLAN_INVALID",
            "a plan task cannot combine revise and integration_fix",
        )?;
    }

    Ok(())
}

fn prepare_revision(
    db: &Connection,
    context: &PlanningContext,
    scope: &RoleScope,
    revise: &PlanRevise,
) -> Result<PreparedRevision> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT t.revision,t.state FROM task t
             JOIN automation_task_revision ar ON ar.task_id=t.id AND ar.task_rev=t.revision
             WHERE t.id=?1 AND t.objective_id=?2 AND ar.run_id=?3",
            params![revise.task_id, context.objective, context.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((current_rev, current_state)) = row else {
        return reject("NOT_FOUND", "task to revise is outside this automatic Run");
    };
    require(
        current_rev == revise.expected_revision,
        "REVISION_CONFLICT",
        "refresh the task revision before revising",
    )?;
    let live: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempt WHERE task_id=?1 AND state IN ('queued','active','cancelling'))",
        [revise.task_id],
        |r| r.get(0),
    )?;
    require(
        !live
            && matches!(
                current_state.as_str(),
                "ready" | "reported" | "failed" | "cancelled"
            ),
        "CONFLICT",
        "cannot revise a task with an open or live attempt",
    )?;
    let is_integration_fix: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM automation_task_lineage
             WHERE task_id=?1 AND task_rev=?2 AND kind='integration_fix'
         )",
        params![revise.task_id, current_rev],
        |r| r.get(0),
    )?;
    require(
        !is_integration_fix,
        "INVALID_REQUEST",
        "integration_fix tasks cannot be revised directly; create a new integration_fix task from the failed integration",
    )?;
    let uncertain: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM attempt a
             WHERE a.task_id=?1 AND a.task_rev=?2 AND (
                 EXISTS(SELECT 1 FROM effect e WHERE e.attempt_id=a.id AND e.state IN ('pending','claimed','uncertain'))
                 OR EXISTS(
                     SELECT 1 FROM agent_grant g JOIN provider_run pr ON pr.grant_id=g.id
                     WHERE g.attempt_id=a.id AND pr.state IN ('requested','starting','ready','stopping','uncertain')
                 )
             )
         )",
        params![revise.task_id, current_rev],
        |r| r.get(0),
    )?;
    require(
        !uncertain,
        "EXECUTION_UNCERTAIN",
        "previous execution ownership is not cleanly stopped",
    )?;

    let latest_attempt: Option<(i64, String, Option<i64>)> = db
        .query_row(
            "SELECT a.id,a.state,d.final_report_id
             FROM attempt a
             LEFT JOIN delegation d ON d.attempt_id=a.id
             WHERE a.task_id=?1 AND a.task_rev=?2
             ORDER BY a.id DESC LIMIT 1",
            params![revise.task_id, current_rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let candidate_row: Option<(i64, i64, String)> = db
        .query_row(
            "SELECT c.attempt_id,c.report_id,c.commit_oid
             FROM attempt a
             JOIN report_candidate c ON c.attempt_id=a.id AND c.generation=?3
             WHERE a.task_id=?1 AND a.task_rev=?2
             ORDER BY a.id DESC LIMIT 1",
            params![revise.task_id, current_rev, context.generation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let kind = match revise.kind {
        Some(explicit) => explicit,
        None => {
            if candidate_row.is_some() || scope.is_read_only_like() {
                ReviseKind::Rework
            } else if latest_attempt.as_ref().is_some_and(|(_, st, rep)| {
                matches!(st.as_str(), "failed" | "cancelled") && rep.is_none()
            }) {
                ReviseKind::RuntimeRetry
            } else {
                ReviseKind::Rework
            }
        }
    };

    match kind {
        ReviseKind::RuntimeRetry => {
            let Some((attempt_id, state, final_report)) = latest_attempt else {
                return reject("CONFLICT", "runtime retry requires a prior attempt");
            };
            require(
                matches!(state.as_str(), "failed" | "cancelled") && final_report.is_none(),
                "CONFLICT",
                "runtime retry requires a cleanly stopped attempt without a final report",
            )?;
            require(
                revise.source_report_id.is_none(),
                "INVALID_REQUEST",
                "runtime retry cannot reference a final report",
            )?;
            let retries: i64 = db.query_row(
                "SELECT count(*) FROM automation_task_lineage WHERE task_id=?1 AND kind='runtime_retry'",
                [revise.task_id],
                |r| r.get(0),
            )?;
            require(
                retries < i64::from(context.policy.limits.max_runtime_retries),
                "RETRY_LIMIT",
                "maximum automatic runtime retry limit reached for this task",
            )?;
            Ok(PreparedRevision {
                task_id: revise.task_id,
                new_rev: current_rev + 1,
                kind,
                source_task_rev: current_rev,
                source_attempt_id: Some(attempt_id),
                source_report_id: None,
                start_oid: None,
            })
        }
        ReviseKind::Rework => {
            let reworks: i64 = db.query_row(
                "SELECT count(*) FROM automation_task_lineage WHERE task_id=?1 AND kind='rework'",
                [revise.task_id],
                |r| r.get(0),
            )?;
            require(
                reworks < i64::from(context.policy.limits.max_reworks_per_task),
                "REWORK_LIMIT",
                "maximum automatic rework limit reached for this task",
            )?;
            match scope {
                RoleScope::Worktree { .. } => {
                    let Some((source_attempt_id, source_report_id, candidate_oid)) = candidate_row
                    else {
                        return reject(
                            "CONFLICT",
                            "writer rework requires a sealed candidate from the current revision",
                        );
                    };
                    if let Some(req_report) = revise.source_report_id {
                        require(
                            req_report == source_report_id,
                            "REVISION_CONFLICT",
                            "source_report_id does not match the current candidate report",
                        )?;
                    }
                    if let Some(ref req_oid) = revise.source_candidate_oid {
                        require(
                            req_oid == &candidate_oid,
                            "STALE_CANDIDATE_OID",
                            "source_candidate_oid does not match the current sealed candidate",
                        )?;
                    }
                    let outcome: Option<String> = db
                        .query_row(
                            "SELECT e.outcome
                             FROM verification_seal s
                             JOIN git_operation o ON o.operation_id=s.operation_id
                             JOIN verification_evidence e ON e.operation_id=s.operation_id
                             WHERE s.task_id=?1 AND s.task_rev=?2 AND s.attempt_id=?3
                               AND s.commit_oid=?4 AND s.generation=?5
                               AND s.base_oid=?6 AND o.kind='verify' AND o.phase='applied'
                             ORDER BY s.resource_epoch DESC,o.rowid DESC LIMIT 1",
                            params![
                                revise.task_id,
                                current_rev,
                                source_attempt_id,
                                candidate_oid,
                                context.generation,
                                context.base_oid
                            ],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if outcome.as_deref().map(crate::verification::outcome_status)
                        == Some("inconclusive")
                    {
                        return reject(
                            "VERIFICATION_INCONCLUSIVE",
                            "inconclusive verification requires Operator review before rework",
                        );
                    }
                    let has_review_changes: bool = db.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM automation_review_assignment b
                             JOIN automation_review_verdict rv ON rv.reviewer_attempt=b.reviewer_attempt
                             WHERE b.report_id=?1 AND rv.verdict='changes_requested'
                         )",
                        [source_report_id],
                        |r| r.get(0),
                    )?;
                    let has_rejection: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=?1)",
                        [source_report_id],
                        |r| r.get(0),
                    )?;
                    require(
                        outcome.as_deref() == Some("failed") || has_review_changes || has_rejection,
                        "CONFLICT",
                        "writer rework requires failed verification, changes_requested review, or rejected report",
                    )?;
                    let repository = crate::automation::checked_repository(
                        db,
                        &context.generation,
                        context.policy_revision,
                    )?;
                    let ancestor = crate::git_delivery::git_raw(
                        &repository.checkout,
                        &[
                            "merge-base",
                            "--is-ancestor",
                            &context.base_oid,
                            &candidate_oid,
                        ],
                    )?;
                    require(
                        ancestor.status.success(),
                        "OWNERSHIP_UNPROVEN",
                        "sealed predecessor candidate is not a descendant of the Run base commit",
                    )?;
                    Ok(PreparedRevision {
                        task_id: revise.task_id,
                        new_rev: current_rev + 1,
                        kind,
                        source_task_rev: current_rev,
                        source_attempt_id: Some(source_attempt_id),
                        source_report_id: Some(source_report_id),
                        start_oid: Some(candidate_oid),
                    })
                }
                RoleScope::ReadOnly | RoleScope::ReadOnlyValidation => {
                    let (source_attempt_id, source_report_id) = match latest_attempt {
                        Some((aid, _, rep)) => (Some(aid), rep),
                        None => (None, None),
                    };
                    if let Some(req_report) = revise.source_report_id {
                        require(
                            source_report_id == Some(req_report),
                            "REVISION_CONFLICT",
                            "source_report_id does not match the current review report",
                        )?;
                    }
                    Ok(PreparedRevision {
                        task_id: revise.task_id,
                        new_rev: current_rev + 1,
                        kind,
                        source_task_rev: current_rev,
                        source_attempt_id,
                        source_report_id,
                        start_oid: None,
                    })
                }
            }
        }
    }
}

fn prepare_integration_fix(
    db: &Connection,
    context: &PlanningContext,
    scope: &RoleScope,
    req: &IntegrationFixRequest,
    pending_integration_fixes: i64,
) -> Result<PreparedIntegrationFix> {
    struct IntegrationRow {
        outcome: String,
        combined_oid: Option<String>,
        integration_ref: Option<String>,
        inputs_json: String,
        base_oid: String,
    }
    let row: Option<IntegrationRow> = db
        .query_row(
            "SELECT outcome, combined_oid, integration_ref, inputs_json, base_oid
             FROM automation_integration
             WHERE id=?1 AND run_id=?2 AND generation=?3",
            params![req.integration_id, context.id, context.generation],
            |r| {
                Ok(IntegrationRow {
                    outcome: r.get(0)?,
                    combined_oid: r.get(1)?,
                    integration_ref: r.get(2)?,
                    inputs_json: r.get(3)?,
                    base_oid: r.get(4)?,
                })
            },
        )
        .optional()?;
    let Some(IntegrationRow {
        outcome,
        combined_oid,
        integration_ref,
        inputs_json,
        base_oid: int_base_oid,
    }) = row
    else {
        return reject("NOT_FOUND", "integration attempt not found in active Run");
    };
    require(
        outcome == "failed",
        "CONFLICT",
        "integration fix requires a failed integration attempt",
    )?;
    let (Some(combined_oid), Some(integration_ref)) = (combined_oid, integration_ref) else {
        return reject(
            "CONFLICT",
            "failed integration attempt is missing combined_oid or integration_ref",
        );
    };
    require(
        int_base_oid == context.base_oid,
        "STALE_INTEGRATION",
        "integration attempt base_oid does not match the active Run base_oid",
    )?;
    let inputs: Vec<crate::git_integration::IntegrationInput> = serde_json::from_str(&inputs_json)?;
    require(
        !inputs.is_empty(),
        "INVALID_REQUEST",
        "integration attempt has no input candidates",
    )?;

    let mut union_paths = BTreeSet::new();
    for input in &inputs {
        let current_rev: Option<i64> = db
            .query_row(
                "SELECT revision FROM task WHERE id=?1 AND objective_id=?2",
                params![input.task_id, context.objective],
                |r| r.get(0),
            )
            .optional()?;
        require(
            current_rev == Some(input.task_rev),
            "STALE_INTEGRATION",
            "an input task has been revised since the integration attempt",
        )?;
        let latest_candidate: Option<(i64, String, bool)> = db
            .query_row(
                "SELECT c.report_id, c.commit_oid,
                        EXISTS(SELECT 1 FROM report_rejection re WHERE re.report_id=c.report_id)
                 FROM attempt a
                 JOIN report_candidate c ON c.attempt_id=a.id AND c.generation=?3
                 WHERE a.id=(
                     SELECT id FROM attempt
                     WHERE task_id=?1 AND task_rev=?2
                     ORDER BY id DESC LIMIT 1
                 )",
                params![input.task_id, input.task_rev, context.generation],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        require(
            latest_candidate
                .as_ref()
                .is_some_and(|(rep, oid, rejected)| {
                    !*rejected && *rep == input.report_id && oid == &input.commit_oid
                }),
            "STALE_INTEGRATION",
            "an input candidate report is rejected or no longer matches the integration attempt",
        )?;
        for part in input
            .work_scope
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            union_paths.insert(part.to_owned());
        }
    }
    let union_scope = RoleScope::Worktree {
        paths: union_paths.into_iter().collect(),
    }
    .normalized()?;
    require(
        scope == &union_scope,
        "SCOPE_VIOLATION",
        "integration fix scope must equal the union of input task scopes",
    )?;

    let fixes: i64 = db.query_row(
        "SELECT count(*) FROM automation_task_lineage WHERE run_id=?1 AND kind='integration_fix'",
        [context.id],
        |r| r.get(0),
    )?;
    require(
        fixes + pending_integration_fixes < i64::from(context.policy.limits.max_reworks_per_task),
        "REWORK_LIMIT",
        "maximum automatic rework limit reached for integration fixes in this Run",
    )?;

    let repository =
        crate::automation::checked_repository(db, &context.generation, context.policy_revision)?;
    let resolved_ref = crate::git_delivery::git_raw(
        &repository.checkout,
        &[
            "rev-parse",
            "--verify",
            &format!("{integration_ref}^{{commit}}"),
        ],
    )?;
    require(
        resolved_ref.status.success()
            && String::from_utf8_lossy(&resolved_ref.stdout).trim() == combined_oid,
        "OWNERSHIP_UNPROVEN",
        "integration_ref no longer resolves to the recorded combined_oid",
    )?;
    let ancestor = crate::git_delivery::git_raw(
        &repository.checkout,
        &[
            "merge-base",
            "--is-ancestor",
            &context.base_oid,
            &combined_oid,
        ],
    )?;
    require(
        ancestor.status.success(),
        "OWNERSHIP_UNPROVEN",
        "integration combined_oid is not a descendant of the Run base commit",
    )?;

    Ok(PreparedIntegrationFix {
        integration_id: req.integration_id,
        start_oid: combined_oid,
    })
}

pub fn plan_with_registry(
    db: &Connection,
    registry: &RoleRegistry,
    run_id: i64,
    specs: &[PlanTask],
) -> Result<Value> {
    require(
        !specs.is_empty(),
        "INVALID_REQUEST",
        "a plan requires at least one task",
    )?;
    require(
        specs.len() <= MAX_PLAN_TASKS,
        "CAPACITY",
        "a plan can contain at most 20 items",
    )?;
    let context = planning_context(db, run_id)?;
    let new_count = specs.iter().filter(|s| s.revise.is_none()).count();
    let current: i64 = db.query_row(
        "SELECT count(*) FROM task WHERE objective_id=?1",
        [context.objective],
        |row| row.get(0),
    )?;
    require(
        new_count
            <= usize::from(context.policy.limits.max_tasks)
                .min(MAX_PLAN_TASKS)
                .saturating_sub(usize::try_from(current)?),
        "CAPACITY",
        "the plan would exceed the automatic Run task limit",
    )?;
    let catalog = presets_with_registry(db, &History::load(db)?.id.generation, registry)?;
    let mut keys = BTreeMap::new();
    let mut revised_targets = BTreeMap::new();
    for (index, spec) in specs.iter().enumerate() {
        validate_id(&spec.key).map_err(|error| item_error(&spec.key, error))?;
        if keys.insert(spec.key.as_str(), index).is_some() {
            return reject("INVALID_REQUEST", "plan task keys must be distinct")
                .map_err(|error| item_error(&spec.key, error));
        }
        if let Some(revise) = &spec.revise
            && revised_targets.insert(revise.task_id, index).is_some()
        {
            return reject(
                "INVALID_REQUEST",
                "a task can be revised only once per plan",
            )
            .map_err(|error| item_error_for_task(&spec.key, Some(revise.task_id), error));
        }
    }
    let mut prepared = Vec::with_capacity(specs.len());
    let mut pending_integration_fixes = 0i64;
    for spec in specs {
        let task_id = spec.revise.as_ref().map(|r| r.task_id);
        require(
            !(spec.revise.is_some() && spec.integration_fix.is_some()),
            "INVALID_REQUEST",
            "a plan task cannot specify both revise and integration_fix",
        )
        .map_err(|error| item_error_for_task(&spec.key, task_id, error))?;
        let mut item = prepare_task(db, &context, &catalog, &keys, spec)
            .map_err(|error| item_error_for_task(&spec.key, task_id, error))?;
        if let Some(revise) = &spec.revise {
            item.revision = Some(
                prepare_revision(db, &context, &item.scope, revise)
                    .map_err(|error| item_error_for_task(&spec.key, task_id, error))?,
            );
        }
        if let Some(fix) = &spec.integration_fix {
            item.integration_fix = Some(
                prepare_integration_fix(db, &context, &item.scope, fix, pending_integration_fixes)
                    .map_err(|error| item_error(&spec.key, error))?,
            );
            pending_integration_fixes += 1;
        }
        prepared.push(item);
    }
    verify_acyclic(&prepared)?;
    validate_plan_invariants(&prepared, &context.policy)?;
    for task in &prepared {
        if let Some(source) = task.candidate {
            let writable = match source {
                ResolvedDependency::Local(index) => {
                    matches!(prepared[index].scope, RoleScope::Worktree { .. })
                }
                ResolvedDependency::Existing(id, rev) => db.query_row(
                    "SELECT json_extract(scope,'$.kind')='worktree' FROM automation_task_revision WHERE task_id=?1 AND task_rev=?2",
                    params![id, rev],
                    |r| r.get(0),
                )?,
            };
            require(
                writable,
                "INVALID_SCOPE",
                "candidate review requires a Writer dependency",
            )
            .map_err(|error| {
                item_error_for_task(
                    &task.spec.key,
                    task.spec.revise.as_ref().map(|r| r.task_id),
                    error,
                )
            })?;
            if let Some(rev) = &task.revision
                && rev.kind == ReviseKind::Rework
            {
                let points_to_rework = match source {
                    ResolvedDependency::Local(index) => prepared[index]
                        .revision
                        .as_ref()
                        .is_some_and(|r| r.kind == ReviseKind::Rework && r.start_oid.is_some()),
                    ResolvedDependency::Existing(id, target_rev) => db.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM automation_task_lineage
                             WHERE task_id=?1 AND task_rev=?2 AND kind='rework' AND start_oid IS NOT NULL
                         )",
                        params![id, target_rev],
                        |r| r.get(0),
                    )?,
                };
                require(
                    points_to_rework,
                    "CONFLICT",
                    "revised reviewer must reference a reworked writer candidate",
                )
                .map_err(|error| item_error_for_task(&task.spec.key, Some(rev.task_id), error))?;
            }
        }
    }

    // The Engine owns the immediate transaction for the plan and its command receipt.
    let mut ids = Vec::with_capacity(prepared.len());
    let mut revs = Vec::with_capacity(prepared.len());
    for task in &prepared {
        let (id, rev) = if let Some(revision) = &task.revision {
            db.execute(
                "UPDATE task SET revision=?2, brief=?3, criterion=?4, state='ready' WHERE id=?1",
                params![
                    revision.task_id,
                    revision.new_rev,
                    task.spec.brief,
                    task.spec.criterion
                ],
            )?;
            db.execute(
                "DELETE FROM task_dependency WHERE task_id=?1",
                [revision.task_id],
            )?;
            event(db, "task.revised", revision.task_id)?;
            (revision.task_id, revision.new_rev)
        } else {
            (create_task(db, &task.spec.brief, &task.spec.criterion)?, 1)
        };
        db.execute(
            "INSERT INTO automation_task_revision(task_id,task_rev,run_id,brief,criterion,
                 worker_role,scope,worker_profile) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                id,
                rev,
                run_id,
                task.spec.brief,
                task.spec.criterion,
                serde_json::to_string(&task.role)?,
                serde_json::to_string(&task.scope)?,
                serde_json::to_string(&task.profile)?
            ],
        )?;
        if let Some(revision) = &task.revision {
            let kind = match revision.kind {
                ReviseKind::Rework => "rework",
                ReviseKind::RuntimeRetry => "runtime_retry",
            };
            db.execute(
                "INSERT INTO automation_task_lineage(task_id,task_rev,run_id,kind,
                     source_task_rev,source_attempt_id,source_report_id,start_oid,objective_base_oid,integration_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,NULL)",
                params![
                    id,
                    rev,
                    run_id,
                    kind,
                    revision.source_task_rev,
                    revision.source_attempt_id,
                    revision.source_report_id,
                    revision.start_oid,
                    context.base_oid
                ],
            )?;
        } else if let Some(fix) = &task.integration_fix {
            db.execute(
                "INSERT INTO automation_task_lineage(task_id,task_rev,run_id,kind,
                     source_task_rev,source_attempt_id,source_report_id,start_oid,objective_base_oid,integration_id)
                 VALUES (?1,?2,?3,'integration_fix',NULL,NULL,NULL,?4,?5,?6)",
                params![
                    id,
                    rev,
                    run_id,
                    fix.start_oid,
                    context.base_oid,
                    fix.integration_id
                ],
            )?;
        }
        ids.push(id);
        revs.push(rev);
    }
    for (index, task) in prepared.iter().enumerate() {
        for dep in &task.dependencies {
            let (id, revision) = match *dep {
                ResolvedDependency::Local(target) => (ids[target], revs[target]),
                ResolvedDependency::Existing(id, rev) => (id, rev),
            };
            let kind = if Some(*dep) == task.candidate {
                DependencyKind::CandidateVerified
            } else {
                DependencyKind::Reported
            };
            add_dependency(db, ids[index], id, Some(revision), kind)
                .map_err(|error| item_error(&task.spec.key, error))?;
        }
    }

    crate::supervisor_continuation::supersede_stale(db)?;
    let tasks: Vec<_> = prepared
        .iter()
        .zip(ids.iter().zip(revs.iter()))
        .map(|(task, (id, rev))| {
            let mut item = json!({"key":task.spec.key,"task_id":id,"task_rev":rev});
            if let Some(revision) = &task.revision {
                item["revised"] = json!(true);
                if let Some(start) = &revision.start_oid {
                    item["start_oid"] = json!(start);
                    item["objective_base_oid"] = json!(context.base_oid);
                }
            } else if let Some(fix) = &task.integration_fix {
                item["integration_fix"] = json!(true);
                item["integration_id"] = json!(fix.integration_id);
                item["start_oid"] = json!(fix.start_oid);
                item["objective_base_oid"] = json!(context.base_oid);
            }
            item
        })
        .collect();
    event(db, "automation.plan_committed", run_id)?;
    Ok(json!({"run_id":run_id,"tasks":tasks}))
}

#[cfg(test)]
mod plan_invariant_tests {
    use super::*;
    use crate::automation::AutomationLimits;

    fn sample_policy() -> AutomationPolicy {
        AutomationPolicy {
            repo_path: "/tmp/repo".into(),
            supervisor_profile_id: "sup".into(),
            worker_profile_ids: vec!["wrk".into()],
            write_scopes: vec!["src".into()],
            provision_root: None,
            verifier_ref: None,
            worktree_retention_policy: "on_delivery".into(),
            limits: AutomationLimits {
                max_tasks: 10,
                max_attempts: 10,
                max_supervisor_turns: 10,
                worker_capacity: 2,
                max_provider_requests: 100,
                max_reworks_per_task: 1,
                max_runtime_retries: 1,
                no_progress_timeout_secs: 1800,
                blocked_timeout_secs: 600,
                drive_deadline_secs: 3600,
            },
        }
    }

    fn sample_spec(key: &str, brief: &str, criterion: &str) -> PlanTask {
        PlanTask {
            key: key.into(),
            brief: brief.into(),
            criterion: criterion.into(),
            worker_profile_id: "wrk".into(),
            scope: RoleScope::Worktree {
                paths: vec!["src/a.rs".into()],
            },
            role: RoleChoice::Preset {
                id: "coder".into(),
                revision: 1,
            },
            dependencies: vec![],
            revise: None,
            integration_fix: None,
        }
    }

    fn sample_role() -> RoleSnapshot {
        RoleSnapshot {
            name: "Implementer".into(),
            source: RoleSource::Preset {
                id: "coder".into(),
                revision: 1,
            },
            instructions: "implement".into(),
            output_contract: None,
            capabilities: vec![],
        }
    }

    fn prepared<'a>(
        spec: &'a PlanTask,
        profile: &'a Value,
        scope: RoleScope,
        dependencies: Vec<ResolvedDependency>,
        candidate: Option<ResolvedDependency>,
    ) -> PreparedTask<'a> {
        PreparedTask {
            spec,
            role: sample_role(),
            scope,
            profile,
            dependencies,
            candidate,
            revision: None,
            integration_fix: None,
        }
    }

    #[test]
    fn validate_plan_invariants_accepts_valid_and_rejects_violations() {
        let policy = sample_policy();
        let profile = json!({"id": "wrk"});
        let s1 = sample_spec("t1", "Build feature", "Tests pass");
        let s2 = sample_spec("t2", "Review feature", "No defects");

        // Valid DAG: t2 depends on t1.
        let valid = vec![
            prepared(&s1, &profile, s1.scope.clone(), vec![], None),
            prepared(
                &s2,
                &profile,
                RoleScope::ReadOnly,
                vec![ResolvedDependency::Local(0)],
                Some(ResolvedDependency::Local(0)),
            ),
        ];
        assert!(validate_plan_invariants(&valid, &policy).is_ok());

        // Self-dependency.
        let self_dep = vec![prepared(
            &s1,
            &profile,
            s1.scope.clone(),
            vec![ResolvedDependency::Local(0)],
            None,
        )];
        let err = validate_plan_invariants(&self_dep, &policy).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().typed_code(),
            caor_protocol::RejectionCode::PlanInvalid
        );

        // Out-of-bounds dependency index.
        let oob = vec![prepared(
            &s1,
            &profile,
            s1.scope.clone(),
            vec![ResolvedDependency::Local(5)],
            None,
        )];
        let err = validate_plan_invariants(&oob, &policy).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().typed_code(),
            caor_protocol::RejectionCode::PlanInvalid
        );

        // Self-reviewing candidate.
        let self_review = vec![prepared(
            &s1,
            &profile,
            s1.scope.clone(),
            vec![],
            Some(ResolvedDependency::Local(0)),
        )];
        let err = validate_plan_invariants(&self_review, &policy).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().typed_code(),
            caor_protocol::RejectionCode::PlanInvalid
        );

        // Empty criterion.
        let blank_spec = sample_spec("t1", "Build", "   ");
        let blank = vec![prepared(
            &blank_spec,
            &profile,
            blank_spec.scope.clone(),
            vec![],
            None,
        )];
        let err = validate_plan_invariants(&blank, &policy).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().typed_code(),
            caor_protocol::RejectionCode::PlanInvalid
        );

        // .git path in scope.
        let git_scope = vec![prepared(
            &s1,
            &profile,
            RoleScope::Worktree {
                paths: vec!["src/.git/config".into()],
            },
            vec![],
            None,
        )];
        let err = validate_plan_invariants(&git_scope, &policy).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().typed_code(),
            caor_protocol::RejectionCode::PlanInvalid
        );

        // Zero liveness bound.
        let mut bad_policy = sample_policy();
        bad_policy.limits.no_progress_timeout_secs = 0;
        let err = validate_plan_invariants(&valid, &bad_policy).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().typed_code(),
            caor_protocol::RejectionCode::PlanInvalid
        );
    }
}
