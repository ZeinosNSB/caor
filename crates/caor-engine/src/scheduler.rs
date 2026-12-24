use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::engine::{Rejected, create_task, event, objective, reject, require, validate_text};
use crate::protocol::{DependencyKind, FanOutTask, ProviderId, WorkScope, WorkerRole};
use crate::recovery::{ACTIVE_ATTEMPT, OCCUPIED_RUN, RESERVED_EFFECT};

#[derive(Clone, Serialize)]
#[serde(untagged)]
pub enum AdmissionId {
    Record(i64),
    Named(String),
}

#[derive(Clone, Serialize)]
pub struct AdmissionBlocker {
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    related_id: Option<AdmissionId>,
    #[serde(skip)]
    message: &'static str,
}

impl AdmissionBlocker {
    pub fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            related_id: None,
            message,
        }
    }

    pub fn related(mut self, id: AdmissionId) -> Self {
        self.related_id = Some(id);
        self
    }

    pub fn from_gate(gate: Result<()>) -> Result<Option<Self>> {
        match gate {
            Ok(()) => Ok(None),
            Err(error) => match error.downcast::<Rejected>() {
                Ok(Rejected(code, message)) => Ok(Some(Self::new(code, message))),
                Err(error) => Err(error),
            },
        }
    }

    pub fn reject<T>(self) -> Result<T> {
        reject(self.code, self.message)
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn occupied_slots(db: &Connection) -> Result<i64> {
    let live_attempts: i64 = db.query_row(
        &format!("SELECT COUNT(*) FROM attempt a WHERE {ACTIVE_ATTEMPT}"),
        [],
        |r| r.get(0),
    )?;
    let orphan_worker_runs: i64 = db.query_row(
        &format!(
            "SELECT COUNT(*) FROM provider_run r
         JOIN agent_grant g ON g.id=r.grant_id
         LEFT JOIN attempt a ON a.id=g.attempt_id
         WHERE r.role='worker'
           AND {OCCUPIED_RUN}
           AND (a.id IS NULL OR NOT ({ACTIVE_ATTEMPT}))"
        ),
        [],
        |r| r.get(0),
    )?;
    Ok(live_attempts + orphan_worker_runs)
}

fn config_row(db: &Connection) -> Result<(i64, bool, i64)> {
    db.query_row(
        "SELECT worker_capacity, paused, max_fan_out FROM scheduler_config WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
    )
    .map_err(Into::into)
}

pub fn status(db: &Connection) -> Result<Value> {
    let (worker_capacity, paused, max_fan_out) = config_row(db)?;
    let occupied = occupied_slots(db)?;
    let available = (worker_capacity - occupied).max(0);
    Ok(json!({
        "worker_capacity": worker_capacity,
        "occupied_slots": occupied,
        "available_slots": available,
        "paused": paused,
        "max_fan_out": max_fan_out,
    }))
}

pub fn configure(db: &Connection, worker_capacity: i64, max_fan_out: Option<i64>) -> Result<Value> {
    require(
        (1..=64).contains(&worker_capacity),
        "INVALID_REQUEST",
        "worker_capacity must be between 1 and 64",
    )?;
    let occupied = occupied_slots(db)?;
    require(
        worker_capacity >= occupied,
        "CONFLICT",
        "cannot reduce worker_capacity below currently occupied slots",
    )?;
    let (_, _, current_fan_out) = config_row(db)?;
    let next_fan_out = max_fan_out.unwrap_or(current_fan_out);
    require(
        (1..=64).contains(&next_fan_out),
        "INVALID_REQUEST",
        "max_fan_out must be between 1 and 64",
    )?;
    db.execute(
        "UPDATE scheduler_config SET worker_capacity=?1, max_fan_out=?2 WHERE id=1",
        params![worker_capacity, next_fan_out],
    )?;
    event(db, "scheduler.configured", 1)?;
    status(db)
}

pub fn pause(db: &Connection, reason: Option<&str>) -> Result<Value> {
    if let Some(text) = reason {
        validate_text(text)?;
    }
    if db.execute(
        "UPDATE scheduler_config SET paused=1 WHERE id=1 AND paused=0",
        [],
    )? == 1
    {
        event(db, "scheduler.paused", 1)?;
    }
    status(db)
}

pub fn resume(db: &Connection) -> Result<Value> {
    if db.execute(
        "UPDATE scheduler_config SET paused=0 WHERE id=1 AND paused=1",
        [],
    )? == 1
    {
        event(db, "scheduler.resumed", 1)?;
    }
    status(db)
}

fn validate_work_scope(scope: Option<&WorkScope>) -> Result<(&'static str, Option<String>)> {
    match scope {
        None | Some(WorkScope::ReadOnly) => Ok(("read_only", None)),
        Some(WorkScope::Worktree { path }) => {
            let valid_chars = !path.trim().is_empty()
                && path.len() <= 512
                && !path.chars().any(|c| c.is_control())
                && !path.contains('\\');
            require(
                valid_chars,
                "INVALID_REQUEST",
                "worktree path must be non-empty, <= 512 bytes, and free of backslashes or control characters",
            )?;
            let is_abs = path.starts_with('/');
            let mut segs = Vec::new();
            for seg in path.split('/') {
                if seg.is_empty() || seg == "." {
                    continue;
                }
                require(
                    seg != "..",
                    "INVALID_REQUEST",
                    "worktree path may not contain '..'",
                )?;
                segs.push(seg);
            }
            require(
                !segs.is_empty(),
                "INVALID_REQUEST",
                "worktree path cannot resolve to root or empty",
            )?;
            let mut canonical = if is_abs {
                String::from("/")
            } else {
                String::new()
            };
            canonical.push_str(&segs.join("/"));
            Ok(("worktree", Some(canonical)))
        }
    }
}

fn worktree_paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
}

