//! Three-layer liveness bounds for active worker attempts:
//! 1. `drive_deadline_secs` — hard outer wall-clock ceiling since `started_at`.
//! 2. `blocked_timeout_secs` — ceiling while waiting on interactive prompts/interventions.
//! 3. `no_progress_timeout_secs` — ceiling since the last concrete progress signal.
//!
//! All timestamps live on `attempt` in SQLite so bounds survive daemon restarts.
//! Observation errors are strictly fail-safe and never stop healthy attempts.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::{
    engine::{Engine, event},
    judgment::{JudgmentCandidate, JudgmentMode, JudgmentProvider, JudgmentRequest},
};

pub const CLASSIFIER_MIN_CONFIDENCE: f64 = 0.90;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StallClassification {
    Working,
    BlockedOnPrompt,
    Crashed,
    Unknown,
}

/// Deterministic fallback when TypeSafe is unconfigured, errors, or abstains.
/// Only recognizes explicit engine-recorded prompt blockers.
pub fn heuristic_classify(blocked_reason: Option<&str>) -> StallClassification {
    match blocked_reason {
        Some("intervention_ask" | "native_approval_declined") => {
            StallClassification::BlockedOnPrompt
        }
        _ => StallClassification::Unknown,
    }
}

/// Opt-in classifier invoked ONLY after `no_progress_timeout` expires.
/// Never runs on normal turns, gates, or merge decisions.
pub fn classify_stalled_attempt(
    provider: Option<&dyn JudgmentProvider>,
    observation: &str,
    blocked_reason: Option<&str>,
) -> StallClassification {
    let Some(provider) = provider else {
        return heuristic_classify(blocked_reason);
    };
    if observation.trim().is_empty() {
        return heuristic_classify(blocked_reason);
    }
    let request = JudgmentRequest {
        mode: JudgmentMode::CompareCandidates,
        state: observation.to_owned(),
        criteria: vec![],
        candidates: vec![
            JudgmentCandidate {
                id: "working".into(),
                description:
                    "The worker is actively compiling, testing, or running a long command.".into(),
            },
            JudgmentCandidate {
                id: "blocked_on_prompt".into(),
                description: "The worker is waiting on an interactive permission or user prompt."
                    .into(),
            },
            JudgmentCandidate {
                id: "crashed".into(),
                description: "The worker process crashed, hung, or exited unexpectedly.".into(),
            },
        ],
        abstain_threshold: Some(CLASSIFIER_MIN_CONFIDENCE),
    };
    let Ok(result) = provider.evaluate(&request) else {
        return heuristic_classify(blocked_reason);
    };
    if result.abstained
        || !result.confidence.is_finite()
        || result.confidence < CLASSIFIER_MIN_CONFIDENCE
    {
        return heuristic_classify(blocked_reason);
    }
    match result.winning_candidate.as_deref() {
        Some("working") => StallClassification::Working,
        Some("blocked_on_prompt") => StallClassification::BlockedOnPrompt,
        Some("crashed") => StallClassification::Crashed,
        _ => heuristic_classify(blocked_reason),
    }
}

pub const DEFAULT_NO_PROGRESS_TIMEOUT_SECS: u64 = 1800;
pub const DEFAULT_BLOCKED_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_DRIVE_DEADLINE_SECS: u64 = 3600;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub no_progress_timeout_secs: u64,
    pub blocked_timeout_secs: u64,
    pub drive_deadline_secs: u64,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            no_progress_timeout_secs: DEFAULT_NO_PROGRESS_TIMEOUT_SECS,
            blocked_timeout_secs: DEFAULT_BLOCKED_TIMEOUT_SECS,
            drive_deadline_secs: DEFAULT_DRIVE_DEADLINE_SECS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverdueReason {
    DriveDeadline,
    BlockedTimeout,
    NoProgressTimeout,
}

