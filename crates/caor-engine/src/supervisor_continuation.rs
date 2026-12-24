use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{engine::require, history::History};

pub struct WakeSource<'a> {
    pub event_seq: i64,
    pub event: WakeEvent<'a>,
}

pub struct ReportSource {
    pub report_id: i64,
    pub attempt_id: i64,
    pub task_id: i64,
    pub task_rev: i64,
    pub candidate_oid: Option<String>,
}

pub enum WakeEvent<'a> {
    Verification {
        report: ReportSource,
        operation_id: &'a str,
        outcome: &'a str,
    },
    ReportSubmitted(ReportSource),
    AttemptEnded {
        attempt_id: i64,
        task_id: i64,
        task_rev: i64,
        state: &'a str,
    },
    ReportRejected(ReportSource),
    ProposalReturned(i64),
    InterventionAnswered(i64),
    Integration {
        integration_id: i64,
        operation_id: &'a str,
        outcome: &'a str,
        combined_oid: Option<&'a str>,
    },
}

pub fn record_wake(db: &Connection, source: WakeSource<'_>) -> Result<i64> {
    let history = History::load(db)?;
    let intervention_id = match &source.event {
        WakeEvent::InterventionAnswered(id) => Some(*id),
        _ => None,
    };
    let integration_id = match &source.event {
        WakeEvent::Integration { integration_id, .. } => Some(*integration_id),
        _ => None,
    };
    let (kind, disposition, report, proposal_id, operation_id, outcome, ended, direct_candidate) =
        match source.event {
            WakeEvent::InterventionAnswered(_) => (
                "intervention.answered",
                "answered",
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            WakeEvent::Verification {
                report,
                operation_id,
                outcome,
            } => (
                "git.operation_settled",
                crate::verification::outcome_status(outcome),
                Some(report),
                None,
                Some(operation_id),
                Some(outcome),
                None,
                None,
            ),
            WakeEvent::Integration {
                operation_id,
                outcome,
                combined_oid,
                ..
            } => (
                "integration.settled",
                outcome,
                None,
                None,
                Some(operation_id),
                Some(outcome),
                None,
                combined_oid,
            ),
            WakeEvent::ReportSubmitted(report) => (
                "report.submitted",
                "reported",
                Some(report),
                None,
                None,
                None,
                None,
                None,
            ),
            WakeEvent::AttemptEnded {
                attempt_id,
                task_id,
                task_rev,
                state,
            } => (
                "assignment.ended_without_report",
                state,
                None,
                None,
                None,
                None,
                Some((attempt_id, task_id, task_rev)),
                None,
            ),
            WakeEvent::ReportRejected(report) => (
                "review.rejected",
                "rejected",
                Some(report),
                None,
                None,
                None,
                None,
                None,
            ),
            WakeEvent::ProposalReturned(proposal) => (
                "objective.changes_requested",
                "changes_requested",
                None,
                Some(proposal),
                None,
                None,
                None,
                None,
            ),
        };
    let report_id = report.as_ref().map(|r| r.report_id);
    let attempt_id = report.as_ref().map(|r| r.attempt_id).or(ended.map(|e| e.0));
    let task_id = report.as_ref().map(|r| r.task_id).or(ended.map(|e| e.1));
    let task_rev = report.as_ref().map(|r| r.task_rev).or(ended.map(|e| e.2));
    let candidate_oid = report
        .as_ref()
        .and_then(|r| r.candidate_oid.as_deref())
        .or(direct_candidate);
    let bindings = params![
        history.id.generation,
        source.event_seq,
        kind,
        disposition,
        report_id,
        proposal_id,
        operation_id,
        outcome,
        attempt_id,
        task_id,
        task_rev,
        candidate_oid,
        intervention_id,
        integration_id
    ];
    let id = db
        .query_row(
            "INSERT INTO supervisor_continuation (
                 generation,event_seq,kind,disposition,report_id,proposal_id,attempt_id,
                 task_id,task_rev,candidate_oid,operation_id,verification_outcome,intervention_id,integration_id
             )
             SELECT e.generation,e.seq,e.kind,?4,?5,?6,?9,?10,?11,?12,?7,?8,?13,?14
             FROM event e JOIN history h ON h.generation=e.generation AND h.mode='active'
             WHERE e.generation=?1 AND e.seq=?2 AND e.kind=?3 AND e.operation_id IS ?7
               AND e.entity_id=coalesce(?14,?13,?6,
                  (SELECT worktree_id FROM verification_seal WHERE operation_id=?7),?5,?9)
             ON CONFLICT(generation,event_seq) DO NOTHING
             RETURNING id",
            bindings,
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = id {
        return Ok(id);
    }
    Ok(db.query_row(
        "SELECT id FROM supervisor_continuation
         WHERE generation=?1 AND event_seq=?2 AND kind=?3 AND disposition=?4 AND report_id IS ?5
           AND proposal_id IS ?6 AND operation_id IS ?7 AND verification_outcome IS ?8
           AND attempt_id IS ?9 AND task_id IS ?10 AND task_rev IS ?11 AND candidate_oid IS ?12
           AND intervention_id IS ?13 AND integration_id IS ?14",
        bindings,
        |row| row.get(0),
    )?)
}

/// Resolve the exact final candidate before settlement can update the worktree projection.
pub fn combine_report(
    db: &Connection,
    report_id: i64,
    commit_oid: &str,
) -> Result<Option<ReportSource>> {
    Ok(db
        .query_row(
            "SELECT r.id,a.id,a.task_id,a.task_rev,c.commit_oid
             FROM report r
             JOIN attempt a ON a.id=r.attempt_id AND a.state='reported' AND a.cancel_requested=0
             JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
             JOIN delegation d ON d.attempt_id=a.id AND d.final_report_id=r.id
             JOIN report_candidate c ON c.report_id=r.id AND c.commit_oid=?2
             JOIN history h ON h.generation=c.generation AND h.mode='active'
             WHERE r.id=?1 AND r.kind='final'
               AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id)
               AND NOT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')",
            params![report_id, commit_oid],
            |row| {
                Ok(ReportSource {
                    report_id: row.get(0)?,
                    attempt_id: row.get(1)?,
                    task_id: row.get(2)?,
                    task_rev: row.get(3)?,
                    candidate_oid: row.get(4)?,
                })
            },
        )
        .optional()?)
}

