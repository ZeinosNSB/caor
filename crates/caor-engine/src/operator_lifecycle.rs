use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    engine::{event, mail, require, validate_text},
    history,
    protocol::{Actor, CompletionDelivery},
    supervisor_continuation::{self, ReportSource, WakeEvent, WakeSource},
    verification,
};

pub fn report_disposition(db: &Connection, report_id: i64) -> Result<Option<&'static str>> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM review WHERE report_id=?1),
                EXISTS(SELECT 1 FROM report_rejection WHERE report_id=?1)",
        [report_id],
        |row| {
            Ok(if row.get::<_, bool>(0)? {
                Some("accepted")
            } else if row.get::<_, bool>(1)? {
                Some("rejected")
            } else {
                None
            })
        },
    )?)
}

pub fn reject_report(
    db: &Connection,
    task_id: i64,
    task_rev: i64,
    attempt_id: i64,
    report_id: i64,
    reason: &str,
) -> Result<Value> {
    validate_text(reason)?;
    let candidate: Option<Option<String>> = db
        .query_row(
            "SELECT c.commit_oid FROM attempt a
         JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
         JOIN delegation d ON d.attempt_id=a.id
         JOIN report r ON r.id=d.final_report_id AND r.attempt_id=a.id
         LEFT JOIN report_candidate c ON c.report_id=r.id
         WHERE a.id=?1 AND r.id=?2 AND t.id=?3 AND t.revision=?4
           AND a.state='reported' AND r.kind='final'",
            params![attempt_id, report_id, task_id, task_rev],
            |row| row.get(0),
        )
        .optional()?;
    let Some(candidate_oid) = candidate else {
        return crate::engine::reject(
            "CONFLICT",
            "rejection requires the exact current final report",
        );
    };
    require(
        report_disposition(db, report_id)? != Some("accepted"),
        "CONFLICT",
        "report was already accepted",
    )?;
    let result = json!({"report_id":report_id,"disposition":"rejected","reason":reason});
    let previous: Option<String> = db
        .query_row(
            "SELECT reason FROM report_rejection WHERE report_id=?1",
            [report_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = previous {
        require(
            previous == reason,
            "CONFLICT",
            "report was rejected with a different reason",
        )?;
        return Ok(result);
    }

    let status = verification::status_for_attempt(db, attempt_id, Some(report_id))?;
    require(
        status["pending"] != true || status["verification_phase"] == "queued",
        "CONFLICT",
        "independent verification is still pending for this candidate",
    )?;
    verification::guard_review_worktree(db, attempt_id, report_id)?;
    db.execute(
        "INSERT INTO report_rejection VALUES (?1,?2)",
        params![report_id, reason],
    )?;
    let event_seq = history::event_seq(db, "review.rejected", report_id)?;
    supervisor_continuation::record_wake(
        db,
        WakeSource {
            event_seq,
            event: WakeEvent::ReportRejected(ReportSource {
                report_id,
                attempt_id,
                task_id,
                task_rev,
                candidate_oid,
            }),
        },
    )?;
    supervisor_continuation::supersede_stale(db)?;
    mail(
        db,
        attempt_id,
        Actor::Supervisor,
        "review.rejected",
        json!({"task_id":task_id,"task_rev":task_rev,"attempt_id":attempt_id,"report_id":report_id,"reason":reason}),
    )?;
    Ok(result)
}

pub fn objective_is_completed(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')",
        [],
        |r| r.get(0),
    )?)
}

pub fn proposal_blocks_supervisor(db: &Connection) -> Result<bool> {
    if objective_is_completed(db)? {
        return Ok(true);
    }
    let Some(proposal) = latest_proposal(db)? else {
        return Ok(false);
    };
    if proposal.disposition != "pending" {
        return Ok(false);
    }
    let mut stmt =
        db.prepare_cached("SELECT report_id FROM completion_evidence WHERE proposal_id=?1")?;
    let reports = stmt
        .query_map([proposal.id], |r| r.get(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    reports_are_current(db, &reports)
}

pub fn latest_completion_decision(db: &Connection) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT proposal_id,disposition,reason FROM completion_decision
             ORDER BY proposal_id DESC LIMIT 1",
            [],
            |r| {
                Ok(json!({
                    "proposal_id": r.get::<_, i64>(0)?,
                    "disposition": r.get::<_, String>(1)?,
                    "reason": r.get::<_, Option<String>>(2)?,
                }))
            },
        )
        .optional()?)
}

