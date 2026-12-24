use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::engine::{event, reject, require};
use crate::protocol::{GrantScope, ProviderId};
use crate::provider_catalog::{CODEX_TRUSTED_PROFILE, OMP_PROFILE};
use crate::scheduler::{AdmissionBlocker, AdmissionId};

fn launch_scope_blocker(
    db: &Connection,
    attempt_id: i64,
    task_rev: i64,
    resource_id: Option<&str>,
    provider: Option<ProviderId>,
) -> Result<Option<AdmissionBlocker>> {
    let scope: Option<(bool, bool, Option<i64>)> = db
        .query_row(
            "SELECT a.task_rev=?2 AND a.state='queued' AND a.cancel_requested=0
             AND e.state='pending' AND e.activation_backend='native'
             AND (?3 IS NULL OR e.native_provider IS ?3),
             (a.scope_kind='read_only' AND ?4 IS NULL) OR
               (a.scope_kind='worktree' AND EXISTS(
                SELECT 1 FROM managed_writer_ready w WHERE w.attempt_id=a.id
                AND w.worktree_path=a.worktree_path AND w.resource_id=?4)),
             (SELECT w.id FROM git_worktree w WHERE w.worktree_path=a.worktree_path)
         FROM attempt a JOIN effect e ON e.attempt_id=a.id WHERE a.id=?1",
            params![
                attempt_id,
                task_rev,
                provider.map(ProviderId::name),
                resource_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(match scope {
        Some((true, true, _)) => None,
        Some((true, false, worktree)) => {
            let blocker = AdmissionBlocker::new(
                "WORKTREE_HOLD",
                "managed writer requires a settled worktree owned by its attempt",
            );
            Some(if let Some(id) = worktree {
                blocker.related(AdmissionId::Record(id))
            } else {
                blocker
            })
        }
        _ => Some(
            AdmissionBlocker::new(
                "LAUNCH_SCOPE_CHANGED",
                "review the current queued assignment and worktree ownership",
            )
            .related(AdmissionId::Record(attempt_id)),
        ),
    })
}

fn previous_run_blocker(db: &Connection, attempt_id: i64) -> Result<Option<AdmissionBlocker>> {
    let run: Option<i64> = db
        .query_row(
            "SELECT r.id FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
         WHERE g.attempt_id=?1 ORDER BY r.id LIMIT 1",
            [attempt_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(run.map(|id| {
        AdmissionBlocker::new("CONFLICT", "this attempt already has a provider run")
            .related(AdmissionId::Record(id))
    }))
}

pub fn worker_launch_blockers(
    db: &Connection,
    attempt_id: i64,
    task_rev: i64,
    resource_id: Option<&str>,
) -> Result<Vec<AdmissionBlocker>> {
    let mut blockers: Vec<_> = launch_scope_blocker(db, attempt_id, task_rev, resource_id, None)?
        .into_iter()
        .collect();
    blockers.extend(previous_run_blocker(db, attempt_id)?);
    Ok(blockers)
}

/// The Operator command transaction owns both the grant and the launch receipt.
/// The native process is started later by the existing provider supervisor.
pub fn request_worker(
    db: &Connection,
    provider: ProviderId,
    attempt_id: i64,
    task_rev: i64,
    resource_id: Option<&str>,
    trusted_native: bool,
) -> Result<Value> {
    // A changed resource and other scope changes share the established wire error.
    require(
        launch_scope_blocker(db, attempt_id, task_rev, resource_id, Some(provider))?.is_none(),
        "LAUNCH_SCOPE_CHANGED",
        "review the current queued assignment and worktree ownership",
    )?;
    if let Some(blocker) = previous_run_blocker(db, attempt_id)? {
        return blocker.reject();
    }
    let grant = crate::engine::issue_grant(
        db,
        GrantScope::Worker {
            attempt_id,
            task_rev,
        },
    )?;
    let grant_id = grant["grant_id"].as_i64().context("Worker grant ID")?;
    request(db, provider, grant_id, false, trusted_native)
}

pub fn request(
    db: &Connection,
    provider: ProviderId,
    grant_id: i64,
    read_only_omp_rehearsal: bool,
    trusted_native: bool,
) -> Result<Value> {
    require(
        !trusted_native || provider == ProviderId::Codex,
        "PROVIDER_UNVERIFIED",
        "this provider does not implement the Trusted Native profile",
    )?;
    let (provider_str, profile_rev) = match provider {
        ProviderId::Omp => ("omp", OMP_PROFILE),
        ProviderId::Codex if trusted_native => ("codex", CODEX_TRUSTED_PROFILE),
        ProviderId::Codex => ("codex", "codex-app-server-v1"),
        ProviderId::Antigravity => ("antigravity", "antigravity-acp-v1"),
        ProviderId::Claude if trusted_native => {
            ("claude", crate::provider_catalog::CLAUDE_TRUSTED_PROFILE)
        }
        ProviderId::Claude => ("claude", "claude-code-v1"),
    };
    let role: Option<String> = db
        .query_row(
            "SELECT g.role FROM agent_grant g LEFT JOIN attempt a ON a.id=g.attempt_id
         LEFT JOIN task t ON t.id=a.task_id
         WHERE g.id=?1 AND g.revoked=0
           AND NOT EXISTS (SELECT 1 FROM provider_session WHERE grant_id=g.id)
           AND (g.role='supervisor' OR (a.task_rev=g.task_rev
                AND t.revision=g.task_rev AND t.objective_id=g.objective_id AND a.state='queued' AND EXISTS(
                SELECT 1 FROM effect WHERE attempt_id=a.id AND state='pending' AND activation_backend='native'
                AND (native_provider IS NULL OR native_provider=?2))))",
            params![grant_id, provider_str],
            |row| row.get(0),
        )
        .optional()?;
    let Some(role) = role else {
        return reject(
            "GRANT_DENIED",
            "a fresh grant for the current role and a matching queued native attempt is required",
        );
    };
    if role == "supervisor" {
        require(
            crate::recovery::supervisor_hold(db)?
                .is_none_or(|hold| hold.is_unbound_grant(grant_id)),
            "CAPACITY",
            "this role has an occupied provider slot or this grant has already been used",
        )?;
    }
    if role == "worker" && !(read_only_omp_rehearsal && provider == ProviderId::Omp) {
        let attempt: i64 = db.query_row(
            "SELECT attempt_id FROM agent_grant WHERE id=?1",
            [grant_id],
            |r| r.get(0),
        )?;
        crate::git_operations::worker_worktree_scope(db, attempt)?;
    }
    let inserted = db.execute(
        "INSERT INTO provider_run(grant_id,role,provider,profile_revision,state)
         VALUES (?1,?2,?3,?4,'requested') ON CONFLICT DO NOTHING",
        params![grant_id, role, provider_str, profile_rev],
    )?;
    require(
        inserted == 1,
        "CAPACITY",
        "this role has an occupied provider slot or this grant has already been used",
    )?;
    let id = db.last_insert_rowid();
    event(db, "provider.requested", id)?;
    inspect(db, id)
}

pub fn inspect(db: &Connection, id: i64) -> Result<Value> {
    db.query_row(
        "SELECT r.grant_id,r.role,r.provider,r.profile_revision,r.state,r.reason,r.exit_code,g.attempt_id,s.session_id,r.scope_verified,i.stable_id,i.origin_generation,r.reported_model,s.cli_version
         FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
         JOIN run_identity i ON i.run_id=r.id LEFT JOIN provider_session s ON s.grant_id=r.grant_id WHERE r.id=?1",
        [id], |row| Ok(json!({
            "run_id":id,"grant_id":row.get::<_,i64>(0)?,"role":row.get::<_,String>(1)?,
            "provider":row.get::<_,String>(2)?,"profile_revision":row.get::<_,String>(3)?,
            "state":row.get::<_,String>(4)?,"reason":row.get::<_,Option<String>>(5)?,
            "exit_code":row.get::<_,Option<i32>>(6)?,"attempt_id":row.get::<_,Option<i64>>(7)?,
            "session_id":row.get::<_,Option<String>>(8)?,"scope_verified":row.get::<_,bool>(9)?,"stable_id":row.get::<_,String>(10)?,"origin_generation":row.get::<_,String>(11)?,"reported_model":row.get::<_,Option<String>>(12)?,"cli_version":row.get::<_,Option<String>>(13)?.filter(|v| v != "unobserved"),
        })),
    ).optional()?.map_or_else(|| reject("NOT_FOUND", "unknown provider run"), Ok)
}

pub fn request_stop(db: &Connection, id: i64) -> Result<Value> {
    let run = inspect(db, id)?;
    match run["state"].as_str() {
        Some("requested") => finish(db, id, "exited", "cancelled_before_spawn", None)?,
        Some("starting" | "ready") => {
            db.execute(
                "UPDATE provider_run SET state='stopping',reason='operator_stop' WHERE id=?1",
                [id],
            )?;
            revoke(db, id)?;
            event(db, "provider.stopping", id)?;
        }
        Some("uncertain") => {
            return reject(
                "OWNERSHIP_UNPROVEN",
                "provider handle is unavailable; keep the reservation",
            );
        }
        _ => {}
    }
    inspect(db, id)
}

pub fn revoke(db: &Connection, id: i64) -> Result<()> {
    let grant = db.query_row(
        "SELECT grant_id FROM provider_run WHERE id=?1",
        [id],
        |row| row.get::<_, i64>(0),
    )?;
    if db.execute(
        "UPDATE agent_grant SET revoked=1 WHERE id=?1 AND revoked=0",
        [grant],
    )? != 0
    {
        event(db, "grant.revoked", grant)?;
    }
    Ok(())
}

pub fn finish(
    db: &Connection,
    id: i64,
    state: &str,
    reason: &str,
    code: Option<i32>,
) -> Result<()> {
    let count = db.execute(
        "UPDATE provider_run SET state=?2,reason=?3,exit_code=?4 WHERE id=?1
         AND state IN ('requested','starting','ready','stopping')",
        params![id, state, reason, code],
    )?;
    ensure!(
        count == 1,
        "provider run vanished or changed before settlement"
    );
    revoke(db, id)?;
    let attempt: Option<i64> = db.query_row(
        "SELECT g.attempt_id FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id WHERE r.id=?1",
        [id], |row| row.get(0),
    )?;
    if attempt.is_none() {
        crate::supervisor_continuation::settle_run(db, id, state == "uncertain")?;
    }
    if let Some(attempt) = attempt {
        if state == "uncertain" {
            db.execute(
                "UPDATE effect SET state='uncertain' WHERE attempt_id=?1
                AND activation_backend='native' AND state='claimed'",
                [attempt],
            )?;
        } else {
            db.execute(
                "UPDATE effect SET state='abandoned' WHERE attempt_id=?1
                AND activation_backend='native' AND state IN ('pending','claimed')",
                [attempt],
            )?;
            let cancel_requested: Option<bool> = db
                .query_row(
                    "SELECT cancel_requested FROM attempt WHERE id=?1 AND state IN ('queued','active','cancelling') AND EXISTS (SELECT 1 FROM effect WHERE attempt_id=?1 AND activation_backend='native')",
                    [attempt],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(cancelled) = cancel_requested {
                let next_state = if cancelled { "cancelled" } else { "failed" };
                if db.execute(
                    "UPDATE attempt SET state=?2 WHERE id=?1 AND state IN ('queued','active','cancelling')",
                    params![attempt, next_state],
                )? == 1
                {
                    db.execute("UPDATE task SET state=?2 WHERE id=(SELECT task_id FROM attempt WHERE id=?1)", params![attempt, next_state])?;
                    crate::scheduler::cancel_waits_for_attempt(db, attempt, reason)?;
                    event(db, "assignment.ended_without_report", attempt)?;
                    let auto_task: Option<(i64, i64)> = db
                        .query_row(
                            "SELECT a.task_id,a.task_rev FROM attempt a
                             JOIN automation_task_revision s ON s.task_id=a.task_id AND s.task_rev=a.task_rev
                             WHERE a.id=?1",
                            [attempt],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    if let Some((task_id, task_rev)) = auto_task {
                        let seq =
                            crate::history::event_seq(db, "assignment.ended_without_report", attempt)?;
                        crate::supervisor_continuation::record_wake(
                            db,
                            crate::supervisor_continuation::WakeSource {
                                event_seq: seq,
                                event: crate::supervisor_continuation::WakeEvent::AttemptEnded {
                                    attempt_id: attempt,
                                    task_id,
                                    task_rev,
                                    state: next_state,
                                },
                            },
                        )?;
                    }
                }
            }
        }
    }
    event(
        db,
        match state {
            "exited" => "provider.exited",
            "failed" => "provider.failed",
            _ => "provider.uncertain",
        },
        id,
    )
}
