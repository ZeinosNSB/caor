//! Structured Inline Code Review Findings storage, lifecycle, line-drift
//! detection, and durable inbox dispatch.
//!
//! Findings are first-class SQLite records anchored to `(task_id, attempt_id,
//! task_rev, candidate_oid, file_path, line_start..line_end)`. They never bypass
//! `verification_seal`, `verification_evidence`, scoped MCP, or Operator approval.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use caor_protocol::observability::{FindingAuthorKind, FindingSeverity, FindingStatus};
use caor_protocol::output_contracts::ReviewFinding;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::engine::{reject, require};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[derive(Clone, Debug)]
pub struct CreateFindingInput<'a> {
    pub task_id: i64,
    pub attempt_id: i64,
    pub task_rev: i64,
    pub candidate_oid: &'a str,
    pub file_path: &'a str,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub anchor_context_sha256: Option<&'a str>,
    pub severity: FindingSeverity,
    pub description: &'a str,
    pub recommendation: Option<&'a str>,
    pub author_kind: FindingAuthorKind,
    pub author_id: &'a str,
    pub source_report_id: Option<i64>,
}

fn has_v2_tables(db: &Connection) -> Result<bool> {
    let ver: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok(ver >= 2)
}

fn validate_rel_path(path: &str) -> Result<String> {
    let clean = path.trim().trim_start_matches("./");
    require(
        !clean.is_empty()
            && clean.len() <= 512
            && !clean.starts_with('/')
            && !clean.contains('\0')
            && !clean.contains('\\')
            && !clean.chars().any(char::is_control)
            && !clean
                .split('/')
                .any(|s| s == ".." || s.eq_ignore_ascii_case(".git")),
        "INVALID_REQUEST",
        "finding file_path must be a clean relative path without traversal or .git",
    )?;
    Ok(clean.to_owned())
}

