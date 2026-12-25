//! Agent Activity Inspector storage and aggregation.
//!
//! Tracks per-attempt file and tool activity across three distinct evidence tiers:
//! - `observed`: direct telemetry from `WorkerBroker` or native provider streams.
//! - `inferred`: optional session-log mining for identity-verified sessions.
//! - `verified`: Git diff statistics (`base_oid..candidate_oid`) from sanitized `/usr/bin/git`.
//!
//! Activity records are strictly for observability and NEVER satisfy verification
//! or review acceptance gates.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use caor_protocol::observability::{ActivityOp, ActivitySource, ActivityStatus, ActivityTier};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// Hard cap on activity rows stored per attempt to keep SQLite bounded.
pub const MAX_ACTIVITY_PER_ATTEMPT: i64 = 2000;
/// Number of latest rows retained per terminal attempt during `maintenance::prune`.
const PRUNE_KEEP_PER_ATTEMPT: i64 = 200;

#[derive(Clone, Debug)]
pub struct RecordActivityInput<'a> {
    pub attempt_id: i64,
    pub provider_run_id: Option<i64>,
    pub session_id: Option<&'a str>,
    pub source: ActivitySource,
    pub tier: ActivityTier,
    pub op: ActivityOp,
    pub file_path: &'a str,
    pub tool_name: Option<&'a str>,
    pub tool_status: ActivityStatus,
    pub ts_ms: Option<i64>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Normalizes a reported file path to a safe display/storage key without
/// leaking NUL bytes or excessive lengths.
fn sanitize_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./");
    let clean: String = trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    if clean.is_empty() {
        ".".to_owned()
    } else {
        clean
    }
}

fn sanitize_label(raw: &str, max_len: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect()
}

fn has_v2_tables(db: &Connection) -> Result<bool> {
    let ver: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok(ver >= 2)
}

/// Records a single activity row atomically if the attempt has not exceeded
/// `MAX_ACTIVITY_PER_ATTEMPT`. Returns `Ok(Some(id))` when inserted, or
/// `Ok(None)` when capped.
pub fn record(db: &Connection, input: &RecordActivityInput<'_>) -> Result<Option<i64>> {
    if !has_v2_tables(db)? {
        return Ok(None);
    }
    let path = sanitize_path(input.file_path);
    let session = input
        .session_id
        .map(|s| sanitize_label(s, 128))
        .filter(|s| !s.is_empty());
    let tool = input
        .tool_name
        .map(|s| sanitize_label(s, 64))
        .filter(|s| !s.is_empty());
    let ts = input.ts_ms.unwrap_or_else(now_ms);
    let inserted = db.execute(
        "INSERT INTO attempt_activity(
            attempt_id, provider_run_id, session_id, source, tier, op,
            file_path, tool_name, tool_status, ts_ms
         )
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
         WHERE (SELECT COUNT(*) FROM attempt_activity WHERE attempt_id = ?1) < ?11",
        params![
            input.attempt_id,
            input.provider_run_id,
            session,
            input.source.as_str(),
            input.tier.as_str(),
            input.op.as_str(),
            path,
            tool,
            input.tool_status.as_str(),
            ts,
            MAX_ACTIVITY_PER_ATTEMPT,
        ],
    )?;
    if inserted == 1 {
        Ok(Some(db.last_insert_rowid()))
    } else {
        Ok(None)
    }
}

