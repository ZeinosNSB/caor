use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::io::Read;

use crate::engine::{reject, require};

pub use caor_protocol::HistoryId;

pub struct History {
    pub id: HistoryId,
    pub legacy_writes: bool,
    pub mode: String,
    pub high_seq: i64,
    pub retained_after: i64,
}

impl History {
    pub fn load(db: &Connection) -> Result<Self> {
        db.query_row(
            "SELECT h.state_id,h.lineage_id,h.generation,h.legacy_writes,h.mode,
                    c.high_seq,c.retained_after
             FROM history h JOIN journal_cursor c USING (generation) WHERE h.mode<>'historical'",
            [],
            |r| {
                Ok(Self {
                    id: HistoryId {
                        state_id: r.get(0)?,
                        lineage_id: r.get(1)?,
                        generation: r.get(2)?,
                    },
                    legacy_writes: r.get(3)?,
                    mode: r.get(4)?,
                    high_seq: r.get(5)?,
                    retained_after: r.get(6)?,
                })
            },
        )
        .context("resolve current orchestration history")
    }

    pub fn validate(&self, supplied: Option<&HistoryId>, read: bool) -> Result<()> {
        if !read && self.mode != "active" {
            return reject("RESTORE_QUARANTINED", "recovery review is required");
        }
        require(
            supplied.map_or(read || self.legacy_writes, |id| *id == self.id),
            "HISTORY_MISMATCH",
            "command must identify the current state, lineage and generation",
        )
    }
}

pub fn opaque_id() -> Result<String> {
    let mut entropy = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut entropy)?;
    let mut hex = String::with_capacity(entropy.len() * 2);
    for b in entropy {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

pub fn event(db: &Connection, kind: &str, entity: i64) -> Result<()> {
    event_seq(db, kind, entity).map(|_| ())
}

pub fn event_seq(db: &Connection, kind: &str, entity: i64) -> Result<i64> {
    let (generation, seq): (String, i64) = db.query_row(
        "UPDATE journal_cursor SET high_seq=high_seq+1
         WHERE generation=(SELECT generation FROM history WHERE mode<>'historical')
         RETURNING generation,high_seq",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    db.execute(
        "INSERT INTO event(seq,generation,kind,entity_id) VALUES (?1,?2,?3,?4)",
        params![seq, generation, kind, entity],
    )?;
    Ok(seq)
}

pub fn lookup(
    db: &Connection,
    generation: &str,
    principal: &str,
    id: &str,
    payload: Option<&str>,
) -> Result<Option<Value>> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT k.command,r.reply FROM command_key k LEFT JOIN command_reply r
         USING (generation,principal,request_id)
         WHERE k.generation=?1 AND k.principal=?2 AND k.request_id=?3",
            params![generation, principal, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((original, reply)) = row else {
        return Ok(None);
    };
    require(
        payload.is_none_or(|p| p == original),
        "REQUEST_CONFLICT",
        "request ID already committed with different content",
    )?;
    let Some(reply) = reply else {
        return reject(
            "RECEIPT_EXPIRED",
            "reply expired; request remains committed",
        );
    };
    Ok(Some(serde_json::from_str(&reply)?))
}

pub fn record(
    db: &Connection,
    generation: &str,
    principal: &str,
    id: &str,
    payload: &str,
    reply: &Value,
) -> Result<()> {
    db.execute(
        "INSERT INTO command_key VALUES (?1,?2,?3,?4)",
        params![generation, principal, id, payload],
    )?;
    // Automation receipts remain inspectable for the lifetime of the history,
    // including when the current policy and provider configuration have changed.
    db.execute(
        "INSERT INTO command_reply(generation,principal,request_id,reply,expires_after)
         VALUES (?1,?2,?3,?4,CASE WHEN json_extract(?5,'$.op') IN
           ('objective.open','task.create','operator.task.create','scheduler.pause','scheduler.resume')
           THEN unixepoch()+2592000 END)",
        params![generation, principal, id, reply.to_string(), payload],
    )?;
    Ok(())
}

pub fn events(db: &Connection, history: &History, after: i64, limit: u8) -> Result<Value> {
    require(
        limit > 0 && limit <= 100 && after >= 0,
        "INVALID_REQUEST",
        "invalid event page",
    )?;
    require(
        (history.retained_after..=history.high_seq).contains(&after),
        "CURSOR_GAP",
        "cursor is outside retained history; fetch a snapshot",
    )?;
    let mut stmt = db.prepare(
        "SELECT seq,kind,entity_id,operation_id FROM event
        WHERE generation=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
    )?;
    let items = stmt.query_map(params![history.id.generation,after,limit], |r| Ok(json!({
        "seq":r.get::<_,i64>(0)?, "kind":r.get::<_,String>(1)?, "entity_id":r.get::<_,i64>(2)?,"operation_id":r.get::<_,Option<String>>(3)?
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let next = items
        .last()
        .and_then(|item| item["seq"].as_i64())
        .unwrap_or(after);
    Ok(
        json!({"items":items,"next_after_seq":next,"cursor":{"history":history.id,"seq":next},
        "high_seq":history.high_seq,"retained_after":history.retained_after}),
    )
}