fn validate_oid(oid: &str) -> Result<()> {
    require(
        (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
        "INVALID_REQUEST",
        "candidate_oid must be a 40- or 64-char hex Git object ID",
    )
}

/// Inserts a structured review finding and its initial `created` audit event.
pub fn create(db: &Connection, input: &CreateFindingInput<'_>) -> Result<i64> {
    let path = validate_rel_path(input.file_path)?;
    validate_oid(input.candidate_oid)?;
    require(
        !input.description.trim().is_empty() && input.description.len() <= 4096,
        "INVALID_REQUEST",
        "finding description must be 1–4096 bytes",
    )?;
    require(
        !input.author_id.trim().is_empty() && input.author_id.len() <= 128,
        "INVALID_REQUEST",
        "author_id must be 1–128 bytes",
    )?;
    if let Some(rec) = input.recommendation {
        require(
            rec.len() <= 4096,
            "INVALID_REQUEST",
            "recommendation must be <= 4096 bytes",
        )?;
    }
    if let Some(sha) = input.anchor_context_sha256 {
        require(
            sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "INVALID_REQUEST",
            "anchor_context_sha256 must be a 64-char hex SHA-256",
        )?;
    }
    match (input.line_start, input.line_end) {
        (Some(s), Some(e)) => require(
            s >= 1 && e >= s,
            "INVALID_REQUEST",
            "line_end must be >= line_start >= 1",
        )?,
        (Some(s), None) => require(s >= 1, "INVALID_REQUEST", "line_start must be >= 1")?,
        (None, Some(_)) => {
            return reject("INVALID_REQUEST", "line_end requires line_start");
        }
        (None, None) => {}
    }
    let attempt_owner: Option<(i64, i64)> = db
        .query_row(
            "SELECT task_id, task_rev FROM attempt WHERE id = ?1",
            [input.attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((owner_task, owner_rev)) = attempt_owner else {
        return reject("NOT_FOUND", "target attempt not found");
    };
    require(
        owner_task == input.task_id && owner_rev == input.task_rev,
        "INVALID_REQUEST",
        "attempt_id does not belong to the specified (task_id, task_rev)",
    )?;
    let ts = now_ms();
    db.execute(
        "INSERT INTO review_finding(
            task_id, attempt_id, task_rev, candidate_oid, file_path,
            line_start, line_end, anchor_context_sha256, severity,
            description, recommendation, author_kind, author_id,
            source_report_id, status, created_at_ms, updated_at_ms
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,'open',?15,?15)",
        params![
            input.task_id,
            input.attempt_id,
            input.task_rev,
            input.candidate_oid,
            path,
            input.line_start,
            input.line_end.or(input.line_start),
            input.anchor_context_sha256,
            input.severity.as_str(),
            input.description.trim(),
            input.recommendation.map(str::trim),
            input.author_kind.as_str(),
            input.author_id,
            input.source_report_id,
            ts,
        ],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "INSERT INTO review_finding_event(finding_id, kind, actor, detail, ts_ms)
         VALUES (?1, 'created', ?2, ?3, ?4)",
        params![id, input.author_id, input.severity.as_str(), ts],
    )?;
    Ok(id)
}

/// Parses a reviewer location string (`path:line` or `path:start-end` or `path`)
/// into `(file_path, line_start, line_end)`.
pub fn parse_location(location: &str) -> (String, Option<i64>, Option<i64>) {
    let trimmed = location.trim();
    if let Some((path, span)) = trimmed.rsplit_once(':') {
        if let Some((a, b)) = span.split_once('-')
            && let (Ok(s), Ok(e)) = (a.parse::<i64>(), b.parse::<i64>())
            && s >= 1
            && e >= s
        {
            return (path.trim().to_owned(), Some(s), Some(e));
        }
        if let Ok(line) = span.parse::<i64>()
            && line >= 1
        {
            return (path.trim().to_owned(), Some(line), Some(line));
        }
    }
    (trimmed.to_owned(), None, None)
}

pub struct ReviewerIngestTarget<'a> {
    pub report_id: i64,
    pub task_id: i64,
    pub attempt_id: i64,
    pub task_rev: i64,
    pub candidate_oid: &'a str,
    pub author_id: &'a str,
}

/// Automatically extracts structured findings from a Reviewer agent's final
/// `RoleSpecificOutput::Reviewer` payload into `review_finding`.
pub fn ingest_from_reviewer_report(
    db: &Connection,
    target: &ReviewerIngestTarget<'_>,
    findings: &[ReviewFinding],
) -> Result<usize> {
    let mut inserted = 0;
    for f in findings {
        let (raw_path, line_start, line_end) = parse_location(&f.location);
        let Ok(clean_path) = validate_rel_path(&raw_path) else {
            continue;
        };
        let severity = match f.severity.as_str() {
            "blocking" => FindingSeverity::Blocking,
            "should_fix" => FindingSeverity::ShouldFix,
            _ => FindingSeverity::Note,
        };
        let recommendation =
            (!f.recommendation.trim().is_empty()).then_some(f.recommendation.as_str());
        let input = CreateFindingInput {
            task_id: target.task_id,
            attempt_id: target.attempt_id,
            task_rev: target.task_rev,
            candidate_oid: target.candidate_oid,
            file_path: &clean_path,
            line_start,
            line_end,
            anchor_context_sha256: None,
            severity,
            description: &f.issue,
            recommendation,
            author_kind: FindingAuthorKind::ReviewerAgent,
            author_id: target.author_id,
            source_report_id: Some(target.report_id),
        };
        if create(db, &input).is_ok() {
            inserted += 1;
        }
    }
    Ok(inserted)
}

/// Lists findings with `staleness` and `line_drifted` / remapped line numbers
/// relative to the task's latest candidate commit.
pub fn list(
    db: &Connection,
    task_id: Option<i64>,
    attempt_id: Option<i64>,
    status_filter: Option<FindingStatus>,
) -> Result<Value> {
    let status_str = status_filter.map(FindingStatus::as_str);
    let mut stmt = db.prepare(
        "SELECT id, task_id, attempt_id, task_rev, candidate_oid, file_path,
                line_start, line_end, severity, description, recommendation,
                author_kind, author_id, source_report_id, status,
                resolution_note, created_at_ms, updated_at_ms
         FROM review_finding
         WHERE (?1 IS NULL OR task_id = ?1)
           AND (?2 IS NULL OR attempt_id = ?2)
           AND (?3 IS NULL OR status = ?3)
         ORDER BY
           CASE severity WHEN 'blocking' THEN 0 WHEN 'should_fix' THEN 1 ELSE 2 END,
           file_path ASC,
           COALESCE(line_start, 0) ASC,
           id ASC
         LIMIT 200",
    )?;
    let mut items = Vec::new();
    let mut latest_cache = std::collections::HashMap::<i64, Option<(String, String)>>::new();
    let mut git_remaps_used: usize = 0;
    const MAX_GIT_REMAPS: usize = 32;
    let rows = stmt.query_map(params![task_id, attempt_id, status_str], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<i64>>(6)?,
            r.get::<_, Option<i64>>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, Option<String>>(10)?,
            r.get::<_, String>(11)?,
            r.get::<_, String>(12)?,
            r.get::<_, Option<i64>>(13)?,
            r.get::<_, String>(14)?,
            r.get::<_, Option<String>>(15)?,
            r.get::<_, i64>(16)?,
            r.get::<_, i64>(17)?,
        ))
    })?;

    for row in rows {
        let (
            id,
            tid,
            aid,
            trev,
            oid,
            file_path,
            line_start,
            line_end,
            severity,
            description,
            recommendation,
            author_kind,
            author_id,
            source_report_id,
            status,
            resolution_note,
            created_at_ms,
            updated_at_ms,
        ) = row?;

        let latest = if let Some(cached) = latest_cache.get(&tid) {
            cached.clone()
        } else {
            let fetched = latest_candidate_for_task(db, tid)?;
            latest_cache.insert(tid, fetched.clone());
            fetched
        };
        let (staleness, remapped_start, remapped_end, line_drifted) =
            if let Some((common_dir, latest_oid)) = &latest {
                if latest_oid == &oid {
                    ("current", line_start, line_end, false)
                } else if let Some(ls) = line_start
                    && git_remaps_used < MAX_GIT_REMAPS
                {
                    git_remaps_used += 1;
                    let le = line_end.unwrap_or(ls);
                    match crate::git_delivery::remap_line_range(
                        Path::new(common_dir),
                        &oid,
                        latest_oid,
                        &file_path,
                        ls,
                        le,
                    ) {
                        Ok(r) => (
                            "prior_candidate",
                            Some(r.line_start),
                            Some(r.line_end),
                            r.drifted,
                        ),
                        Err(_) => ("prior_candidate", line_start, line_end, true),
                    }
                } else {
                    (
                        "prior_candidate",
                        line_start,
                        line_end,
                        line_start.is_some(),
                    )
                }
            } else {
                ("current", line_start, line_end, false)
            };

        items.push(json!({
            "id": id,
            "task_id": tid,
            "attempt_id": aid,
            "task_rev": trev,
            "candidate_oid": oid,
            "file_path": file_path,
            "line_start": line_start,
            "line_end": line_end,
            "remapped_line_start": remapped_start,
            "remapped_line_end": remapped_end,
            "staleness": staleness,
            "line_drifted": line_drifted,
            "severity": severity,
            "description": description,
            "recommendation": recommendation,
            "author_kind": author_kind,
            "author_id": author_id,
            "source_report_id": source_report_id,
            "status": status,
            "resolution_note": resolution_note,
            "created_at_ms": created_at_ms,
            "updated_at_ms": updated_at_ms,
        }));
    }
    Ok(json!({ "findings": items }))
}