pub fn verification_report(db: &Connection, operation_id: &str) -> Result<Option<ReportSource>> {
    Ok(db
        .query_row(
            "SELECT r.id,s.attempt_id,s.task_id,s.task_rev,s.commit_oid FROM verification_seal s
         JOIN history h ON h.generation=s.generation AND h.mode='active'
         JOIN attempt a ON a.id=s.attempt_id AND a.state='reported' AND a.cancel_requested=0
         JOIN task t ON t.id=s.task_id AND t.revision=s.task_rev
         JOIN delegation d ON d.attempt_id=a.id
         JOIN report r ON r.id=d.final_report_id AND r.attempt_id=a.id AND r.kind='final'
         JOIN report_candidate c ON c.report_id=r.id AND c.generation=s.generation
           AND c.worktree_id=s.worktree_id AND c.commit_oid=s.commit_oid
         JOIN git_worktree w ON w.id=c.worktree_id AND w.candidate_oid=c.commit_oid
         JOIN managed_worktree m ON m.worktree_id=w.id AND m.owner_attempt_id=a.id
           AND m.owner_generation=s.generation
         LEFT JOIN automatic_verification q ON q.report_id=r.id
         WHERE s.operation_id=?1 AND (q.report_id IS NULL OR q.profile=s.profile)
           AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id)
           AND NOT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')",
            [operation_id],
            |row| {
                Ok(ReportSource {
                    report_id: row.get(0)?,
                    attempt_id: row.get(1)?,
                    task_id: row.get(2)?,
                    task_rev: row.get(3)?,
                    candidate_oid: row.get(4)?,
                })
            },
        )
        .optional()?)
}