pub fn worktree_writer_reserved(db: &Connection, path: &str) -> Result<bool> {
    worktree_writer_except(db, path, None)
}

pub fn worktree_writer_except(db: &Connection, path: &str, except: Option<i64>) -> Result<bool> {
    let mut stmt = db.prepare(&format!(
        "WITH live_attempt AS (
             SELECT a.id,a.worktree_path FROM attempt a
             WHERE a.id IS NOT ?1 AND ({ACTIVE_ATTEMPT}
                OR EXISTS(SELECT 1 FROM effect e WHERE e.attempt_id=a.id
                          AND {RESERVED_EFFECT})
                OR EXISTS(SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                          WHERE g.attempt_id=a.id
                            AND {OCCUPIED_RUN}))
         )
         SELECT worktree_path FROM live_attempt WHERE worktree_path IS NOT NULL
         UNION SELECT w.worktree_path FROM git_worktree w JOIN live_attempt a ON a.id=w.attempt_id
             WHERE w.state<>'cleaned'"
    ))?;
    let active_paths = stmt
        .query_map([except], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(active_paths
        .iter()
        .any(|held| worktree_paths_overlap(held, path)))
}

pub const ADMISSION_BLOCKER_LIMIT: usize = 20;

const BLOCKED_DEPENDENCIES: &str = "
    FROM task_dependency d JOIN task t ON t.id=d.depends_on_task_id
    WHERE d.task_id=?1 AND (
        t.state IN ('failed','cancelled') OR t.revision<d.required_rev
        OR (t.revision<>d.required_rev AND EXISTS(
            SELECT 1 FROM automation_task_revision ar WHERE ar.task_id=d.task_id
        ))
        OR NOT CASE d.kind
            WHEN 'candidate_verified' THEN EXISTS(
                SELECT 1 FROM automation_verified_candidate v WHERE v.reviewer_task=d.task_id
                  AND v.task_id=d.depends_on_task_id AND v.task_rev=d.required_rev)
            WHEN 'accepted' THEN t.state='accepted'
            WHEN 'reported' THEN t.state IN ('reported','accepted') AND EXISTS(
                SELECT 1 FROM attempt a
                JOIN delegation g ON g.attempt_id=a.id
                JOIN report r ON r.id=g.final_report_id AND r.attempt_id=a.id
                WHERE a.task_id=t.id AND a.task_rev=t.revision AND a.state='reported'
                    AND r.kind='final'
                    AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id))
            ELSE 0
        END
    )";