fn latest_candidate_for_task(db: &Connection, task_id: i64) -> Result<Option<(String, String)>> {
    db.query_row(
        "SELECT r.git_common_dir, w.candidate_oid
         FROM attempt a
         JOIN git_worktree w ON w.attempt_id = a.id
         JOIN git_repo r ON r.id = w.repo_id
         WHERE a.task_id = ?1 AND w.candidate_oid IS NOT NULL
         ORDER BY a.id DESC, w.id DESC
         LIMIT 1",
        [task_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Transitions a finding's status and records an audit event.
pub fn resolve(
    db: &Connection,
    finding_id: i64,
    status: FindingStatus,
    resolution_note: Option<&str>,
    actor: &str,
) -> Result<Value> {
    if let Some(note) = resolution_note {
        require(
            note.len() <= 2048,
            "INVALID_REQUEST",
            "resolution_note must be <= 2048 bytes",
        )?;
    }
    let ts = now_ms();
    let updated = db.execute(
        "UPDATE review_finding
         SET status = ?2, resolution_note = COALESCE(?3, resolution_note), updated_at_ms = ?4
         WHERE id = ?1",
        params![finding_id, status.as_str(), resolution_note, ts],
    )?;
    if updated != 1 {
        return reject("NOT_FOUND", "review finding not found");
    }
    db.execute(
        "INSERT INTO review_finding_event(finding_id, kind, actor, detail, ts_ms)
         VALUES (?1, 'status_changed', ?2, ?3, ?4)",
        params![finding_id, actor, status.as_str(), ts],
    )?;
    Ok(json!({
        "finding_id": finding_id,
        "status": status.as_str(),
        "updated_at_ms": ts,
    }))
}

/// Dispatches selected open/acknowledged findings to the supervisor durable inbox
/// for the target attempt (never via terminal prompt injection) and records
/// `dispatched` audit events.
pub fn send_to_agent(
    db: &Connection,
    attempt_id: i64,
    finding_ids: &[i64],
    actor: &str,
) -> Result<Value> {
    let unique_ids: Vec<i64> = finding_ids
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    require(
        !unique_ids.is_empty() && unique_ids.len() <= 50,
        "INVALID_REQUEST",
        "finding_ids must contain 1–50 distinct items",
    )?;
    let target_task_id: Option<i64> = db
        .query_row(
            "SELECT task_id FROM attempt WHERE id = ?1",
            [attempt_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(target_task_id) = target_task_id else {
        return reject("NOT_FOUND", "target attempt not found");
    };
    let mut payload_findings = Vec::new();
    for &fid in &unique_ids {
        let row = db
            .query_row(
                "SELECT id, task_id, candidate_oid, file_path, line_start, line_end,
                        severity, description, recommendation, status
                 FROM review_finding WHERE id = ?1",
                [fid],
                |r| {
                    Ok((
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(9)?,
                        json!({
                            "id": r.get::<_, i64>(0)?,
                            "task_id": r.get::<_, i64>(1)?,
                            "candidate_oid": r.get::<_, String>(2)?,
                            "file_path": r.get::<_, String>(3)?,
                            "line_start": r.get::<_, Option<i64>>(4)?,
                            "line_end": r.get::<_, Option<i64>>(5)?,
                            "severity": r.get::<_, String>(6)?,
                            "description": r.get::<_, String>(7)?,
                            "recommendation": r.get::<_, Option<String>>(8)?,
                            "status": r.get::<_, String>(9)?,
                        }),
                    ))
                },
            )
            .optional()?;
        let Some((f_task_id, f_status, item)) = row else {
            return reject("NOT_FOUND", "one or more review findings not found");
        };
        require(
            f_task_id == target_task_id,
            "INVALID_REQUEST",
            "finding does not belong to the target attempt's task",
        )?;
        require(
            matches!(f_status.as_str(), "open" | "acknowledged"),
            "CONFLICT",
            "only open or acknowledged findings may be dispatched",
        )?;
        payload_findings.push(item);
    }

    let body = serde_json::to_string(&json!({
        "kind": "review_findings",
        "from": actor,
        "findings": payload_findings,
    }))?;
    // Deliver to the supervisor inbox for this attempt so the supervisor coordinates rework.
    db.execute(
        "INSERT INTO inbox(attempt_id, recipient, kind, body) VALUES (?1, 'supervisor', 'review_findings', ?2)",
        params![attempt_id, body],
    )?;
    let message_id = db.last_insert_rowid();
    let ts = now_ms();
    for &fid in &unique_ids {
        db.execute(
            "INSERT INTO review_finding_event(finding_id, kind, actor, detail, ts_ms)
             VALUES (?1, 'dispatched', ?2, ?3, ?4)",
            params![fid, actor, format!("inbox:{message_id}"), ts],
        )?;
    }
    Ok(json!({
        "dispatched": unique_ids.len(),
        "attempt_id": attempt_id,
        "message_id": message_id,
    }))
}

/// Compact finding counts for `review.queue` and `caor-projection.json`.
/// Safe on unmigrated v1 quarantined databases.
pub fn counts_for_attempt(db: &Connection, attempt_id: i64) -> Result<Value> {
    if !has_v2_tables(db)? {
        return Ok(json!({ "open": 0, "blocking": 0, "should_fix": 0, "note": 0 }));
    }
    let (open, blocking, should_fix, note): (i64, i64, i64, i64) = db.query_row(
        "SELECT
            SUM(CASE WHEN status = 'open' THEN 1 ELSE 0 END),
            SUM(CASE WHEN status = 'open' AND severity = 'blocking' THEN 1 ELSE 0 END),
            SUM(CASE WHEN status = 'open' AND severity = 'should_fix' THEN 1 ELSE 0 END),
            SUM(CASE WHEN status = 'open' AND severity = 'note' THEN 1 ELSE 0 END)
         FROM review_finding WHERE attempt_id = ?1",
        [attempt_id],
        |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        },
    )?;
    Ok(json!({
        "open": open,
        "blocking": blocking,
        "should_fix": should_fix,
        "note": note,
    }))
}

/// Compact summary of open findings across active tasks for `caor-projection.json`.
/// Safe on unmigrated v1 quarantined databases.
pub fn summary_for_projection(db: &Connection) -> Result<Value> {
    if !has_v2_tables(db)? {
        return Ok(json!({ "open": [] }));
    }
    let mut stmt = db.prepare_cached(
        "SELECT id, task_id, attempt_id, candidate_oid, file_path, line_start, line_end,
                severity, description, author_kind, status
         FROM review_finding
         WHERE status IN ('open', 'acknowledged')
         ORDER BY
           CASE severity WHEN 'blocking' THEN 0 WHEN 'should_fix' THEN 1 ELSE 2 END,
           updated_at_ms DESC
         LIMIT 50",
    )?;
    let open: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "task_id": r.get::<_, i64>(1)?,
                "attempt_id": r.get::<_, i64>(2)?,
                "candidate_oid": r.get::<_, String>(3)?,
                "file_path": r.get::<_, String>(4)?,
                "line_start": r.get::<_, Option<i64>>(5)?,
                "line_end": r.get::<_, Option<i64>>(6)?,
                "severity": r.get::<_, String>(7)?,
                "description": r.get::<_, String>(8)?,
                "author_kind": r.get::<_, String>(9)?,
                "status": r.get::<_, String>(10)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({ "open": open }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;

    #[test]
    fn parse_location_handles_file_line_and_range() {
        assert_eq!(
            parse_location("src/lib.rs:42"),
            ("src/lib.rs".into(), Some(42), Some(42))
        );
        assert_eq!(
            parse_location("src/lib.rs:10-25"),
            ("src/lib.rs".into(), Some(10), Some(25))
        );
        assert_eq!(
            parse_location("src/lib.rs"),
            ("src/lib.rs".into(), None, None)
        );
    }

    #[test]
    fn finding_lifecycle_create_resolve_and_dispatch_to_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::initialize(dir.path()).unwrap();
        let db = engine.connect().unwrap();
        db.execute(
            "INSERT INTO objective(id, goal, criterion) VALUES (1, 'g', 'c')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO task(id, objective_id, revision, brief, criterion, state)
             VALUES (1, 1, 1, 'b', 'c', 'reported')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO attempt(id, task_id, task_rev, state, scope_kind)
             VALUES (1, 1, 1, 'reported', 'worktree')",
            [],
        )
        .unwrap();

        let oid = "0123456789abcdef0123456789abcdef01234567";
        let fid = create(
            &db,
            &CreateFindingInput {
                task_id: 1,
                attempt_id: 1,
                task_rev: 1,
                candidate_oid: oid,
                file_path: "src/main.rs",
                line_start: Some(12),
                line_end: Some(15),
                anchor_context_sha256: None,
                severity: FindingSeverity::Blocking,
                description: "Missing error check",
                recommendation: Some("Return Result"),
                author_kind: FindingAuthorKind::Operator,
                author_id: "operator",
                source_report_id: None,
            },
        )
        .unwrap();

        let counts = counts_for_attempt(&db, 1).unwrap();
        assert_eq!(counts["open"], 1);
        assert_eq!(counts["blocking"], 1);

        // Dispatch to durable inbox (never terminal prompt injection).
        let dispatched = send_to_agent(&db, 1, &[fid], "operator").unwrap();
        assert_eq!(dispatched["dispatched"], 1);
        let inbox_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM inbox WHERE attempt_id=1 AND kind='review_findings'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_count, 1);

        // Resolve finding and verify counts drop to 0.
        resolve(
            &db,
            fid,
            FindingStatus::Resolved,
            Some("fixed in rev 2"),
            "operator",
        )
        .unwrap();
        let counts_after = counts_for_attempt(&db, 1).unwrap();
        assert_eq!(counts_after["open"], 0);
    }

    #[test]
    fn u0_hunk_remapper_shifts_and_detects_drift() {
        let diff = "@@ -5,0 +6,3 @@\n+a\n+b\n+c\n";
        let shifted = crate::git_delivery::remap_line_range_from_diff_for_test(diff, 10, 12);
        assert_eq!(shifted.line_start, 13);
        assert_eq!(shifted.line_end, 15);
        assert!(!shifted.drifted);

        let diff_overlap = "@@ -10,2 +10,4 @@\n-x\n-y\n+a\n+b\n+c\n+d\n";
        let drifted =
            crate::git_delivery::remap_line_range_from_diff_for_test(diff_overlap, 11, 13);
        assert!(drifted.drifted);
    }
}