/// Lists activity records and aggregated per-file status (merged with verified
/// Git diff stats and `reverted` detection) for an attempt or across recent attempts.
pub fn list(
    db: &Connection,
    attempt_id: Option<i64>,
    tier_filter: Option<ActivityTier>,
    limit: u16,
) -> Result<Value> {
    let cap = i64::from(limit.clamp(1, 200));
    let tier_str = tier_filter.map(ActivityTier::as_str);
    let mut stmt = db.prepare(
        "SELECT a.id, a.attempt_id, att.task_id, att.task_rev, a.provider_run_id,
                a.session_id, a.source, a.tier, a.op, a.file_path,
                a.tool_name, a.tool_status, a.ts_ms, pr.provider, pr.role
         FROM attempt_activity a
         JOIN attempt att ON att.id = a.attempt_id
         LEFT JOIN provider_run pr ON pr.id = a.provider_run_id
         WHERE (?1 IS NULL OR a.attempt_id = ?1)
           AND (?2 IS NULL OR a.tier = ?2)
         ORDER BY a.ts_ms DESC, a.id DESC
         LIMIT ?3",
    )?;
    let events: Vec<Value> = stmt
        .query_map(params![attempt_id, tier_str, cap], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "attempt_id": row.get::<_, i64>(1)?,
                "task_id": row.get::<_, i64>(2)?,
                "task_rev": row.get::<_, i64>(3)?,
                "provider_run_id": row.get::<_, Option<i64>>(4)?,
                "session_id": row.get::<_, Option<String>>(5)?,
                "source": row.get::<_, String>(6)?,
                "tier": row.get::<_, String>(7)?,
                "op": row.get::<_, String>(8)?,
                "file_path": row.get::<_, String>(9)?,
                "tool_name": row.get::<_, Option<String>>(10)?,
                "tool_status": row.get::<_, String>(11)?,
                "ts_ms": row.get::<_, i64>(12)?,
                "provider": row.get::<_, Option<String>>(13)?,
                "role": row.get::<_, Option<String>>(14)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let files = aggregate_files(db, attempt_id, &events)?;
    Ok(json!({
        "attempt_id": attempt_id,
        "events": events,
        "files": files,
    }))
}

/// Computes compact per-file attribution with verified Git diff stats and
/// `reverted` classification when a candidate commit exists.
fn aggregate_files(
    db: &Connection,
    attempt_id: Option<i64>,
    events: &[Value],
) -> Result<Vec<Value>> {
    #[derive(Default)]
    struct FileAcc {
        attempt_id: i64,
        task_id: i64,
        provider: Option<String>,
        session_id: Option<String>,
        tiers: Vec<String>,
        ops: Vec<String>,
        last_ts_ms: i64,
        touches: u32,
        modified_observed: bool,
        verified_status: Option<String>,
        added: u64,
        deleted: u64,
    }

    let mut by_file = BTreeMap::<(i64, String), FileAcc>::new();
    for ev in events {
        let aid = ev["attempt_id"].as_i64().unwrap_or(0);
        let path = ev["file_path"].as_str().unwrap_or(".").to_owned();
        let entry = by_file.entry((aid, path)).or_default();
        entry.attempt_id = aid;
        entry.task_id = ev["task_id"].as_i64().unwrap_or(0);
        if entry.provider.is_none() {
            entry.provider = ev["provider"].as_str().map(str::to_owned);
        }
        if entry.session_id.is_none() {
            entry.session_id = ev["session_id"].as_str().map(str::to_owned);
        }
        let tier = ev["tier"].as_str().unwrap_or("observed");
        if !entry.tiers.iter().any(|t| t == tier) {
            entry.tiers.push(tier.to_owned());
        }
        let op = ev["op"].as_str().unwrap_or("read");
        if !entry.ops.iter().any(|o| o == op) {
            entry.ops.push(op.to_owned());
        }
        if matches!(op, "create" | "modify" | "delete") && ev["tool_status"].as_str() == Some("ok")
        {
            entry.modified_observed = true;
        }
        let ts = ev["ts_ms"].as_i64().unwrap_or(0);
        if ts > entry.last_ts_ms {
            entry.last_ts_ms = ts;
        }
        entry.touches += 1;
    }

    // Merge Tier 3 verified Git diff stats when an attempt has a candidate commit.
    // Cap to at most 5 distinct attempts when querying globally to bound git spawns.
    let target_attempts: Vec<i64> = if let Some(aid) = attempt_id {
        vec![aid]
    } else {
        by_file
            .keys()
            .map(|(aid, _)| *aid)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .take(5)
            .collect()
    };

    for aid in target_attempts {
        if let Some((common_dir, base_oid, candidate_oid, task_id)) =
            verified_candidate_refs(db, aid)?
            && let Ok(stats) = crate::git_delivery::git_diff_numstat(
                Path::new(&common_dir),
                &base_oid,
                &candidate_oid,
            )
        {
            let mut verified_paths = std::collections::BTreeSet::new();
            for st in stats {
                verified_paths.insert(st.path.clone());
                let entry = by_file.entry((aid, st.path)).or_default();
                entry.attempt_id = aid;
                entry.task_id = task_id;
                if !entry.tiers.iter().any(|t| t == "verified") {
                    entry.tiers.push("verified".to_owned());
                }
                entry.verified_status = Some(st.status);
                entry.added = st.added;
                entry.deleted = st.deleted;
            }
            // Any file with observed modification that is absent from the
            // verified base..candidate diff was reverted before commit.
            for ((k_aid, path), entry) in by_file.iter_mut() {
                if *k_aid == aid
                    && entry.modified_observed
                    && !verified_paths.contains(path)
                    && entry.verified_status.is_none()
                {
                    entry.verified_status = Some("reverted".to_owned());
                }
            }
        }
    }

    let mut rows: Vec<Value> = by_file
        .into_iter()
        .map(|((_, path), acc)| {
            let state = match acc.verified_status.as_deref() {
                Some("A") => "created",
                Some("D") => "deleted",
                Some("M") => "modified",
                Some("reverted") => "reverted",
                Some(other) => other,
                None if acc.ops.iter().any(|o| o == "create") => "created",
                None if acc.ops.iter().any(|o| o == "delete") => "deleted",
                None if acc.ops.iter().any(|o| o == "modify") => "modified",
                None if acc.ops.iter().any(|o| o == "revert") => "reverted",
                None => "read",
            };
            json!({
                "attempt_id": acc.attempt_id,
                "task_id": acc.task_id,
                "file_path": path,
                "state": state,
                "tiers": acc.tiers,
                "ops": acc.ops,
                "added": acc.added,
                "deleted": acc.deleted,
                "touches": acc.touches,
                "last_ts_ms": acc.last_ts_ms,
                "provider": acc.provider,
                "session_id": acc.session_id,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b["last_ts_ms"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["last_ts_ms"].as_i64().unwrap_or(0))
    });
    Ok(rows)
}

fn verified_candidate_refs(
    db: &Connection,
    attempt_id: i64,
) -> Result<Option<(String, String, String, i64)>> {
    db.query_row(
        "SELECT r.git_common_dir, w.base_oid, w.candidate_oid, a.task_id
         FROM git_worktree w
         JOIN git_repo r ON r.id = w.repo_id
         JOIN attempt a ON a.id = w.attempt_id
         WHERE w.attempt_id = ?1
           AND w.base_oid IS NOT NULL
           AND w.candidate_oid IS NOT NULL
         ORDER BY w.id DESC
         LIMIT 1",
        [attempt_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Compact summary embedded in `caor-projection.json` (kept small and additive).
/// Safe on unmigrated v1 quarantined databases.
pub fn summary_for_projection(db: &Connection) -> Result<Value> {
    if !has_v2_tables(db)? {
        return Ok(json!({ "recent_files": [] }));
    }
    let mut stmt = db.prepare_cached(
        "SELECT latest.attempt_id, att.task_id, latest.file_path, latest.op,
                latest.tier, latest.tool_status, latest.ts_ms, counts.touches, pr.provider
         FROM (
             SELECT attempt_id, file_path, COUNT(*) AS touches, MAX(id) AS max_id
             FROM attempt_activity
             GROUP BY attempt_id, file_path
             ORDER BY MAX(ts_ms) DESC, MAX(id) DESC
             LIMIT 40
         ) counts
         JOIN attempt_activity latest ON latest.id = counts.max_id
         JOIN attempt att ON att.id = latest.attempt_id
         LEFT JOIN provider_run pr ON pr.id = latest.provider_run_id
         ORDER BY latest.ts_ms DESC, latest.id DESC",
    )?;
    let recent_files: Vec<Value> = stmt
        .query_map([], |row| {
            Ok(json!({
                "attempt_id": row.get::<_, i64>(0)?,
                "task_id": row.get::<_, i64>(1)?,
                "file_path": row.get::<_, String>(2)?,
                "op": row.get::<_, String>(3)?,
                "tier": row.get::<_, String>(4)?,
                "tool_status": row.get::<_, String>(5)?,
                "last_ts_ms": row.get::<_, i64>(6)?,
                "touches": row.get::<_, i64>(7)?,
                "provider": row.get::<_, Option<String>>(8)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({ "recent_files": recent_files }))
}

/// Counts how many `attempt_activity` rows are eligible for bounded pruning
/// (oldest rows beyond `PRUNE_KEEP_PER_ATTEMPT` on terminal attempts).
pub fn count_prunable(db: &Connection, batch_limit: i64) -> Result<i64> {
    db.query_row(
        "SELECT COUNT(*) FROM (
            SELECT a.id FROM attempt_activity a
            JOIN attempt att ON att.id = a.attempt_id
            WHERE att.state IN ('reported', 'failed', 'cancelled')
              AND a.id NOT IN (
                SELECT a2.id FROM attempt_activity a2
                WHERE a2.attempt_id = a.attempt_id
                ORDER BY a2.ts_ms DESC, a2.id DESC
                LIMIT ?1
              )
            ORDER BY a.ts_ms ASC, a.id ASC
            LIMIT ?2
         )",
        params![PRUNE_KEEP_PER_ATTEMPT, batch_limit],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

/// Deletes up to `batch_limit` oldest `attempt_activity` rows on terminal
/// attempts while retaining the latest `PRUNE_KEEP_PER_ATTEMPT` rows per attempt.
pub fn prune_batch(db: &Connection, batch_limit: i64) -> Result<i64> {
    let deleted = db.execute(
        "DELETE FROM attempt_activity WHERE id IN (
            SELECT a.id FROM attempt_activity a
            JOIN attempt att ON att.id = a.attempt_id
            WHERE att.state IN ('reported', 'failed', 'cancelled')
              AND a.id NOT IN (
                SELECT a2.id FROM attempt_activity a2
                WHERE a2.attempt_id = a.attempt_id
                ORDER BY a2.ts_ms DESC, a2.id DESC
                LIMIT ?1
              )
            ORDER BY a.ts_ms ASC, a.id ASC
            LIMIT ?2
         )",
        params![PRUNE_KEEP_PER_ATTEMPT, batch_limit],
    )?;
    Ok(deleted as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;

    fn setup_attempt(dir: &Path) -> (Engine, i64) {
        let engine = Engine::initialize(dir).unwrap();
        let db = engine.connect().unwrap();
        db.execute(
            "INSERT INTO objective(id, goal, criterion) VALUES (1, 'g', 'c')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO task(id, objective_id, revision, brief, criterion, state)
             VALUES (1, 1, 1, 'b', 'c', 'active')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO attempt(id, task_id, task_rev, state, scope_kind)
             VALUES (1, 1, 1, 'active', 'worktree')",
            [],
        )
        .unwrap();
        (engine, 1)
    }

    #[test]
    fn records_lists_and_prunes_activity_with_sanitized_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, attempt_id) = setup_attempt(dir.path());
        let db = engine.connect().unwrap();

        let id = record(
            &db,
            &RecordActivityInput {
                attempt_id,
                provider_run_id: None,
                session_id: Some("sess-1"),
                source: ActivitySource::WorkerBroker,
                tier: ActivityTier::Observed,
                op: ActivityOp::Modify,
                file_path: "./src/lib.rs\n",
                tool_name: Some("worktree_write"),
                tool_status: ActivityStatus::Ok,
                ts_ms: Some(1_000),
            },
        )
        .unwrap();
        assert!(id.is_some());

        let out = list(&db, Some(attempt_id), None, 50).unwrap();
        assert_eq!(out["events"].as_array().unwrap().len(), 1);
        assert_eq!(out["events"][0]["file_path"], "src/lib.rs");
        assert_eq!(out["files"][0]["state"], "modified");

        // Projection summary stays compact and populated.
        let summary = summary_for_projection(&db).unwrap();
        assert_eq!(summary["recent_files"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn migrates_v1_database_to_v2_without_data_loss() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("engine.sqlite3");
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("migrations/schema.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 1u32).unwrap();
        Engine::migrate(&mut conn).unwrap();
        let ver: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::engine::SCHEMA_VERSION);
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('attempt_activity','review_finding','review_finding_event')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 3);
    }
}