pub fn dependency_blockers(
    db: &Connection,
    task_id: i64,
    limit: i64,
) -> Result<Vec<AdmissionBlocker>> {
    let mut stmt = db.prepare(&format!(
        "SELECT t.id,t.state IN ('failed','cancelled') {BLOCKED_DEPENDENCIES}
         ORDER BY d.depends_on_task_id LIMIT ?2",
    ))?;
    let blockers = stmt
        .query_map(params![task_id, limit], |row| {
            let blocker = if row.get::<_, bool>(1)? {
                AdmissionBlocker::new(
                    "DEPENDENCY_FAILED",
                    "a prerequisite task failed or was cancelled",
                )
            } else {
                AdmissionBlocker::new(
                    "DEPENDENCY_UNMET",
                    "prerequisite task has not reached the required state and revision",
                )
            };
            Ok(blocker.related(AdmissionId::Record(row.get(0)?)))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(blockers)
}

fn pause_blocker(paused: bool) -> Option<AdmissionBlocker> {
    paused.then(|| {
        AdmissionBlocker::new("PAUSED", "scheduler is paused").related(AdmissionId::Record(1))
    })
}

fn capacity_blocker(db: &Connection, capacity: i64) -> Result<Option<AdmissionBlocker>> {
    Ok((occupied_slots(db)? >= capacity).then(|| {
        AdmissionBlocker::new("CAPACITY", "worker capacity is full").related(AdmissionId::Record(1))
    }))
}

fn task_blocker(db: &Connection, task_id: i64, task_rev: i64) -> Result<Option<AdmissionBlocker>> {
    let task: Option<(i64, String)> = db
        .query_row(
            "SELECT revision,state FROM task WHERE id=?1",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let blocker = match task {
        None => AdmissionBlocker::new("NOT_FOUND", "unknown task"),
        Some((revision, _)) if task_rev != revision => {
            AdmissionBlocker::new("REVISION_CONFLICT", "refresh task revision")
        }
        Some((_, state)) if state != "ready" => {
            AdmissionBlocker::new("CONFLICT", "only a ready task can be assigned")
        }
        _ => return Ok(None),
    };
    Ok(Some(blocker.related(AdmissionId::Record(task_id))))
}

pub fn assignment_blockers(
    db: &Connection,
    task_id: i64,
    task_rev: i64,
) -> Result<(Vec<AdmissionBlocker>, usize)> {
    let (capacity, paused, _) = config_row(db)?;
    let mut blockers: Vec<_> = pause_blocker(paused).into_iter().collect();
    blockers.extend(task_blocker(db, task_id, task_rev)?);
    let dependencies = dependency_blockers(db, task_id, ADMISSION_BLOCKER_LIMIT as i64)?;
    let shown_dependencies = dependencies.len();
    let total_dependencies = if shown_dependencies == ADMISSION_BLOCKER_LIMIT {
        usize::try_from(db.query_row(
            &format!("SELECT COUNT(*) {BLOCKED_DEPENDENCIES}"),
            [task_id],
            |row| row.get::<_, i64>(0),
        )?)?
    } else {
        shown_dependencies
    };
    blockers.extend(dependencies);
    blockers.extend(capacity_blocker(db, capacity)?);
    let total = blockers.len() - shown_dependencies + total_dependencies;
    Ok((blockers, total))
}

pub fn profile_blocker(db: &Connection, id: &str) -> Result<Option<AdmissionBlocker>> {
    Ok(
        AdmissionBlocker::from_gate(crate::profiles::require_worker_for_objective(db, id))?
            .map(|blocker| blocker.related(AdmissionId::Named(id.into()))),
    )
}

pub struct AssignmentSpec<'a> {
    pub supervisor_grant_id: Option<i64>,
    pub task_id: i64,
    pub task_rev: i64,
    pub role: &'a WorkerRole,
    pub provider: Option<ProviderId>,
    pub work_scope: Option<&'a WorkScope>,
    pub profile_id: Option<&'a str>,
    pub offline_provider: bool,
}

pub fn admit_assignment(db: &Connection, spec: AssignmentSpec<'_>) -> Result<i64> {
    let AssignmentSpec {
        supervisor_grant_id,
        task_id,
        task_rev,
        role: _role,
        provider,
        work_scope,
        profile_id,
        offline_provider,
    } = spec;
    if let Some(id) = profile_id
        && let Some(blocker) = profile_blocker(db, id)?
    {
        return blocker.reject();
    }
    require(
        provider.is_none() || offline_provider,
        "PROVIDER_DISABLED",
        "native activation requires a native-provider daemon",
    )?;
    let (worker_capacity, paused, _) = config_row(db)?;
    if let Some(blocker) = pause_blocker(paused) {
        return blocker.reject();
    }
    if let Some(blocker) = task_blocker(db, task_id, task_rev)? {
        return blocker.reject();
    }
    if let Some(blocker) = dependency_blockers(db, task_id, 1)?.into_iter().next() {
        return blocker.reject();
    }

    let (scope_kind, worktree_path) = validate_work_scope(work_scope)?;
    if let Some(ref path) = worktree_path {
        crate::git_operations::check_writer_admission(db, path)?;
        let overlaps = worktree_writer_reserved(db, path)?;
        require(
            !overlaps,
            "CONFLICT",
            "worktree path conflicts with or overlaps an active lease",
        )?;
    }

    if let Some(blocker) = capacity_blocker(db, worker_capacity)? {
        return blocker.reject();
    }

    db.execute(
        "INSERT INTO attempt(task_id,task_rev,state,scope_kind,worktree_path) VALUES (?1,?2,'queued',?3,?4)",
        params![task_id, task_rev, scope_kind, worktree_path],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "INSERT INTO automation_review_assignment(reviewer_attempt,report_id,operation_id)
        SELECT ?1,report_id,operation_id FROM automation_verified_candidate
        WHERE reviewer_task=?2 AND reviewer_rev=?3",
        params![id, task_id, task_rev],
    )?;
    db.execute(
        "INSERT INTO delegation(attempt_id,supervisor_objective_id,supervisor_grant_id) VALUES (?1,1,?2)",
        params![id, supervisor_grant_id],
    )?;
    let backend = if offline_provider {
        "omp_offline"
    } else {
        "fake"
    };
    db.execute(
        "INSERT INTO effect(attempt_id,state,activation_backend,native_provider) VALUES (?1,'pending',?2,?3)",
        params![id, backend, provider.map(ProviderId::name)],
    )?;
    db.execute("UPDATE task SET state='queued' WHERE id=?1", [task_id])?;
    event(db, "assignment.queued", id)?;
    Ok(id)
}

pub fn revise_task(
    db: &Connection,
    task_id: i64,
    expected_rev: i64,
    brief: &str,
    criterion: &str,
) -> Result<Value> {
    validate_text(brief)?;
    validate_text(criterion)?;
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT revision, state FROM task WHERE id=?1",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((revision, state)) = row else {
        return reject("NOT_FOUND", "unknown task");
    };
    require(
        expected_rev == revision,
        "REVISION_CONFLICT",
        "refresh task revision",
    )?;
    require(
        matches!(
            state.as_str(),
            "ready" | "reported" | "failed" | "cancelled"
        ),
        "CONFLICT",
        "only ready, reported, failed, or cancelled tasks can be revised",
    )?;
    let live: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempt WHERE task_id=?1 AND state IN ('queued','active','cancelling'))",
        [task_id],
        |r| r.get(0),
    )?;
    require(!live, "CONFLICT", "task still has a live attempt")?;

    let new_rev = revision + 1;
    db.execute(
        "UPDATE task SET revision=?2, brief=?3, criterion=?4, state='ready' WHERE id=?1",
        params![task_id, new_rev, brief, criterion],
    )?;
    event(db, "task.revised", task_id)?;
    crate::supervisor_continuation::supersede_stale(db)?;
    Ok(json!({"task_id": task_id, "task_rev": new_rev, "state": "ready"}))
}