pub fn superseded_tasks(db: &Connection) -> Result<BTreeSet<i64>> {
    let mut superseded = crate::race::losing_tasks(db)?;
    let mut stmt = db.prepare_cached(
        "SELECT l.task_id, i.inputs_json
         FROM automation_task_lineage l
         JOIN automation_integration i ON i.id = l.integration_id
         JOIN automation_run u ON u.id = l.run_id
         JOIN task t ON t.id = l.task_id AND t.revision = l.task_rev AND t.objective_id = 1
         JOIN attempt a ON a.task_id = t.id AND a.task_rev = t.revision
           AND a.state = 'reported' AND a.cancel_requested = 0
         JOIN delegation d ON d.attempt_id = a.id
         JOIN report r ON r.id = d.final_report_id AND r.attempt_id = a.id AND r.kind = 'final'
         JOIN report_candidate c ON c.report_id = r.id AND c.attempt_id = a.id
           AND c.generation = u.generation
         JOIN git_worktree w ON w.id = c.worktree_id AND w.attempt_id = a.id
           AND w.base_oid = u.base_oid AND w.candidate_oid = c.commit_oid
         JOIN automatic_verification v ON v.report_id = r.id
           AND json_extract(v.profile, '$.argv') = json_extract(u.verifier_snapshot, '$.test_argv')
           AND json_extract(v.profile, '$.timeout_ms') IS json_extract(u.verifier_snapshot, '$.timeout_ms')
         WHERE l.kind = 'integration_fix'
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
                 AND vs.generation = u.generation AND vs.base_oid = u.base_oid
                 AND vs.commit_oid = c.commit_oid AND vs.profile = v.profile
           )",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (fix_task_id, inputs_json) = row?;
        let inputs: Vec<crate::git_integration::IntegrationInput> =
            serde_json::from_str(&inputs_json)?;
        for input in inputs {
            if input.task_id != fix_task_id {
                superseded.insert(input.task_id);
            }
        }
    }
    if superseded.is_empty() {
        return Ok(superseded);
    }
    let mut dep_stmt = db.prepare_cached(
        "SELECT task_id, depends_on_task_id FROM task_dependency WHERE kind = 'candidate_verified'",
    )?;
    let mut by_reviewer: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for row in dep_stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (reviewer_task_id, dep_task_id) = row?;
        by_reviewer
            .entry(reviewer_task_id)
            .or_default()
            .push(dep_task_id);
    }
    for (reviewer_task_id, deps) in by_reviewer {
        if !superseded.contains(&reviewer_task_id)
            && !deps.is_empty()
            && deps.iter().all(|dep| superseded.contains(dep))
        {
            superseded.insert(reviewer_task_id);
        }
    }
    Ok(superseded)
}

pub fn reports_are_current(db: &Connection, reports: &BTreeSet<i64>) -> Result<bool> {
    let superseded = superseded_tasks(db)?;
    reports_are_current_with_superseded(db, reports, &superseded)
}

fn reports_are_current_with_superseded(
    db: &Connection,
    reports: &BTreeSet<i64>,
    superseded: &BTreeSet<i64>,
) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT t.id, r.id FROM task t
         LEFT JOIN attempt a ON a.task_id=t.id AND a.task_rev=t.revision
         LEFT JOIN delegation d ON d.attempt_id=a.id
         LEFT JOIN report r ON r.id=d.final_report_id AND r.attempt_id=a.id AND r.kind='final'
             AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id)
         WHERE t.objective_id=1",
    )?;
    let mut expected = BTreeSet::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let task_id: i64 = row.get(0)?;
        if superseded.contains(&task_id) {
            continue;
        }
        let Some(report_id): Option<i64> = row.get(1)? else {
            return Ok(false);
        };
        expected.insert(report_id);
    }
    Ok(!reports.is_empty() && reports.len() <= 20 && &expected == reports)
}