impl OverdueReason {
    pub fn as_cancel_reason(self) -> &'static str {
        match self {
            Self::DriveDeadline => "liveness_drive_deadline",
            Self::BlockedTimeout => "liveness_blocked_timeout",
            Self::NoProgressTimeout => "liveness_no_progress_timeout",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverdueAttempt {
    pub attempt_id: i64,
    pub task_id: i64,
    pub reason: OverdueReason,
    pub elapsed_secs: i64,
    pub blocked_reason: Option<String>,
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn mark_started(db: &Connection, attempt_id: i64, now: i64) -> Result<()> {
    db.execute(
        "UPDATE attempt
         SET started_at = COALESCE(started_at, ?2),
             last_progress_at = COALESCE(last_progress_at, ?2)
         WHERE id = ?1",
        params![attempt_id, now],
    )?;
    Ok(())
}

pub fn touch_progress(db: &Connection, attempt_id: i64, now: i64) -> Result<()> {
    db.execute(
        "UPDATE attempt
         SET started_at = COALESCE(started_at, ?2),
             last_progress_at = ?2,
             blocked_since = NULL,
             blocked_reason = NULL
         WHERE id = ?1 AND state IN ('queued', 'active')",
        params![attempt_id, now],
    )?;
    Ok(())
}

pub fn mark_blocked(db: &Connection, attempt_id: i64, reason: &str, now: i64) -> Result<()> {
    db.execute(
        "UPDATE attempt
         SET blocked_since = COALESCE(blocked_since, ?3),
             blocked_reason = ?2
         WHERE id = ?1 AND state IN ('queued', 'active')",
        params![attempt_id, reason, now],
    )?;
    Ok(())
}

#[allow(dead_code)]
pub fn clear_blocked(db: &Connection, attempt_id: i64) -> Result<()> {
    db.execute(
        "UPDATE attempt
         SET blocked_since = NULL,
             blocked_reason = NULL
         WHERE id = ?1",
        [attempt_id],
    )?;
    Ok(())
}

/// Best-effort progress heartbeat for broker-local operations (`repo.read`,
/// `worktree.write`, `worktree.test`, etc.). Never fails the worker operation.
pub fn touch_progress_best_effort(engine: &Engine, attempt_id: i64) {
    if let Ok(db) = engine.connect() {
        let _ = touch_progress(&db, attempt_id, now_secs());
    }
}

pub fn active_bounds(db: &Connection) -> Bounds {
    let policy_json: Option<String> = db
        .query_row(
            "SELECT ar.policy
             FROM automation_run ar
             JOIN history h ON h.generation = ar.generation
             WHERE h.mode = 'active' AND h.recovery_id IS NULL
             ORDER BY ar.id DESC
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(raw) = policy_json else {
        return Bounds::default();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Bounds::default();
    };
    let limits = val.get("limits");
    let read_u64 = |key: &str, default: u64| {
        limits
            .and_then(|l| l.get(key))
            .and_then(Value::as_u64)
            .filter(|v| *v > 0)
            .unwrap_or(default)
    };
    Bounds {
        no_progress_timeout_secs: read_u64(
            "no_progress_timeout_secs",
            DEFAULT_NO_PROGRESS_TIMEOUT_SECS,
        ),
        blocked_timeout_secs: read_u64("blocked_timeout_secs", DEFAULT_BLOCKED_TIMEOUT_SECS),
        drive_deadline_secs: read_u64("drive_deadline_secs", DEFAULT_DRIVE_DEADLINE_SECS),
    }
}

struct BoundsLimits {
    drive: i64,
    blocked: i64,
    no_progress: i64,
}

fn bounds_limits(bounds: &Bounds) -> BoundsLimits {
    BoundsLimits {
        drive: i64::try_from(bounds.drive_deadline_secs).unwrap_or(i64::MAX),
        blocked: i64::try_from(bounds.blocked_timeout_secs).unwrap_or(i64::MAX),
        no_progress: i64::try_from(bounds.no_progress_timeout_secs).unwrap_or(i64::MAX),
    }
}

pub fn find_overdue(db: &Connection, now: i64, bounds: &Bounds) -> Result<Vec<OverdueAttempt>> {
    let mut stmt = db.prepare_cached(
        "SELECT id, task_id, started_at, last_progress_at, blocked_since, blocked_reason
         FROM attempt
         WHERE state IN ('queued', 'active') AND cancel_requested = 0
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut overdue = Vec::new();
    let limits = bounds_limits(bounds);
    for row in rows {
        let Ok((attempt_id, task_id, started_at, last_progress_at, blocked_since, blocked_reason)) =
            row
        else {
            continue;
        };
        if let Some(started) = started_at
            && now.saturating_sub(started) >= limits.drive
        {
            overdue.push(OverdueAttempt {
                attempt_id,
                task_id,
                reason: OverdueReason::DriveDeadline,
                elapsed_secs: now.saturating_sub(started),
                blocked_reason,
            });
            continue;
        }
        if let Some(blocked) = blocked_since
            && now.saturating_sub(blocked) >= limits.blocked
        {
            overdue.push(OverdueAttempt {
                attempt_id,
                task_id,
                reason: OverdueReason::BlockedTimeout,
                elapsed_secs: now.saturating_sub(blocked),
                blocked_reason,
            });
            continue;
        }
        if let Some(progress) = last_progress_at
            && now.saturating_sub(progress) >= limits.no_progress
        {
            overdue.push(OverdueAttempt {
                attempt_id,
                task_id,
                reason: OverdueReason::NoProgressTimeout,
                elapsed_secs: now.saturating_sub(progress),
                blocked_reason,
            });
        }
    }
    Ok(overdue)
}

/// Scans active/queued attempts against the three liveness bounds and requests
/// cancellation for any overdue attempt. Fail-safe on observation errors.
#[cfg(test)]
pub fn reap_overdue(engine: &Engine, now: i64) -> Result<Vec<OverdueAttempt>> {
    reap_overdue_with_classifier(engine, now, None)
}

/// Scans active/queued attempts against the three liveness bounds.
/// When `classifier` is supplied, it is ONLY consulted for `NoProgressTimeout`
/// attempts and must return confidence >= 0.90 to override cancellation.
pub fn reap_overdue_with_classifier(
    engine: &Engine,
    now: i64,
    classifier: Option<&dyn JudgmentProvider>,
) -> Result<Vec<OverdueAttempt>> {
    let mut db = engine.connect()?;
    let bounds = active_bounds(&db);
    let overdue = find_overdue(&db, now, &bounds)?;
    if overdue.is_empty() {
        return Ok(overdue);
    }
    // Run any external classifier calls BEFORE opening the write transaction
    // so slow or failing HTTP requests never hold the SQLite write lock.
    let classifications: Vec<Option<StallClassification>> = overdue
        .iter()
        .map(|item| {
            if item.reason == OverdueReason::NoProgressTimeout && classifier.is_some() {
                let observation = format!(
                    "attempt_id={} task_id={} elapsed_secs={} blocked_reason={}",
                    item.attempt_id,
                    item.task_id,
                    item.elapsed_secs,
                    item.blocked_reason.as_deref().unwrap_or("none")
                );
                Some(classify_stalled_attempt(
                    classifier,
                    &observation,
                    item.blocked_reason.as_deref(),
                ))
            } else {
                None
            }
        })
        .collect();
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let limits = bounds_limits(&bounds);
    let mut reaped = Vec::new();
    for (item, verdict) in overdue.into_iter().zip(classifications) {
        // Re-check state and timestamps inside the write transaction so progress
        // made during an external classifier HTTP call is never clobbered.
        struct AttemptSnapshot {
            state: String,
            cancel_requested: i64,
            started_at: Option<i64>,
            last_progress_at: Option<i64>,
            blocked_since: Option<i64>,
        }
        let current = tx
            .query_row(
                "SELECT state, cancel_requested, started_at, last_progress_at, blocked_since
                 FROM attempt WHERE id = ?1",
                [item.attempt_id],
                |r| {
                    Ok(AttemptSnapshot {
                        state: r.get(0)?,
                        cancel_requested: r.get(1)?,
                        started_at: r.get(2)?,
                        last_progress_at: r.get(3)?,
                        blocked_since: r.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(AttemptSnapshot {
            state,
            cancel_requested,
            started_at,
            last_progress_at,
            blocked_since,
        }) = current
        else {
            continue;
        };
        if !matches!(state.as_str(), "queued" | "active") || cancel_requested != 0 {
            continue;
        }
        let still_overdue = match item.reason {
            OverdueReason::DriveDeadline => {
                started_at.is_some_and(|s| now.saturating_sub(s) >= limits.drive)
            }
            OverdueReason::BlockedTimeout => {
                blocked_since.is_some_and(|b| now.saturating_sub(b) >= limits.blocked)
            }
            OverdueReason::NoProgressTimeout => {
                last_progress_at.is_some_and(|p| now.saturating_sub(p) >= limits.no_progress)
            }
        };
        if !still_overdue {
            continue;
        }
        if let Some(classification) = verdict {
            match classification {
                StallClassification::Working => {
                    let ts = now.max(last_progress_at.unwrap_or(now));
                    touch_progress(&tx, item.attempt_id, ts)?;
                    event(&tx, "liveness.classifier_working", item.attempt_id)?;
                    continue;
                }
                StallClassification::BlockedOnPrompt => {
                    let ts = now.max(blocked_since.unwrap_or(now));
                    mark_blocked(&tx, item.attempt_id, "classifier_blocked_on_prompt", ts)?;
                    event(&tx, "liveness.classifier_blocked", item.attempt_id)?;
                    continue;
                }
                StallClassification::Crashed | StallClassification::Unknown => {}
            }
        }
        let has_effect: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM effect WHERE attempt_id = ?1)",
            [item.attempt_id],
            |r| r.get(0),
        )?;
        let did_cancel = if has_effect {
            crate::scheduler::cancel_attempt(
                &tx,
                item.attempt_id,
                Some(&state),
                item.reason.as_cancel_reason(),
            )?;
            true
        } else {
            // Revoke active grants even when no effect row is present.
            let mut grant_stmt =
                tx.prepare_cached("SELECT id FROM agent_grant WHERE attempt_id=?1 AND revoked=0")?;
            let grant_ids = grant_stmt
                .query_map([item.attempt_id], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(grant_stmt);
            for grant_id in grant_ids {
                if tx.execute(
                    "UPDATE agent_grant SET revoked=1 WHERE id=?1 AND revoked=0",
                    [grant_id],
                )? == 1
                {
                    event(&tx, "grant.revoked", grant_id)?;
                }
            }
            tx.execute(
                "UPDATE attempt
                 SET cancel_requested = 1,
                     cancel_reason = ?2,
                     state = CASE WHEN state = 'active' THEN 'cancelling' ELSE state END
                 WHERE id = ?1 AND state IN ('queued', 'active') AND cancel_requested = 0",
                params![item.attempt_id, item.reason.as_cancel_reason()],
            )? == 1
        };
        if did_cancel {
            event(&tx, "liveness.reaped", item.attempt_id)?;
            reaped.push(item);
        }
    }
    tx.commit()?;
    Ok(reaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE attempt (
                 id INTEGER PRIMARY KEY,
                 task_id INTEGER NOT NULL,
                 state TEXT NOT NULL,
                 cancel_requested INTEGER NOT NULL DEFAULT 0,
                 cancel_reason TEXT,
                 started_at INTEGER,
                 last_progress_at INTEGER,
                 blocked_since INTEGER,
                 blocked_reason TEXT
             );",
        )
        .unwrap();
        db
    }

    #[test]
    fn three_bounds_and_blocked_coalesce_work_independently() {
        let db = test_db();
        let bounds = Bounds {
            no_progress_timeout_secs: 300,
            blocked_timeout_secs: 120,
            drive_deadline_secs: 600,
        };
        db.execute_batch(
            "INSERT INTO attempt(id, task_id, state) VALUES
             (1, 10, 'active'),
             (2, 11, 'active'),
             (3, 12, 'active'),
             (4, 13, 'reported');",
        )
        .unwrap();

        mark_started(&db, 1, 1000).unwrap();
        mark_started(&db, 2, 1000).unwrap();
        mark_started(&db, 3, 1000).unwrap();
        // Repeated mark_blocked must not reset blocked_since.
        mark_blocked(&db, 2, "intervention_ask", 1050).unwrap();
        mark_blocked(&db, 2, "native_approval_declined", 1120).unwrap();

        // At t=1170: attempt 2 has been blocked for 120s (1170 - 1050).
        let overdue = find_overdue(&db, 1170, &bounds).unwrap();
        assert_eq!(overdue.len(), 1);
        assert_eq!(overdue[0].attempt_id, 2);
        assert_eq!(overdue[0].reason, OverdueReason::BlockedTimeout);

        // Progress clears blocked_since and resets no_progress clock.
        touch_progress(&db, 2, 1180).unwrap();
        assert!(find_overdue(&db, 1200, &bounds).unwrap().is_empty());

        // At t=1300: attempts 1 and 3 hit no_progress_timeout (300s).
        let overdue = find_overdue(&db, 1300, &bounds).unwrap();
        assert_eq!(overdue.len(), 2);
        assert!(
            overdue
                .iter()
                .all(|o| o.reason == OverdueReason::NoProgressTimeout)
        );

        // At t=1600: drive_deadline takes precedence over no_progress_timeout.
        let overdue = find_overdue(&db, 1600, &bounds).unwrap();
        assert_eq!(overdue.len(), 3);
        assert!(
            overdue
                .iter()
                .all(|o| o.reason == OverdueReason::DriveDeadline)
        );
    }

    #[test]
    fn reap_overdue_survives_engine_reopen_and_cancels_only_overdue() {
        let dir = tempfile::tempdir().unwrap();
        {
            let engine = Engine::initialize(dir.path()).unwrap();
            let db = engine.connect().unwrap();
            db.execute_batch(
                "INSERT INTO objective(id, goal, criterion) VALUES (1, 'Liveness', 'Reap overdue');
                 INSERT INTO task(id, objective_id, revision, brief, criterion, state) VALUES
                   (1, 1, 1, 'Healthy', 'Done', 'active'),
                   (2, 1, 1, 'Stalled', 'Done', 'active');
                 INSERT INTO attempt(id, task_id, task_rev, state) VALUES
                   (1, 1, 1, 'active'),
                   (2, 2, 1, 'active');",
            )
            .unwrap();
            mark_started(&db, 1, 1000).unwrap();
            mark_started(&db, 2, 1000).unwrap();
            // Healthy attempt made progress recently.
            touch_progress(&db, 1, 2700).unwrap();
        }
        // Reopen engine from disk to verify timestamps persisted.
        let engine = Engine::initialize(dir.path()).unwrap();
        let reaped = reap_overdue(&engine, 2850).unwrap();
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].attempt_id, 2);
        assert_eq!(reaped[0].reason, OverdueReason::NoProgressTimeout);

        let db = engine.connect().unwrap();
        let (state1, cancel1): (String, i64) = db
            .query_row(
                "SELECT state, cancel_requested FROM attempt WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (state2, cancel2, reason2): (String, i64, Option<String>) = db
            .query_row(
                "SELECT state, cancel_requested, cancel_reason FROM attempt WHERE id = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((state1.as_str(), cancel1), ("active", 0));
        assert_eq!(
            (state2.as_str(), cancel2, reason2.as_deref()),
            ("cancelling", 1, Some("liveness_no_progress_timeout"))
        );
        let events: i64 = db
            .query_row(
                "SELECT count(*) FROM event WHERE kind = 'liveness.reaped' AND entity_id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);
    }

    struct MockJudge {
        result: Result<crate::judgment::JudgmentResult, crate::judgment::JudgmentError>,
    }

    impl JudgmentProvider for MockJudge {
        fn name(&self) -> &str {
            "mock-typesafe"
        }
        fn evaluate(
            &self,
            _request: &JudgmentRequest,
        ) -> Result<crate::judgment::JudgmentResult, crate::judgment::JudgmentError> {
            self.result.clone()
        }
    }

    fn judge_ok(candidate: &str, confidence: f64, abstained: bool) -> MockJudge {
        MockJudge {
            result: Ok(crate::judgment::JudgmentResult {
                provider: "mock-typesafe".into(),
                model: "jev-test".into(),
                verdict: crate::judgment::EngineVerdict::Approve,
                confidence,
                abstained,
                abstention_reason: None,
                winning_candidate: Some(candidate.into()),
                verdict_probabilities: std::collections::BTreeMap::new(),
                criteria_scores: vec![],
                evidence_sufficient_prob: confidence,
                recommendation: String::new(),
                usage: None,
            }),
        }
    }

    #[test]
    fn classifier_requires_high_confidence_and_falls_back_to_heuristic() {
        let working = judge_ok("working", 0.95, false);
        assert_eq!(
            classify_stalled_attempt(Some(&working), "cargo test running", None),
            StallClassification::Working
        );

        let low_conf = judge_ok("working", 0.89, false);
        assert_eq!(
            classify_stalled_attempt(Some(&low_conf), "ambiguous output", None),
            StallClassification::Unknown
        );
        assert_eq!(
            classify_stalled_attempt(
                Some(&low_conf),
                "ambiguous output",
                Some("intervention_ask")
            ),
            StallClassification::BlockedOnPrompt
        );

        let abstained = judge_ok("crashed", 0.99, true);
        assert_eq!(
            classify_stalled_attempt(Some(&abstained), "uncertain", None),
            StallClassification::Unknown
        );

        let errored = MockJudge {
            result: Err(crate::judgment::JudgmentError::new(
                "UNAVAILABLE",
                "offline",
            )),
        };
        assert_eq!(
            classify_stalled_attempt(Some(&errored), "panic", Some("native_approval_declined")),
            StallClassification::BlockedOnPrompt
        );
        assert_eq!(
            classify_stalled_attempt(None, "silent", None),
            StallClassification::Unknown
        );
    }
}