pub fn cancel_attempt(
    db: &Connection,
    attempt_id: i64,
    expected_state: Option<&str>,
    reason: &str,
) -> Result<Value> {
    validate_text(reason)?;
    let row: Option<(i64, String, String)> = db
        .query_row(
            "SELECT a.task_id, a.state, e.state
             FROM attempt a JOIN effect e ON e.attempt_id=a.id
             WHERE a.id=?1",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((task_id, state, effect_state)) = row else {
        return reject("NOT_FOUND", "unknown attempt");
    };
    if let Some(expected) = expected_state {
        require(
            state == expected,
            "CONFLICT",
            "attempt state changed before cancel",
        )?;
    }
    require(
        matches!(state.as_str(), "queued" | "active" | "cancelling"),
        "CONFLICT",
        "only queued, active, or cancelling attempts can be cancelled",
    )?;

    let mut grant_stmt =
        db.prepare_cached("SELECT id FROM agent_grant WHERE attempt_id=?1 AND revoked=0")?;
    let grant_ids = grant_stmt
        .query_map([attempt_id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(grant_stmt);
    for grant_id in grant_ids {
        if db.execute(
            "UPDATE agent_grant SET revoked=1 WHERE id=?1 AND revoked=0",
            [grant_id],
        )? == 1
        {
            event(db, "grant.revoked", grant_id)?;
        }
    }

    cancel_waits_for_attempt(db, attempt_id, reason)?;

    if effect_state == "pending" {
        db.execute(
            "UPDATE effect SET state='abandoned' WHERE attempt_id=?1",
            [attempt_id],
        )?;
        db.execute(
            "UPDATE attempt SET state='cancelled', cancel_requested=1, cancel_reason=?2 WHERE id=?1",
            params![attempt_id, reason],
        )?;
        db.execute("UPDATE task SET state='cancelled' WHERE id=?1", [task_id])?;
        event(db, "attempt.cancelled", attempt_id)?;
        Ok(json!({
            "attempt_id": attempt_id,
            "state": "cancelled",
            "slot_released": true,
        }))
    } else {
        if effect_state != "uncertain" {
            db.execute(
                "UPDATE effect SET state='uncertain' WHERE attempt_id=?1",
                [attempt_id],
            )?;
        }
        db.execute(
            "UPDATE attempt SET state='cancelling', cancel_requested=1, cancel_reason=?2 WHERE id=?1",
            params![attempt_id, reason],
        )?;
        event(db, "attempt.cancelling", attempt_id)?;
        Ok(json!({
            "attempt_id": attempt_id,
            "state": "cancelling",
            "slot_released": false,
        }))
    }
}

pub fn add_dependency(
    db: &Connection,
    task_id: i64,
    depends_on_task_id: i64,
    required_rev: Option<i64>,
    kind: DependencyKind,
) -> Result<Value> {
    require(
        task_id != depends_on_task_id,
        "CONFLICT",
        "a task cannot depend on itself",
    )?;
    let task_state: Option<String> = db
        .query_row("SELECT state FROM task WHERE id=?1", [task_id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(task_state) = task_state else {
        return reject("NOT_FOUND", "unknown task");
    };
    require(
        task_state == "ready",
        "CONFLICT",
        "dependencies can only be added while the task is ready",
    )?;
    let dep_rev: Option<i64> = db
        .query_row(
            "SELECT revision FROM task WHERE id=?1",
            [depends_on_task_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(dep_rev) = dep_rev else {
        return reject("NOT_FOUND", "unknown dependency task");
    };
    let req_rev = required_rev.unwrap_or(dep_rev);
    require(
        req_rev >= 1,
        "INVALID_REQUEST",
        "required_rev must be at least 1",
    )?;

    let creates_cycle: bool = db.query_row(
        "WITH RECURSIVE reachable(id) AS (
             SELECT ?1
             UNION
             SELECT td.depends_on_task_id
             FROM task_dependency td
             JOIN reachable r ON td.task_id = r.id
         )
         SELECT EXISTS(SELECT 1 FROM reachable WHERE id = ?2)",
        params![depends_on_task_id, task_id],
        |r| r.get(0),
    )?;
    if creates_cycle {
        return reject("CONFLICT", "dependency cycle detected");
    }

    let inserted = db.execute(
        "INSERT OR IGNORE INTO task_dependency(task_id,depends_on_task_id,required_rev,kind) VALUES (?1,?2,?3,?4)",
        params![task_id, depends_on_task_id, req_rev, kind.as_str()],
    )?;
    if inserted == 1 {
        event(db, "task.dependency_added", task_id)?;
    }
    Ok(json!({
        "task_id": task_id,
        "depends_on_task_id": depends_on_task_id,
        "required_rev": req_rev,
        "kind": kind,
    }))
}

pub fn fan_out(db: &Connection, name: &str, tasks: &[FanOutTask]) -> Result<Value> {
    validate_text(name)?;
    let (_, _, max_fan_out) = config_row(db)?;
    require(
        !tasks.is_empty(),
        "INVALID_REQUEST",
        "fan-out requires at least one task",
    )?;
    require(
        tasks.len() as i64 <= max_fan_out,
        "CAPACITY",
        "fan-out exceeds max_fan_out bound",
    )?;
    let has_objective: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM objective WHERE id=1)",
        [],
        |r| r.get(0),
    )?;
    require(has_objective, "CONFLICT", "open an objective first")?;

    db.execute(
        "INSERT INTO task_group(objective_id, name, max_tasks) VALUES (1, ?1, ?2)",
        params![name, tasks.len() as i64],
    )?;
    let group_id = db.last_insert_rowid();
    let mut created = Vec::with_capacity(tasks.len());
    for spec in tasks {
        let task_id = create_task(db, &spec.brief, &spec.criterion)?;
        db.execute(
            "INSERT INTO task_group_member(group_id, task_id, required) VALUES (?1, ?2, ?3)",
            params![group_id, task_id, i64::from(spec.required)],
        )?;
        created.push(json!({
            "task_id": task_id,
            "task_rev": 1,
            "required": spec.required,
            "state": "ready",
        }));
    }
    event(db, "group.created", group_id)?;
    Ok(json!({
        "group_id": group_id,
        "name": name,
        "tasks": created,
    }))
}

pub fn group_status(db: &Connection, group_id: i64) -> Result<Value> {
    let name: Option<String> = db
        .query_row("SELECT name FROM task_group WHERE id=?1", [group_id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(name) = name else {
        return reject("NOT_FOUND", "unknown task group");
    };
    let mut stmt = db.prepare_cached(
        "SELECT m.task_id, m.required, t.revision, t.state, a.id, d.final_report_id,
                (v.report_id IS NOT NULL) AS accepted
         FROM task_group_member m
         JOIN task t ON t.id=m.task_id
         LEFT JOIN attempt a ON a.id=(SELECT MAX(id) FROM attempt WHERE task_id=t.id)
         LEFT JOIN delegation d ON d.attempt_id=a.id
         LEFT JOIN review v ON v.report_id=d.final_report_id
         WHERE m.group_id=?1
         ORDER BY m.task_id",
    )?;
    let rows = stmt
        .query_map([group_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, bool>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut members = Vec::with_capacity(rows.len());
    let mut pending_required = Vec::new();
    let mut failed_required = Vec::new();
    let mut failed_optional = Vec::new();
    let mut report_ids = Vec::new();

    for (task_id, required, rev, state, attempt_id, final_report_id, accepted) in rows {
        let terminal_fail = state == "failed" || state == "cancelled";
        let reported_done =
            (state == "reported" || state == "accepted") && final_report_id.is_some();
        if let Some(rid) = final_report_id {
            report_ids.push(rid);
        }
        if required {
            if terminal_fail {
                failed_required.push(task_id);
            } else if !reported_done {
                pending_required.push(task_id);
            }
        } else if terminal_fail {
            failed_optional.push(task_id);
        }
        members.push(json!({
            "task_id": task_id,
            "revision": rev,
            "state": state,
            "required": required,
            "attempt_id": attempt_id,
            "final_report_id": final_report_id,
            "accepted": accepted,
        }));
    }

    let blocked = !failed_required.is_empty();
    let satisfied = !blocked && pending_required.is_empty();
    Ok(json!({
        "group_id": group_id,
        "name": name,
        "satisfied": satisfied,
        "blocked": blocked,
        "pending_required_task_ids": pending_required,
        "failed_required_task_ids": failed_required,
        "failed_optional_task_ids": failed_optional,
        "report_ids": report_ids,
        "members": members,
    }))
}

pub fn begin_handoff(db: &Connection, spec: AssignmentSpec<'_>, timeout_ms: u64) -> Result<Value> {
    let attempt_id = admit_assignment(db, spec)?;
    let deadline_ms = now_ms().saturating_add(i64::try_from(timeout_ms).unwrap_or(i64::MAX));
    db.execute(
        "INSERT INTO handoff_wait(attempt_id, deadline_ms, state) VALUES (?1, ?2, 'waiting')",
        params![attempt_id, deadline_ms],
    )?;
    let wait_id = db.last_insert_rowid();
    event(db, "handoff.waiting", wait_id)?;
    Ok(json!({
        "wait_id": wait_id,
        "attempt_id": attempt_id,
        "attempt_state": "queued",
        "wait_state": "waiting",
        "deadline_ms": deadline_ms,
    }))
}

pub fn settle_wait_on_report(db: &Connection, attempt_id: i64) -> Result<()> {
    let mut stmt =
        db.prepare_cached("SELECT id FROM handoff_wait WHERE attempt_id=?1 AND state='waiting'")?;
    let ids = stmt
        .query_map([attempt_id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for wait_id in ids {
        if db.execute(
            "UPDATE handoff_wait SET state='satisfied', reason='final_report_submitted' WHERE id=?1 AND state='waiting'",
            [wait_id],
        )? == 1
        {
            event(db, "handoff.satisfied", wait_id)?;
        }
    }
    Ok(())
}

pub fn cancel_waits_for_attempt(db: &Connection, attempt_id: i64, reason: &str) -> Result<()> {
    let mut stmt =
        db.prepare_cached("SELECT id FROM handoff_wait WHERE attempt_id=?1 AND state='waiting'")?;
    let ids = stmt
        .query_map([attempt_id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for wait_id in ids {
        if db.execute(
            "UPDATE handoff_wait SET state='cancelled', reason=?2 WHERE id=?1 AND state='waiting'",
            params![wait_id, reason],
        )? == 1
        {
            event(db, "handoff.cancelled", wait_id)?;
        }
    }
    Ok(())
}

struct HandoffRow {
    attempt_id: i64,
    deadline_ms: i64,
    wait_state: String,
    reason: Option<String>,
    attempt_state: String,
    final_report_id: Option<i64>,
}

pub fn poll_handoff(db: &Connection, wait_id: i64) -> Result<Value> {
    let row = db
        .query_row(
            "SELECT w.attempt_id, w.deadline_ms, w.state, w.reason, a.state, d.final_report_id
             FROM handoff_wait w
             JOIN attempt a ON a.id=w.attempt_id
             LEFT JOIN delegation d ON d.attempt_id=a.id
             WHERE w.id=?1",
            [wait_id],
            |r| {
                Ok(HandoffRow {
                    attempt_id: r.get(0)?,
                    deadline_ms: r.get(1)?,
                    wait_state: r.get(2)?,
                    reason: r.get(3)?,
                    attempt_state: r.get(4)?,
                    final_report_id: r.get(5)?,
                })
            },
        )
        .optional()?;
    let Some(HandoffRow {
        attempt_id,
        deadline_ms,
        mut wait_state,
        mut reason,
        attempt_state,
        final_report_id,
    }) = row
    else {
        return reject("NOT_FOUND", "unknown handoff wait");
    };
    if wait_state == "waiting" && now_ms() >= deadline_ms {
        if db.execute(
            "UPDATE handoff_wait SET state='timed_out', reason='deadline_expired' WHERE id=?1 AND state='waiting'",
            [wait_id],
        )? == 1
        {
            event(db, "handoff.timed_out", wait_id)?;
        }
        wait_state = "timed_out".into();
        reason = Some("deadline_expired".into());
    }
    Ok(json!({
        "wait_id": wait_id,
        "attempt_id": attempt_id,
        "wait_state": wait_state,
        "attempt_state": attempt_state,
        "final_report_id": final_report_id,
        "reason": reason,
    }))
}

pub fn supervisor_briefing(db: &Connection, continuation_scope: bool) -> Result<Value> {
    let obj = objective(db).ok();
    let sched = status(db)?;
    let mut task_stmt = db.prepare_cached(
        "SELECT t.id, t.revision, t.state, t.brief, t.criterion, a.id, a.state,
                CASE WHEN a.task_rev=t.revision THEN a.id END
         FROM task t
         LEFT JOIN attempt a ON a.id=(SELECT MAX(id) FROM attempt WHERE task_id=t.id)
         ORDER BY t.id ASC LIMIT 50",
    )?;
    let tasks = task_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<i64>>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(task_stmt);

    let mut task_values = Vec::with_capacity(tasks.len());
    for (tid, rev, state, brief, criterion, att_id, att_state, current_attempt) in tasks {
        let mut dep_stmt = db.prepare_cached(
            "SELECT depends_on_task_id, required_rev, kind FROM task_dependency WHERE task_id=?1 ORDER BY depends_on_task_id",
        )?;
        let deps = dep_stmt
            .query_map([tid], |r| {
                Ok(json!({
                    "depends_on_task_id": r.get::<_, i64>(0)?,
                    "required_rev": r.get::<_, i64>(1)?,
                    "kind": r.get::<_, String>(2)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let verification = match current_attempt {
            Some(aid) => Some(crate::verification::status_for_attempt(db, aid, None)?),
            None => None,
        };
        task_values.push(json!({
            "task_id": tid,
            "revision": rev,
            "state": state,
            "brief": brief,
            "criterion": criterion,
            "latest_attempt_id": att_id,
            "latest_attempt_state": att_state,
            "verification": verification,
            "dependencies": deps,
        }));
    }

    let mut wait_stmt = db.prepare_cached(
        "SELECT id, attempt_id, deadline_ms FROM handoff_wait WHERE state='waiting' ORDER BY id ASC LIMIT 20",
    )?;
    let pending_waits = wait_stmt
        .query_map([], |r| {
            Ok(json!({
                "wait_id": r.get::<_, i64>(0)?,
                "attempt_id": r.get::<_, i64>(1)?,
                "deadline_ms": r.get::<_, i64>(2)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut rep_stmt = db.prepare_cached(
        "SELECT r.id, r.attempt_id, a.task_id, r.kind, r.summary
         FROM report r
         JOIN attempt a ON a.id=r.attempt_id
         ORDER BY r.id DESC LIMIT 20",
    )?;
    let mut report_rows = rep_stmt.query([])?;
    let mut recent_reports = Vec::new();
    while let Some(row) = report_rows.next()? {
        let id: i64 = row.get(0)?;
        let kind: String = row.get(3)?;
        let disposition = crate::operator_lifecycle::report_disposition(db, id)?;
        recent_reports.push(json!({
            "report_id": id,
            "attempt_id": row.get::<_, i64>(1)?,
            "task_id": row.get::<_, i64>(2)?,
            "kind": kind,
            "summary": row.get::<_, String>(4)?,
            "accepted": disposition == Some("accepted"),
            "disposition":if kind == "final" { Some(disposition.unwrap_or("pending")) } else { disposition },
        }));
    }

    let unacknowledged: i64 = db.query_row(
        "SELECT COUNT(*) FROM inbox WHERE recipient='supervisor' AND ack=0",
        [],
        |r| r.get(0),
    )?;
    let latest_inbox_id: i64 = db.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM inbox WHERE recipient='supervisor'",
        [],
        |r| r.get(0),
    )?;
    let completion_proposal = crate::operator_lifecycle::latest_completion_proposal(db)?;
    let latest_completion_decision = crate::operator_lifecycle::latest_completion_decision(db)?;
    let continuations = if continuation_scope {
        crate::supervisor_continuation::briefing(db)?
    } else {
        Vec::new()
    };

    Ok(json!({
        "objective": obj,
        "scheduler": sched,
        "tasks": task_values,
        "pending_waits": pending_waits,
        "recent_reports": recent_reports,
        "inbox_cursor": {
            "unacknowledged": unacknowledged,
            "latest_supervisor_message_id": latest_inbox_id,
        },
        "completion_proposal": completion_proposal,
        "latest_completion_decision": latest_completion_decision,
        "continuation_claim":continuations.first().filter(|w| w["state"]=="claimed").map(|w|json!({
            "continuation_id":w["claim_id"],"run_id":w["run_id"],"through_event_seq":w["through_event_seq"]
        })),
        "continuations": continuations,
    }))
}

#[cfg(test)]
mod slot_release_tests {
    use super::occupied_slots;
    use rusqlite::Connection;

    #[test]
    fn gate_waiting_reported_attempt_with_exited_run_releases_slot() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE attempt (id INTEGER PRIMARY KEY, state TEXT NOT NULL);
             CREATE TABLE agent_grant (id INTEGER PRIMARY KEY, attempt_id INTEGER);
             CREATE TABLE provider_run (id INTEGER PRIMARY KEY, grant_id INTEGER, role TEXT, state TEXT);
             CREATE TABLE effect (id INTEGER PRIMARY KEY, attempt_id INTEGER, state TEXT);
             INSERT INTO attempt VALUES (1, 'reported'), (2, 'active');
             INSERT INTO agent_grant VALUES (10, 1), (20, 2);
             INSERT INTO provider_run VALUES (100, 10, 'worker', 'exited'), (200, 20, 'worker', 'ready');",
        )
        .unwrap();

        // Only attempt 2 ('active') holds a slot; attempt 1 ('reported' + 'exited') released it.
        assert_eq!(occupied_slots(&db).unwrap(), 1);

        // Once attempt 2 finishes reporting and exits while waiting on verify/integrate/race, slots drop to 0.
        db.execute_batch(
            "UPDATE attempt SET state='reported' WHERE id=2;
             UPDATE provider_run SET state='exited' WHERE id=200;",
        )
        .unwrap();
        assert_eq!(occupied_slots(&db).unwrap(), 0);
    }
}