const STALE_SCOPE: &str = "(
           NOT EXISTS(SELECT 1 FROM history h WHERE h.generation=w.generation AND h.mode='active')
           OR EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')
           OR (w.intervention_id IS NOT NULL AND NOT EXISTS (
               SELECT 1 FROM intervention i WHERE i.id=w.intervention_id AND i.generation=w.generation
               AND i.objective_id=w.objective_id AND i.attempt_id IS NULL AND i.choice_id IS NOT NULL))
           OR (w.kind='assignment.ended_without_report' AND NOT EXISTS (
               SELECT 1 FROM attempt a JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
               JOIN attempt_identity ai ON ai.attempt_id=a.id AND ai.origin_generation=w.generation
               WHERE a.id=w.attempt_id AND a.state=w.disposition AND t.objective_id=w.objective_id))
           OR (w.report_id IS NOT NULL AND NOT EXISTS (
               SELECT 1 FROM attempt a JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
               JOIN attempt_identity ai ON ai.attempt_id=a.id AND ai.origin_generation=w.generation
               JOIN delegation d ON d.attempt_id=a.id AND d.final_report_id=w.report_id
               LEFT JOIN report_candidate c ON c.report_id=w.report_id
               LEFT JOIN git_worktree g ON g.id=c.worktree_id
               WHERE a.id=w.attempt_id AND a.state='reported' AND t.objective_id=w.objective_id
                 AND c.commit_oid IS w.candidate_oid
                 AND (w.candidate_oid IS NULL OR g.candidate_oid IS w.candidate_oid)
                 AND (w.kind='review.rejected' OR NOT EXISTS (
                     SELECT 1 FROM report_rejection WHERE report_id=w.report_id))))
           OR (w.proposal_id IS NOT NULL AND (
               w.proposal_id<>(SELECT MAX(id) FROM completion_proposal WHERE objective_id=w.objective_id)
               OR EXISTS(
                   SELECT 1 FROM completion_evidence ce JOIN report r ON r.id=ce.report_id
                   JOIN attempt a ON a.id=r.attempt_id JOIN task t ON t.id=a.task_id
                   JOIN attempt_identity ai ON ai.attempt_id=a.id
                   LEFT JOIN report_candidate c ON c.report_id=r.id
                   LEFT JOIN git_worktree g ON g.id=c.worktree_id
                   WHERE ce.proposal_id=w.proposal_id AND
                      (t.revision<>a.task_rev OR ai.origin_generation<>w.generation
                       OR (c.commit_oid IS NOT NULL AND g.candidate_oid IS NOT c.commit_oid)
                       OR NOT EXISTS(SELECT 1 FROM delegation d WHERE d.attempt_id=a.id AND d.final_report_id=r.id)
                       OR EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id))))))";

/// Retire pending sources whose scope has changed. In-flight attempts to act on a
/// continuation retain their evidence and require their own lifecycle handling.
pub fn supersede_stale(db: &Connection) -> Result<()> {
    db.execute(
        &format!(
            "UPDATE supervisor_continuation AS w SET state='superseded'
         WHERE state='pending' AND {STALE_SCOPE}"
        ),
        [],
    )?;
    Ok(())
}

pub fn require_vacant(db: &Connection) -> Result<()> {
    require(
        crate::recovery::supervisor_hold(db)?.is_none(),
        "CAPACITY",
        "Supervisor authority or run is still held",
    )
}

