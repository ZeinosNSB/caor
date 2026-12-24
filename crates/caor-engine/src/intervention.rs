use crate::{
    engine::{event, mail, require, validate_text},
    history,
    protocol::{Actor, InterventionChoice},
    supervisor_continuation::{WakeEvent, WakeSource, record_wake},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub fn ask(
    db: &Connection,
    grant: i64,
    attempt: Option<i64>,
    question: &str,
    choices: &[InterventionChoice],
) -> Result<Value> {
    validate_text(question)?;
    require(
        (2..=8).contains(&choices.len()),
        "INVALID_REQUEST",
        "expected 2–8 choices",
    )?;
    for (i, c) in choices.iter().enumerate() {
        validate_text(&c.text)?;
        require(
            (1..=64).contains(&c.id.len())
                && c.id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !choices[..i].iter().any(|other| other.id == c.id),
            "INVALID_REQUEST",
            "expected distinct choice identifiers",
        )?;
    }
    let inserted = db.execute(
        "INSERT INTO intervention(generation,objective_id,grant_id,run_id,attempt_id,
            task_id,task_rev,question,choices,expires_at)
        SELECT generation,objective_id,grant_id,run_id,attempt_id,task_id,task_rev,?3,?4,unixepoch()+3600
        FROM intervention_owner WHERE grant_id=?1 AND attempt_id IS ?2",
        params![grant,attempt,question,serde_json::to_string(choices)?],
    )?;
    require(
        inserted == 1,
        "DENIED",
        "question requires a current scoped owner",
    )?;
    let id = db.last_insert_rowid();
    event(db, "intervention.asked", id)?;
    Ok(json!({"intervention_id":id}))
}

pub fn answer(db: &Connection, id: i64, choice: &str) -> Result<Value> {
    let row = db
        .query_row(
            "SELECT attempt_id,question,choices FROM intervention_status
         WHERE id=?1 AND status='pending'",
            [id],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((attempt, question, choices)) = row else {
        return crate::engine::reject("CONFLICT", "question is not pending");
    };
    let choices: Vec<InterventionChoice> = serde_json::from_str(&choices)?;
    let Some(selected) = choices.iter().find(|c| c.id == choice) else {
        return crate::engine::reject("INVALID_REQUEST", "unknown choice");
    };
    let updated = db.execute(
        "UPDATE intervention SET choice_id=?2
         WHERE id=?1 AND choice_id IS NULL AND expires_at>unixepoch()",
        params![id, choice],
    )?;
    require(updated == 1, "CONFLICT", "question expired")?;
    let seq = history::event_seq(db, "intervention.answered", id)?;
    if let Some(attempt) = attempt {
        mail(
            db,
            attempt,
            Actor::Worker,
            "intervention.answered",
            json!({"intervention_id":id,"choice_id":choice,"question":question,"text":selected.text}),
        )?;
    } else {
        record_wake(
            db,
            WakeSource {
                event_seq: seq,
                event: WakeEvent::InterventionAnswered(id),
            },
        )?;
    }
    Ok(json!({"intervention_id":id,"choice_id":choice}))
}

pub enum BlockedObservation {
    NativeApprovalDeclined { run_id: i64 },
}

pub fn record_blocked(db: &Connection, observation: BlockedObservation) -> Result<i64> {
    let BlockedObservation::NativeApprovalDeclined { run_id } = observation;
    let id = db.query_row(
        "INSERT INTO intervention(generation,objective_id,grant_id,run_id,attempt_id,task_id,task_rev,reason_code)
         SELECT generation,objective_id,grant_id,run_id,attempt_id,task_id,task_rev,'native_approval_declined'
         FROM intervention_owner WHERE run_id=?1 RETURNING id",
        [run_id], |r|r.get(0),
    )?;
    event(db, "intervention.blocked", id)?;
    Ok(id)
}

pub fn list(db: &Connection, after: i64, limit: i64) -> Result<Value> {
    require(
        after >= 0 && (1..=20).contains(&limit),
        "INVALID_REQUEST",
        "expected nonnegative cursor and page size 1–20",
    )?;
    let mut stmt = db.prepare_cached(
        "SELECT json_object('intervention_id',i.id,'generation',i.generation,'objective_id',i.objective_id,
        'grant_id',i.grant_id,'role',g.role,'run_id',i.run_id,'provider',r.provider,'attempt_id',i.attempt_id,
        'task_id',i.task_id,'task_rev',i.task_rev,'status',i.status,'reason_code',i.reason_code,
        'question',i.question,'choices',json(i.choices),'choice_id',i.choice_id,'expires_at',i.expires_at)
        FROM intervention_status i JOIN agent_grant g ON g.id=i.grant_id LEFT JOIN provider_run r ON r.id=i.run_id
        WHERE i.id>?1 ORDER BY i.id LIMIT ?2",
    )?;
    let items = stmt
        .query_map([after, limit], |r| r.get::<_, String>(0))?
        .map(|s| Ok(serde_json::from_str::<Value>(&s?)?))
        .collect::<Result<Vec<_>>>()?;
    let next = items
        .last()
        .and_then(|v| v["intervention_id"].as_i64())
        .unwrap_or(after);
    Ok(json!({"items":items,"next_after_id":next}))
}

pub fn projection(db: &Connection) -> Result<Value> {
    let count: i64 = db.query_row(
        "SELECT count(*) FROM intervention_status WHERE status='pending'",
        [],
        |r| r.get(0),
    )?;
    let mut stmt = db.prepare_cached(
        "SELECT id,status,reason_code,run_id,attempt_id FROM intervention_status
         ORDER BY id DESC LIMIT 12",
    )?;
    let items = stmt
        .query_map([], |r| {
            Ok(json!({
                "intervention_id":r.get::<_,i64>(0)?,
                "status":r.get::<_,String>(1)?,
                "reason_code":r.get::<_,Option<String>>(2)?,
                "run_id":r.get::<_,Option<i64>>(3)?,
                "attempt_id":r.get::<_,Option<i64>>(4)?
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"pending_count":count,"items":items}))
}