fn disposition(db: &Connection, proposal_id: i64) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT COALESCE(d.disposition, CASE WHEN p.id=(SELECT MAX(id) FROM completion_proposal)
             THEN 'pending' ELSE 'superseded' END)
         FROM completion_proposal p LEFT JOIN completion_decision d ON d.proposal_id=p.id WHERE p.id=?1",
            [proposal_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn require_pending(db: &Connection, proposal_id: i64) -> Result<()> {
    require(
        disposition(db, proposal_id)?.as_deref() == Some("pending"),
        "CONFLICT",
        "decision requires the latest pending proposal",
    )
}

pub fn request_changes(db: &Connection, proposal_id: i64, reason: &str) -> Result<Value> {
    validate_text(reason)?;
    require_pending(db, proposal_id)?;
    db.execute(
        "INSERT INTO completion_decision VALUES(?1,'changes_requested',?2)",
        params![proposal_id, reason],
    )?;
    let event_seq = history::event_seq(db, "objective.changes_requested", proposal_id)?;
    supervisor_continuation::record_wake(
        db,
        WakeSource {
            event_seq,
            event: WakeEvent::ProposalReturned(proposal_id),
        },
    )?;
    supervisor_continuation::supersede_stale(db)?;
    Ok(json!({"proposal_id":proposal_id,"disposition":"changes_requested","reason":reason}))
}

struct Evidence {
    reports: BTreeSet<i64>,
    current: bool,
    writable: BTreeMap<i64, i64>,
    blockers: Vec<String>,
}

fn evidence(db: &Connection, proposal_id: i64) -> Result<Evidence> {
    let superseded = superseded_tasks(db)?;
    let mut reports = BTreeSet::new();
    let mut writable = BTreeMap::new();
    let mut reviewed = true;
    let mut stmt = db.prepare_cached(
        "SELECT r.id,a.id,a.task_id,v.report_id IS NOT NULL,
                a.scope_kind='worktree' OR a.worktree_path IS NOT NULL
                OR EXISTS(SELECT 1 FROM git_worktree w WHERE w.attempt_id=a.id)
                OR EXISTS(SELECT 1 FROM report_candidate c WHERE c.report_id=r.id)
                OR EXISTS(SELECT 1 FROM review_verification rv WHERE rv.report_id=r.id)
         FROM completion_evidence p JOIN report r ON r.id=p.report_id
         JOIN attempt a ON a.id=r.attempt_id LEFT JOIN review v ON v.report_id=r.id
         WHERE p.proposal_id=?1",
    )?;
    let mut rows = stmt.query([proposal_id])?;
    while let Some(r) = rows.next()? {
        let report = r.get(0)?;
        let task_id: i64 = r.get(2)?;
        reports.insert(report);
        reviewed &= r.get::<_, bool>(3)?;
        if r.get::<_, bool>(4)? && !superseded.contains(&task_id) {
            writable.insert(report, r.get(1)?);
        }
    }
    let current = reports_are_current_with_superseded(db, &reports, &superseded)?;
    let mut blockers = Vec::new();
    if !current {
        blockers.push("Proposal does not cover current final reports".into());
    }
    if !reviewed {
        blockers.push("All final reports must be accepted".into());
    }
    let mut pending = db.prepare_cached(
        "SELECT 'Attempt still active' WHERE EXISTS(SELECT 1 FROM attempt WHERE state IN ('queued','active','cancelling'))
         UNION ALL SELECT 'Provider run still open' WHERE EXISTS(SELECT 1 FROM provider_run WHERE state IN ('requested','starting','ready','stopping','uncertain'))
         UNION ALL SELECT 'Activation still open' WHERE EXISTS(SELECT 1 FROM effect WHERE state IN ('pending','claimed','uncertain'))
         UNION ALL SELECT 'Git operation still open' WHERE EXISTS(SELECT 1 FROM git_operation WHERE phase IN ('planned','claimed','unresolved'))
         UNION ALL SELECT 'Delivery still open' WHERE EXISTS(SELECT 1 FROM git_delivery WHERE effect_state IN ('pending','claimed','uncertain'))
         UNION ALL SELECT 'Recovery hold' WHERE EXISTS(SELECT 1 FROM recovery_hold JOIN history USING(generation) WHERE mode<>'historical')")?;
    for reason in pending.query_map([], |r| r.get::<_, String>(0))? {
        blockers.push(reason?);
    }
    Ok(Evidence {
        reports,
        current,
        writable,
        blockers,
    })
}

struct LatestProposal {
    id: i64,
    summary: String,
    disposition: String,
    reason: Option<String>,
}

fn latest_proposal(db: &Connection) -> Result<Option<LatestProposal>> {
    Ok(db
        .query_row(
            "SELECT p.id,p.summary,COALESCE(d.disposition,'pending'),d.reason
             FROM completion_proposal p LEFT JOIN completion_decision d ON d.proposal_id=p.id
             ORDER BY p.id DESC LIMIT 1",
            [],
            |r| {
                Ok(LatestProposal {
                    id: r.get(0)?,
                    summary: r.get(1)?,
                    disposition: r.get(2)?,
                    reason: r.get(3)?,
                })
            },
        )
        .optional()?)
}

pub fn latest_completion_proposal(db: &Connection) -> Result<Option<Value>> {
    let Some(LatestProposal {
        id,
        summary,
        disposition,
        reason,
    }) = latest_proposal(db)?
    else {
        return Ok(None);
    };
    let mut evidence = evidence(db, id)?;
    let mut options = Vec::new();
    for (&report, &attempt) in &evidence.writable {
        let deliveries = crate::git_delivery::completion_options(db, report, attempt, None)?;
        if deliveries.is_empty() {
            evidence
                .blockers
                .push(format!("Applied delivery required for report {report}"));
        }
        for (delivery, target, oid) in deliveries {
            options.push(json!({"report_id":report,"delivery_id":delivery,"target_ref":target,"result_oid":oid}));
        }
    }
    Ok(Some(
        json!({"proposal_id":id,"summary":summary,"report_ids":evidence.reports,
        "disposition":disposition,"reason":reason,"current":evidence.current,
        "writable_report_ids":evidence.writable.keys().collect::<Vec<_>>(),
        "approval_blockers":evidence.blockers,"delivery_options":options}),
    ))
}

pub fn approve_completion(
    db: &Connection,
    proposal_id: i64,
    deliveries: &[CompletionDelivery],
) -> Result<Value> {
    require_pending(db, proposal_id)?;
    let mut evidence = evidence(db, proposal_id)?;
    require(
        evidence.blockers.is_empty(),
        "CONFLICT",
        "proposal evidence is stale, unreviewed or work remains open",
    )?;
    require(
        evidence.writable.len() == deliveries.len(),
        "CONFLICT",
        "provide one applied delivery per writable report",
    )?;
    let mut selected = Vec::new();
    for choice in deliveries {
        let Some(attempt) = evidence.writable.remove(&choice.report_id) else {
            return crate::engine::reject("CONFLICT", "unexpected or duplicate report selection");
        };
        let oid = crate::git_delivery::applied_completion_delivery(
            db,
            choice.report_id,
            attempt,
            choice.delivery_id,
        )?;
        selected.push((choice, oid));
    }
    db.execute(
        "INSERT INTO completion_decision VALUES(?1,'approved',NULL)",
        [proposal_id],
    )?;
    for (choice, oid) in selected {
        db.execute(
            "INSERT INTO completion_delivery VALUES(?1,?2,?3,?4)",
            params![proposal_id, choice.report_id, choice.delivery_id, oid],
        )?;
    }
    db.execute("UPDATE agent_grant SET revoked=1 WHERE revoked=0", [])?;
    event(db, "objective.completed", proposal_id)?;
    supervisor_continuation::supersede_stale(db)?;
    Ok(
        json!({"proposal_id":proposal_id,"disposition":"approved","state":"completed","deliveries":deliveries}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;

    #[test]
    fn valid_pending_proposal_blocks_supervisor_but_returned_and_stale_do_not() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::initialize(root.path()).unwrap();
        let db = engine.connect().unwrap();
        db.execute_batch(
            "INSERT INTO objective VALUES(1,'Fixture','Done');
             INSERT INTO task(id,objective_id,brief,criterion,state) VALUES(1,1,'Task','Done','reported');
             INSERT INTO attempt(id,task_id,task_rev,state) VALUES(1,1,1,'reported');
             INSERT INTO report VALUES(1,1,'final','Fixture report');
             INSERT INTO delegation(attempt_id,supervisor_objective_id,final_report_id) VALUES(1,1,1);",
        )
        .unwrap();
        assert!(!proposal_blocks_supervisor(&db).unwrap());
        let propose = |id| {
            db.execute(
                "INSERT INTO completion_proposal VALUES(?1,1,'Fixture')",
                [id],
            )
            .unwrap();
            db.execute("INSERT INTO completion_evidence VALUES(?1,1)", [id])
                .unwrap();
        };

        propose(1);
        assert!(proposal_blocks_supervisor(&db).unwrap());
        db.execute("UPDATE task SET revision=2 WHERE id=1", [])
            .unwrap();
        assert!(!proposal_blocks_supervisor(&db).unwrap());
        db.execute("UPDATE task SET revision=1 WHERE id=1", [])
            .unwrap();
        db.execute(
            "INSERT INTO report_rejection VALUES(1,'Fixture rejection')",
            [],
        )
        .unwrap();
        assert!(!proposal_blocks_supervisor(&db).unwrap());
        db.execute("DELETE FROM report_rejection WHERE report_id=1", [])
            .unwrap();

        propose(2);
        assert_eq!(disposition(&db, 1).unwrap().as_deref(), Some("superseded"));
        assert!(proposal_blocks_supervisor(&db).unwrap());
        request_changes(&db, 2, "Clarify the summary").unwrap();
        assert!(!proposal_blocks_supervisor(&db).unwrap());

        propose(3);
        db.execute("INSERT INTO review VALUES(1)", []).unwrap();
        approve_completion(&db, 3, &[]).unwrap();
        assert!(proposal_blocks_supervisor(&db).unwrap());
    }
}