pub fn claim(db: &Connection, id: i64, provider: crate::protocol::ProviderId) -> Result<Value> {
    require_vacant(db)?;
    supersede_stale(db)?;
    let history = History::load(db)?;
    // Keep the whole batch visible within one bounded briefing.
    let through: Option<i64> = db
        .query_row(
            "SELECT max(event_seq) FROM (
            SELECT id,event_seq FROM supervisor_continuation
            WHERE generation=?1 AND state='pending' ORDER BY event_seq LIMIT 20
         ) HAVING max(id=?2)=1",
            params![history.id.generation, id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(through) = through else {
        return crate::engine::reject(
            "CONFLICT",
            "select a pending continuation in the first briefing batch",
        );
    };
    let auto_run: Option<(i64, i64)> = db
        .query_row(
            "SELECT r.id,json_extract(p.policy,'$.limits.max_supervisor_turns')
             FROM automation_run r
             JOIN automation_policy p ON p.generation=r.generation AND p.revision=r.policy_revision
             JOIN history h ON h.generation=r.generation AND h.mode='active'
             WHERE r.generation=?1",
            [&history.id.generation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((auto_run_id, max_turns)) = auto_run {
        let updated = db.execute(
            "UPDATE automation_run SET supervisor_turns_used=supervisor_turns_used+1
             WHERE id=?1 AND supervisor_turns_used<?2",
            params![auto_run_id, max_turns],
        )?;
        require(
            updated == 1,
            "SUPERVISOR_LIMIT",
            "Supervisor turn budget exhausted",
        )?;
    }
    let grant = crate::engine::issue_grant(db, crate::protocol::GrantScope::Supervisor)?;
    let grant_id = grant["grant_id"].as_i64().context("Supervisor grant ID")?;
    let run = crate::provider_run_store::request(db, provider, grant_id, false, false)?;
    let run_id = run["run_id"].as_i64().context("Supervisor run ID")?;
    if let Some((auto_run_id, _)) = auto_run {
        db.execute(
            "INSERT INTO automation_supervisor_run(automation_run_id,provider_run_id) VALUES (?1,?2)",
            params![auto_run_id, run_id],
        )?;
    }
    db.execute(
        "UPDATE supervisor_continuation SET state='claimed',claim_id=?1,run_id=?2,through_event_seq=?3
         WHERE generation=?4 AND state='pending' AND event_seq<=?3",
        params![id,run_id,through,history.id.generation],
    )?;
    crate::engine::event(db, "supervisor.continuation_claimed", id)?;
    Ok(json!({"continuation_id":id,"run_id":run_id,"through_event_seq":through}))
}

pub fn ack(db: &Connection, id: i64, through: i64, grant: i64) -> Result<Value> {
    let changed = db.execute(
        "UPDATE supervisor_continuation AS w SET state='consumed'
         WHERE state='claimed' AND claim_id=?1 AND through_event_seq=?2 AND EXISTS(
            SELECT 1 FROM provider_run r JOIN run_identity i ON i.run_id=r.id AND i.grant_id=r.grant_id
            JOIN agent_grant g ON g.id=r.grant_id AND g.role=r.role AND g.revoked=0
            JOIN grant_identity gi ON gi.grant_id=g.id AND gi.origin_generation=i.origin_generation
            JOIN history h ON h.generation=i.origin_generation AND h.mode='active'
            JOIN provider_session s ON s.grant_id=g.id AND s.provider=r.provider AND s.profile_revision=r.profile_revision
            WHERE r.id=w.run_id AND r.role='supervisor' AND r.state='ready' AND g.id=?3
              AND g.objective_id=w.objective_id AND h.generation=w.generation
         )",
        params![id,through,grant],
    )?;
    require(
        changed > 0,
        "CONFLICT",
        "no matching bound Supervisor claim",
    )?;
    crate::engine::event(db, "supervisor.continuation_acknowledged", id)?;
    Ok(json!({"continuation_id":id,"through_event_seq":through,"consumed":changed}))
}

pub fn settle_run(db: &Connection, run: i64, uncertain: bool) -> Result<()> {
    if uncertain {
        db.execute(
            "UPDATE supervisor_continuation SET state='held' WHERE run_id=?1 AND state='claimed'",
            [run],
        )?;
        return Ok(());
    }
    let auto_requeue: Option<bool> = db
        .query_row(
            "SELECT pr.state='exited' AND pr.reason='process_exited'
                    AND r.supervisor_turns_used < json_extract(p.policy,'$.limits.max_supervisor_turns')
             FROM automation_supervisor_run b
             JOIN provider_run pr ON pr.id=b.provider_run_id
             JOIN automation_run r ON r.id=b.automation_run_id
             JOIN automation_policy p ON p.generation=r.generation AND p.revision=r.policy_revision
             WHERE b.provider_run_id=?1",
            [run],
            |row| row.get(0),
        )
        .optional()?;
    if auto_requeue == Some(false) {
        db.execute(
            "UPDATE supervisor_continuation SET state='held' WHERE run_id=?1 AND state='claimed'",
            [run],
        )?;
    } else if db.execute(
        "UPDATE supervisor_continuation SET state='pending',claim_id=NULL,run_id=NULL,through_event_seq=NULL
         WHERE run_id=?1 AND state='claimed'",
        [run],
    )? > 0
    {
        supersede_stale(db)?;
    }
    Ok(())
}

fn page(
    db: &Connection,
    after_id: i64,
    limit: i64,
    generation: Option<&str>,
    claimed: bool,
) -> Result<Vec<Value>> {
    let (scope, bindings) = if generation.is_some() {
        (
            if claimed {
                "AND generation=?3 AND state='claimed'"
            } else {
                "AND generation=?3 AND state='pending'"
            },
            params![after_id, limit, generation],
        )
    } else {
        ("", params![after_id, limit])
    };
    let current = if claimed {
        format!("NOT {STALE_SCOPE}")
    } else {
        "NULL".into()
    };
    let order = if generation.is_some() {
        "event_seq"
    } else {
        "id"
    };
    let mut stmt = db.prepare(&format!(
        "SELECT id,generation,event_seq,kind,disposition,report_id,proposal_id,attempt_id,
                task_id,task_rev,candidate_oid,operation_id,verification_outcome,state,objective_id,claim_id,run_id,through_event_seq,{current},
                (SELECT json_object('intervention_id',i.id,'question',i.question,'choice_id',i.choice_id,
                    'text',json_extract(c.value,'$.text'))
                 FROM intervention i,json_each(i.choices) c WHERE i.id=w.intervention_id
                 AND i.generation=w.generation AND i.objective_id=w.objective_id AND i.attempt_id IS NULL
                 AND json_extract(c.value,'$.id')=i.choice_id),
                integration_id
         FROM supervisor_continuation AS w
         WHERE id>?1 {scope}
         ORDER BY {order} LIMIT ?2",
    ))?;
    let items = stmt
        .query_map(bindings, |row| {
            Ok(json!({
                "continuation_id": row.get::<_, i64>(0)?,
                "generation": row.get::<_, String>(1)?,
                "event_seq": row.get::<_, i64>(2)?,
                "kind": row.get::<_, String>(3)?,
                "disposition": row.get::<_, String>(4)?,
                "report_id": row.get::<_, Option<i64>>(5)?,
                "proposal_id": row.get::<_, Option<i64>>(6)?,
                "attempt_id": row.get::<_, Option<i64>>(7)?,
                "task_id": row.get::<_, Option<i64>>(8)?,
                "task_rev": row.get::<_, Option<i64>>(9)?,
                "candidate_oid": row.get::<_, Option<String>>(10)?,
                "operation_id": row.get::<_, Option<String>>(11)?,
                "verification_outcome": row.get::<_, Option<String>>(12)?,
                "state": row.get::<_, String>(13)?,
                "objective_id": row.get::<_, i64>(14)?,
                "claim_id":row.get::<_,Option<i64>>(15)?,
                "run_id":row.get::<_,Option<i64>>(16)?,
                "through_event_seq":row.get::<_,Option<i64>>(17)?,
                "source_current":row.get::<_,Option<bool>>(18)?,
                "intervention": row
                    .get::<_, Option<String>>(19)?
                    .map(|v| {
                        serde_json::from_str::<Value>(&v).map_err(|err| {
                            rusqlite::Error::FromSqlConversionFailure(
                                19,
                                rusqlite::types::Type::Text,
                                Box::new(err),
                            )
                        })
                    })
                    .transpose()?,
                "integration_id":row.get::<_,Option<i64>>(20)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(items)
}

pub fn list(db: &Connection, after_id: i64, limit: i64) -> Result<Value> {
    require(
        after_id >= 0 && (1..=100).contains(&limit),
        "INVALID_REQUEST",
        "expected a nonnegative cursor and a page size of 1–100",
    )?;
    let items = page(db, after_id, limit, None, false)?;
    let next = items
        .last()
        .and_then(|item| item["continuation_id"].as_i64())
        .unwrap_or(after_id);
    Ok(json!({"items":items,"next_after_id":next}))
}

pub fn briefing(db: &Connection) -> Result<Vec<Value>> {
    let history = History::load(db)?;
    if history.mode != "active" || crate::operator_lifecycle::objective_is_completed(db)? {
        return Ok(Vec::new());
    }
    let claimed = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM supervisor_continuation WHERE generation=?1 AND state='claimed')",
        [&history.id.generation],
        |r| r.get(0),
    )?;
    page(db, 0, 20, Some(&history.id.generation), claimed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::Engine, history};

    #[test]
    fn repeated_source_reuses_the_row_even_after_event_retention() {
        let mut db = Connection::open_in_memory().unwrap();
        Engine::migrate(&mut db).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch(
            "INSERT INTO objective VALUES(1,'fixture','done');
             INSERT INTO completion_proposal VALUES(1,1,'returned'),(2,1,'other');",
        )
        .unwrap();
        let event_seq = history::event_seq(&tx, "objective.changes_requested", 1).unwrap();
        let record = |proposal| {
            record_wake(
                &tx,
                WakeSource {
                    event_seq,
                    event: WakeEvent::ProposalReturned(proposal),
                },
            )
        };
        let id = record(1).unwrap();
        assert_eq!(record(1).unwrap(), id);
        tx.execute("DELETE FROM event WHERE seq=?1", [event_seq])
            .unwrap();
        assert_eq!(record(1).unwrap(), id);
        assert!(record(2).is_err());
        assert_eq!(
            list(&tx, 0, 20).unwrap()["items"].as_array().unwrap().len(),
            1
        );
        tx.commit().unwrap();
    }
}
