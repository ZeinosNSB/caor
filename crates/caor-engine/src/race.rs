use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::{Engine, event, external_mutation_held, reject, require, validate_text};
use crate::git_delivery as git;
use crate::history::History;
use crate::judgment::{
    EngineVerdict, JudgmentCandidate, JudgmentCriterion, JudgmentMode, JudgmentProvider,
    JudgmentRequest, JudgmentResult,
};
use crate::protocol::Actor;
use crate::worker_roles::RoleScope;

const MIN_RACE_CANDIDATES: usize = 2;
const MAX_RACE_CANDIDATES: usize = 4;
const MAX_STATE_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RaceCandidateSpec {
    pub label: String,
    pub brief: String,
    pub criterion: String,
    #[serde(default)]
    pub worker_role: Option<String>,
    pub worker_profile_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RaceCreateSpec {
    pub name: String,
    pub scope: RoleScope,
    #[serde(default)]
    pub criteria: Vec<JudgmentCriterion>,
    pub candidates: Vec<RaceCandidateSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RaceResolveSpec {
    pub group_id: i64,
    #[serde(default)]
    pub winning_task_id: Option<i64>,
    #[serde(default)]
    pub retry_judge: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

fn valid_label(label: &str) -> bool {
    (1..=64).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn resolve_judgment_provider(engine: &Engine) -> Option<Arc<dyn JudgmentProvider>> {
    crate::judgment::resolve_provider(engine)
}

pub fn create(engine: &Engine, db: &Connection, spec: &RaceCreateSpec) -> Result<Value> {
    validate_text(&spec.name)?;
    require(
        (MIN_RACE_CANDIDATES..=MAX_RACE_CANDIDATES).contains(&spec.candidates.len()),
        "INVALID_REQUEST",
        "race requires 2..=4 candidates",
    )?;
    require(
        spec.criteria.len() <= 8,
        "INVALID_REQUEST",
        "race supports at most 8 judgment criteria",
    )?;
    for c in &spec.criteria {
        require(
            valid_label(&c.id)
                && !c.instructions.trim().is_empty()
                && (2..=10).contains(&c.rubric.len())
                && c.rubric.iter().all(|lvl| !lvl.trim().is_empty()),
            "INVALID_REQUEST",
            "each criterion requires a valid id, instructions, and 2..=10 non-empty rubric levels",
        )?;
    }

    let history = History::load(db)?;
    require(
        !external_mutation_held(db)?,
        "RECOVERY_HOLD",
        "race creation is held for restored history",
    )?;
    require(
        !crate::operator_lifecycle::objective_is_completed(db)?,
        "OBJECTIVE_COMPLETED",
        "objective already completed",
    )?;
    let run_row: Option<(i64, String, String)> = db
        .query_row(
            "SELECT r.id, p.policy, r.profile_snapshots
             FROM automation_run r
             JOIN automation_policy p
               ON p.generation=r.generation AND p.revision=r.policy_revision
             JOIN history h
               ON h.generation=r.generation AND h.mode='active' AND h.recovery_id IS NULL
             LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((run_id, policy_json, profiles_json)) = run_row else {
        return reject(
            "CONFLICT",
            "an active automation run is required for race.create",
        );
    };
    let policy: crate::automation::AutomationPolicy = serde_json::from_str(&policy_json)?;
    let profiles: Value = serde_json::from_str(&profiles_json)?;
    let approved_workers = profiles["workers"]
        .as_array()
        .context("approved worker profiles array")?;

    let existing_tasks: i64 =
        db.query_row("SELECT count(*) FROM task WHERE objective_id=1", [], |r| {
            r.get(0)
        })?;
    require(
        existing_tasks + spec.candidates.len() as i64 <= i64::from(policy.limits.max_tasks),
        "TASK_LIMIT",
        "race candidates exceed policy max_tasks limit",
    )?;

    // Validate shared scope against policy write_scopes (worktree required for verified candidates).
    let RoleScope::Worktree { paths } = &spec.scope else {
        return reject(
            "INVALID_SCOPE",
            "race mode requires a worktree scope so each candidate is verified",
        );
    };
    require(
        !paths.is_empty() && !policy.write_scopes.is_empty(),
        "SCOPE_VIOLATION",
        "worktree race requires approved policy write_scopes",
    )?;
    let requested = git::normalize_scope(&paths.join(","))?;
    for part in requested.split(',') {
        let allowed = policy.write_scopes.iter().any(|allowed| {
            allowed == "." || part == allowed || part.starts_with(&format!("{allowed}/"))
        });
        require(
            allowed,
            "SCOPE_VIOLATION",
            "race scope exceeds approved policy write_scopes",
        )?;
    }

    let mut labels = BTreeSet::new();
    let mut resolved_members = Vec::with_capacity(spec.candidates.len());
    let registry = engine.role_registry()?;
    for cand in &spec.candidates {
        require(
            valid_label(&cand.label) && labels.insert(cand.label.as_str()),
            "INVALID_REQUEST",
            "race candidate labels must be unique alphanumeric identifiers",
        )?;
        validate_text(&cand.brief)?;
        validate_text(&cand.criterion)?;
        let profile = approved_workers
            .iter()
            .find(|p| p["id"].as_str() == Some(cand.worker_profile_id.as_str()))
            .cloned()
            .ok_or(crate::engine::Rejected(
                "PROFILE_RUNTIME_MISMATCH",
                "race candidate worker_profile_id is not approved by policy",
            ))?;
        let is_writable = matches!(spec.scope, RoleScope::Worktree { .. });
        require(
            !is_writable || profile["work_scope"] == "worktree",
            "PROFILE_SCOPE_CONFLICT",
            "worktree race candidate requires a worktree-scoped worker profile",
        )?;
        let role_alias = cand.worker_role.as_deref().unwrap_or("coder");
        let role_def = registry.get(role_alias).ok_or(crate::engine::Rejected(
            "INVALID_REQUEST",
            "unknown worker_role alias for race candidate",
        ))?;
        let role_snap = crate::worker_roles::RoleSnapshot {
            name: role_def.display_name.clone(),
            source: crate::worker_roles::RoleSource::Preset {
                id: role_def.alias.clone(),
                revision: 1,
            },
            instructions: role_def.instructions.clone(),
            output_contract: Some(role_def.output_contract),
            capabilities: role_def.capabilities.clone(),
        };
        resolved_members.push((cand, role_snap, profile));
    }

    let scope_json = serde_json::to_string(&spec.scope)?;
    let criteria_json = serde_json::to_string(&spec.criteria)?;
    db.execute(
        "INSERT INTO race_group(run_id, generation, name, scope_json, criteria_json, state)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open')",
        params![
            run_id,
            history.id.generation,
            spec.name,
            scope_json,
            criteria_json
        ],
    )?;
    let group_id = db.last_insert_rowid();

    let mut members = Vec::with_capacity(resolved_members.len());
    for (cand, role_snap, profile) in resolved_members {
        let task_id = crate::engine::create_task(db, &cand.brief, &cand.criterion)?;
        db.execute(
            "INSERT INTO automation_task_revision(task_id,task_rev,run_id,brief,criterion,worker_role,scope,worker_profile)
             VALUES (?1,1,?2,?3,?4,?5,?6,?7)",
            params![
                task_id,
                run_id,
                cand.brief,
                cand.criterion,
                serde_json::to_string(&role_snap)?,
                scope_json,
                serde_json::to_string(&profile)?,
            ],
        )?;
        db.execute(
            "INSERT INTO race_member(group_id, task_id, task_rev, label)
             VALUES (?1, ?2, 1, ?3)",
            params![group_id, task_id, cand.label],
        )?;
        members.push(json!({
            "label": cand.label,
            "task_id": task_id,
            "task_rev": 1,
            "worker_profile_id": cand.worker_profile_id,
        }));
    }
    event(db, "race.created", group_id)?;
    Ok(json!({
        "group_id": group_id,
        "name": spec.name,
        "state": "open",
        "members": members,
    }))
}

pub fn status(db: &Connection, group_id: i64) -> Result<Value> {
    let group_row: Option<(String, String, String, String)> = db
        .query_row(
            "SELECT name, state, scope_json, criteria_json FROM race_group WHERE id=?1",
            [group_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((name, state, scope_json, criteria_json)) = group_row else {
        return reject("NOT_FOUND", "unknown race group");
    };
    let mut stmt = db.prepare_cached(
        "SELECT m.task_id, m.task_rev, m.label, t.state,
                a.id, d.final_report_id, c.commit_oid,
                (t.revision = m.task_rev
                 AND t.state IN ('reported','accepted')
                 AND a.state = 'reported' AND a.cancel_requested = 0
                 AND r.kind = 'final'
                 AND c.generation = g.generation
                 AND NOT EXISTS(SELECT 1 FROM report_rejection re WHERE re.report_id = r.id)
                 AND EXISTS (
                     SELECT 1 FROM automatic_verification v
                     JOIN git_worktree w ON w.id = c.worktree_id AND w.attempt_id = a.id
                       AND w.candidate_oid = c.commit_oid
                     JOIN verification_seal s ON s.attempt_id = a.id
                       AND s.task_id = m.task_id AND s.task_rev = m.task_rev
                       AND s.worktree_id = w.id AND s.generation = g.generation
                       AND s.commit_oid = c.commit_oid AND s.profile = v.profile
                     JOIN git_operation o ON o.operation_id = s.operation_id
                       AND o.kind = 'verify' AND o.phase = 'applied'
                     JOIN verification_evidence e ON e.operation_id = s.operation_id
                       AND e.outcome = 'passed'
                     WHERE v.report_id = r.id AND v.disposition = 'admitted'
                 )) AS verified
         FROM race_member m
         JOIN race_group g ON g.id = m.group_id
         JOIN task t ON t.id = m.task_id
         LEFT JOIN attempt a ON a.id = (
             SELECT MAX(id) FROM attempt WHERE task_id = m.task_id AND task_rev = m.task_rev
         )
         LEFT JOIN delegation d ON d.attempt_id = a.id
         LEFT JOIN report r ON r.id = d.final_report_id AND r.attempt_id = a.id
         LEFT JOIN report_candidate c ON c.report_id = r.id AND c.attempt_id = a.id
         WHERE m.group_id = ?1
         ORDER BY m.task_id",
    )?;
    let members = stmt
        .query_map([group_id], |r| {
            Ok(json!({
                "task_id": r.get::<_, i64>(0)?,
                "task_rev": r.get::<_, i64>(1)?,
                "label": r.get::<_, String>(2)?,
                "task_state": r.get::<_, String>(3)?,
                "attempt_id": r.get::<_, Option<i64>>(4)?,
                "report_id": r.get::<_, Option<i64>>(5)?,
                "candidate_oid": r.get::<_, Option<String>>(6)?,
                "verified": r.get::<_, bool>(7)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let decision: Option<Value> = db
        .query_row(
            "SELECT status, winning_task_id, winning_report_id, winning_commit_oid,
                    verdict, confidence, evidence_sufficient_prob, provider, model, recommendation
             FROM race_decision WHERE group_id=?1",
            [group_id],
            |r| {
                Ok(json!({
                    "status": r.get::<_, String>(0)?,
                    "winning_task_id": r.get::<_, Option<i64>>(1)?,
                    "winning_report_id": r.get::<_, Option<i64>>(2)?,
                    "winning_commit_oid": r.get::<_, Option<String>>(3)?,
                    "verdict": r.get::<_, String>(4)?,
                    "confidence": r.get::<_, f64>(5)?,
                    "evidence_sufficient_prob": r.get::<_, f64>(6)?,
                    "provider": r.get::<_, String>(7)?,
                    "model": r.get::<_, String>(8)?,
                    "recommendation": r.get::<_, String>(9)?,
                }))
            },
        )
        .optional()?;

    Ok(json!({
        "group_id": group_id,
        "name": name,
        "state": state,
        "scope": serde_json::from_str::<Value>(&scope_json)?,
        "criteria": serde_json::from_str::<Value>(&criteria_json)?,
        "members": members,
        "decision": decision,
    }))
}

struct VerifiedMember {
    task_id: i64,
    label: String,
    report_id: i64,
    commit_oid: String,
    summary: String,
}

struct DecisionRecord<'a> {
    group_id: i64,
    status: &'a str,
    group_state: &'a str,
    winner: Option<&'a VerifiedMember>,
    verdict: &'a str,
    confidence: f64,
    evidence_sufficient_prob: f64,
    provider: &'a str,
    model: &'a str,
    recommendation: &'a str,
    summary_json: &'a str,
}

fn persist_decision(db: &Connection, rec: DecisionRecord<'_>) -> Result<bool> {
    if external_mutation_held(db)? || crate::operator_lifecycle::objective_is_completed(db)? {
        return Ok(false);
    }
    let still_open: bool = db
        .query_row(
            "SELECT state = 'open' FROM race_group WHERE id=?1",
            [rec.group_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if !still_open {
        return Ok(false);
    }
    if let Some(winner) = rec.winner {
        let valid: bool = db.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM race_member m
                 JOIN race_group g ON g.id=m.group_id
                 JOIN task t ON t.id=m.task_id AND t.revision=m.task_rev
                   AND t.state IN ('reported','accepted')
                 JOIN attempt a ON a.task_id=m.task_id AND a.task_rev=m.task_rev
                   AND a.state='reported' AND a.cancel_requested=0
                 JOIN delegation d ON d.attempt_id=a.id
                 JOIN report r ON r.id=d.final_report_id AND r.attempt_id=a.id AND r.kind='final'
                 JOIN report_candidate c ON c.report_id=r.id AND c.attempt_id=a.id
                   AND c.generation=g.generation
                 JOIN git_worktree w ON w.id=c.worktree_id AND w.attempt_id=a.id
                   AND w.candidate_oid=c.commit_oid
                 JOIN automatic_verification v ON v.report_id=r.id AND v.disposition='admitted'
                 WHERE m.group_id=?1 AND m.task_id=?2 AND r.id=?3 AND c.commit_oid=?4
                   AND NOT EXISTS(SELECT 1 FROM report_rejection re WHERE re.report_id=r.id)
             )",
            params![
                rec.group_id,
                winner.task_id,
                winner.report_id,
                winner.commit_oid
            ],
            |r| r.get(0),
        )?;
        if !valid {
            return Ok(false);
        }
    }
    db.execute(
        "INSERT INTO race_decision(
            group_id, status, winning_task_id, winning_report_id, winning_commit_oid,
            verdict, confidence, evidence_sufficient_prob, provider, model, recommendation, summary_json
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            rec.group_id,
            rec.status,
            rec.winner.map(|w| w.task_id),
            rec.winner.map(|w| w.report_id),
            rec.winner.map(|w| w.commit_oid.as_str()),
            rec.verdict,
            rec.confidence,
            rec.evidence_sufficient_prob,
            rec.provider,
            rec.model,
            rec.recommendation,
            rec.summary_json,
        ],
    )?;
    db.execute(
        "UPDATE race_group SET state=?1 WHERE id=?2",
        params![rec.group_state, rec.group_id],
    )?;
    let event_kind = if rec.group_state == "judged" {
        "race.judged"
    } else {
        "race.needs_supervisor"
    };
    event(db, event_kind, rec.group_id)?;
    Ok(true)
}

fn build_state_payload(name: &str, members: &[VerifiedMember]) -> String {
    let mut out = format!("Race group: {name}\nVerified candidates:\n");
    for m in members {
        let entry = format!(
            "- label={} task_id={} report_id={} commit_oid={}\n  summary: {}\n",
            m.label,
            m.task_id,
            m.report_id,
            m.commit_oid,
            m.summary.chars().take(1024).collect::<String>()
        );
        if out.len() + entry.len() > MAX_STATE_BYTES {
            break;
        }
        out.push_str(&entry);
    }
    out
}

fn classify_judgment(
    mode: JudgmentMode,
    verified: &[VerifiedMember],
    result: &JudgmentResult,
) -> (&'static str, &'static str, Option<usize>) {
    if result.abstained || result.verdict != EngineVerdict::Approve {
        return ("abstained", "needs_supervisor", None);
    }
    match mode {
        JudgmentMode::CompareCandidates => {
            let Some(label) = result.winning_candidate.as_deref() else {
                return ("abstained", "needs_supervisor", None);
            };
            match verified.iter().position(|m| m.label == label) {
                Some(idx) => ("winner_selected", "judged", Some(idx)),
                None => ("abstained", "needs_supervisor", None),
            }
        }
        JudgmentMode::EvaluateEvidence if verified.len() == 1 => {
            ("winner_selected", "judged", Some(0))
        }
        _ => ("abstained", "needs_supervisor", None),
    }
}

pub fn maybe_evaluate_open(engine: &Engine) -> Result<bool> {
    let mut db = engine.connect()?;
    if engine.restore_quarantined()
        || external_mutation_held(&db)?
        || crate::operator_lifecycle::objective_is_completed(&db)?
    {
        return Ok(false);
    }
    let open_groups: Vec<(i64, String, String)> = db
        .prepare_cached(
            "SELECT g.id, g.name, g.criteria_json
             FROM race_group g
             JOIN history h ON h.generation=g.generation AND h.mode='active' AND h.recovery_id IS NULL
             WHERE g.state='open'
             ORDER BY g.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    for (group_id, name, criteria_json) in open_groups {
        let still_running: bool = db.query_row(
            &format!(
                "SELECT EXISTS(
                     SELECT 1 FROM race_member m
                     JOIN task t ON t.id=m.task_id
                     WHERE m.group_id=?1 AND t.state IN ('ready','queued','active','cancelling')
                 ) OR EXISTS(
                     SELECT 1 FROM race_member m
                     JOIN (SELECT a.*, ({} OR EXISTS(
                         SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                         WHERE g.attempt_id=a.id AND {})) live FROM attempt a) a
                       ON a.task_id=m.task_id AND a.task_rev=m.task_rev
                     WHERE m.group_id=?1 AND a.live
                 )",
                crate::recovery::ACTIVE_ATTEMPT,
                crate::recovery::OCCUPIED_RUN
            ),
            [group_id],
            |r| r.get(0),
        )?;
        if still_running {
            continue;
        }

        let verified: Vec<VerifiedMember> = db
            .prepare_cached(
                "SELECT m.task_id, m.label, r.id, c.commit_oid, r.summary
                 FROM race_member m
                 JOIN race_group g ON g.id=m.group_id
                 JOIN task t ON t.id=m.task_id AND t.revision=m.task_rev
                   AND t.state IN ('reported','accepted')
                 JOIN attempt a ON a.task_id=m.task_id AND a.task_rev=m.task_rev
                   AND a.state='reported' AND a.cancel_requested=0
                 JOIN delegation d ON d.attempt_id=a.id
                 JOIN report r ON r.id=d.final_report_id AND r.attempt_id=a.id AND r.kind='final'
                 JOIN report_candidate c ON c.report_id=r.id AND c.attempt_id=a.id
                   AND c.generation=g.generation
                 JOIN git_worktree w ON w.id=c.worktree_id AND w.attempt_id=a.id
                   AND w.candidate_oid=c.commit_oid
                 JOIN automatic_verification v ON v.report_id=r.id AND v.disposition='admitted'
                 WHERE m.group_id=?1
                   AND NOT EXISTS(SELECT 1 FROM report_rejection re WHERE re.report_id=r.id)
                   AND NOT EXISTS(SELECT 1 FROM attempt newer WHERE newer.task_id=m.task_id AND newer.id>a.id)
                   AND EXISTS(
                       SELECT 1 FROM verification_seal s
                       JOIN git_operation o ON o.operation_id=s.operation_id
                         AND o.kind='verify' AND o.phase='applied'
                       JOIN verification_evidence e ON e.operation_id=s.operation_id
                         AND e.outcome='passed'
                       WHERE s.attempt_id=a.id AND s.task_id=m.task_id AND s.task_rev=m.task_rev
                         AND s.worktree_id=w.id AND s.generation=g.generation
                         AND s.commit_oid=c.commit_oid AND s.profile=v.profile
                   )
                 ORDER BY m.task_id",
            )?
            .query_map([group_id], |r| {
                Ok(VerifiedMember {
                    task_id: r.get(0)?,
                    label: r.get(1)?,
                    report_id: r.get(2)?,
                    commit_oid: r.get(3)?,
                    summary: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        if verified.is_empty() {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let persisted = persist_decision(
                &tx,
                DecisionRecord {
                    group_id,
                    status: "provider_error",
                    group_state: "needs_supervisor",
                    winner: None,
                    verdict: "abstain",
                    confidence: 0.0,
                    evidence_sufficient_prob: 0.0,
                    provider: "engine",
                    model: "none",
                    recommendation: "No verified race candidates available; Supervisor must decide next action.",
                    summary_json: r#"{"reason":"no_verified_candidates"}"#,
                },
            )?;
            if persisted {
                tx.commit()?;
                return Ok(true);
            }
            continue;
        }

        let Some(provider) = resolve_judgment_provider(engine) else {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let persisted = persist_decision(
                &tx,
                DecisionRecord {
                    group_id,
                    status: "provider_unavailable",
                    group_state: "needs_supervisor",
                    winner: None,
                    verdict: "abstain",
                    confidence: 0.0,
                    evidence_sufficient_prob: 0.0,
                    provider: "none",
                    model: "none",
                    recommendation: "TypeSafe judgment provider is not configured; Supervisor must choose or retry.",
                    summary_json: r#"{"reason":"judgment_unconfigured"}"#,
                },
            )?;
            if persisted {
                tx.commit()?;
                return Ok(true);
            }
            continue;
        };

        let criteria: Vec<JudgmentCriterion> = serde_json::from_str(&criteria_json)?;
        let mode = if verified.len() >= 2 {
            JudgmentMode::CompareCandidates
        } else {
            JudgmentMode::EvaluateEvidence
        };
        let candidates = if mode == JudgmentMode::CompareCandidates {
            verified
                .iter()
                .map(|m| JudgmentCandidate {
                    id: m.label.clone(),
                    description: format!(
                        "task {} commit {} — {}",
                        m.task_id,
                        m.commit_oid,
                        m.summary.chars().take(512).collect::<String>()
                    ),
                })
                .collect()
        } else {
            vec![]
        };
        let req = JudgmentRequest {
            mode,
            state: build_state_payload(&name, &verified),
            criteria,
            candidates,
            abstain_threshold: None,
        };

        let (tx, persisted) = match provider.evaluate(&req) {
            Ok(result) => {
                let (status, group_state, winner_idx) = classify_judgment(mode, &verified, &result);
                let winner = winner_idx.map(|i| &verified[i]);
                let summary_json = serde_json::to_string(&result)?;
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let persisted = persist_decision(
                    &tx,
                    DecisionRecord {
                        group_id,
                        status,
                        group_state,
                        winner,
                        verdict: result.verdict.as_str(),
                        confidence: result.confidence,
                        evidence_sufficient_prob: result.evidence_sufficient_prob,
                        provider: &result.provider,
                        model: &result.model,
                        recommendation: &result.recommendation,
                        summary_json: &summary_json,
                    },
                )?;
                (tx, persisted)
            }
            Err(err) => {
                let err_json = serde_json::to_string(&json!({
                    "error_code": err.code,
                    "error_message": err.message,
                }))?;
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let persisted = persist_decision(
                    &tx,
                    DecisionRecord {
                        group_id,
                        status: "provider_error",
                        group_state: "needs_supervisor",
                        winner: None,
                        verdict: "abstain",
                        confidence: 0.0,
                        evidence_sufficient_prob: 0.0,
                        provider: provider.name(),
                        model: "unknown",
                        recommendation: "Judgment provider failed; Supervisor must review candidates directly.",
                        summary_json: &err_json,
                    },
                )?;
                (tx, persisted)
            }
        };
        if persisted {
            tx.commit()?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn losing_tasks(db: &Connection) -> Result<BTreeSet<i64>> {
    let mut losers = BTreeSet::new();
    let mut stmt = db.prepare_cached(
        "SELECT m.task_id
         FROM race_member m
         JOIN race_group g ON g.id = m.group_id
         JOIN history h ON h.generation = g.generation AND h.mode = 'active' AND h.recovery_id IS NULL
         JOIN race_decision d ON d.group_id = m.group_id
         WHERE d.status = 'winner_selected'
           AND m.task_id <> d.winning_task_id",
    )?;
    for row in stmt.query_map([], |r| r.get::<_, i64>(0))? {
        losers.insert(row?);
    }
    Ok(losers)
}

pub fn projection(db: &Connection) -> Result<Vec<Value>> {
    let ids: Vec<i64> = db
        .prepare_cached(
            "SELECT g.id
             FROM race_group g
             JOIN history h ON h.generation = g.generation AND h.mode = 'active'
             ORDER BY g.id DESC
             LIMIT 16",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(status(db, id)?);
    }
    Ok(out)
}

pub fn resolve(db: &Connection, actor: Actor, spec: &RaceResolveSpec) -> Result<Value> {
    require(
        !external_mutation_held(db)?,
        "RECOVERY_HOLD",
        "race resolution is held for restored history",
    )?;
    require(
        !crate::operator_lifecycle::objective_is_completed(db)?,
        "OBJECTIVE_COMPLETED",
        "objective already completed",
    )?;
    require(
        spec.retry_judge != spec.winning_task_id.is_some(),
        "INVALID_REQUEST",
        "specify exactly one of winning_task_id or retry_judge=true",
    )?;
    let state: Option<String> = db
        .query_row(
            "SELECT g.state
             FROM race_group g
             JOIN history h ON h.generation = g.generation AND h.mode = 'active' AND h.recovery_id IS NULL
             WHERE g.id = ?1",
            [spec.group_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(state) = state else {
        return reject("NOT_FOUND", "unknown race group");
    };
    require(
        state == "needs_supervisor",
        "CONFLICT",
        "only races in needs_supervisor state can be resolved or retried",
    )?;
    if spec.retry_judge {
        db.execute(
            "DELETE FROM race_decision WHERE group_id = ?1",
            [spec.group_id],
        )?;
        db.execute(
            "UPDATE race_group SET state = 'open' WHERE id = ?1",
            [spec.group_id],
        )?;
        event(db, "race.retry_requested", spec.group_id)?;
        return status(db, spec.group_id);
    }
    let winning_task_id = spec.winning_task_id.expect("checked mutually exclusive");
    let winner: Option<(i64, String, String)> = db
        .query_row(
            "SELECT r.id, c.commit_oid, m.label
             FROM race_member m
             JOIN race_group g ON g.id = m.group_id
             JOIN task t ON t.id = m.task_id AND t.revision = m.task_rev
               AND t.state IN ('reported','accepted')
             JOIN attempt a ON a.task_id = m.task_id AND a.task_rev = m.task_rev
               AND a.state = 'reported' AND a.cancel_requested = 0
             JOIN delegation d ON d.attempt_id = a.id
             JOIN report r ON r.id = d.final_report_id AND r.attempt_id = a.id AND r.kind = 'final'
             JOIN report_candidate c ON c.report_id = r.id AND c.attempt_id = a.id
               AND c.generation = g.generation
             JOIN git_worktree w ON w.id = c.worktree_id AND w.attempt_id = a.id
               AND w.candidate_oid = c.commit_oid
             JOIN automatic_verification v ON v.report_id = r.id AND v.disposition = 'admitted'
             WHERE m.group_id = ?1 AND m.task_id = ?2
               AND NOT EXISTS(SELECT 1 FROM report_rejection re WHERE re.report_id = r.id)
               AND NOT EXISTS(SELECT 1 FROM attempt newer WHERE newer.task_id = m.task_id AND newer.id > a.id)
               AND EXISTS(
                   SELECT 1 FROM verification_seal s
                   JOIN git_operation o ON o.operation_id = s.operation_id
                     AND o.kind = 'verify' AND o.phase = 'applied'
                   JOIN verification_evidence e ON e.operation_id = s.operation_id
                     AND e.outcome = 'passed'
                   WHERE s.attempt_id = a.id AND s.task_id = m.task_id AND s.task_rev = m.task_rev
                     AND s.worktree_id = w.id AND s.generation = g.generation
                     AND s.commit_oid = c.commit_oid AND s.profile = v.profile
               )",
            params![spec.group_id, winning_task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((winning_report_id, winning_commit_oid, label)) = winner else {
        return reject(
            "INVALID_REQUEST",
            "winning_task_id must be a verified member of this race group",
        );
    };
    let actor_name = match actor {
        Actor::Operator => "operator",
        Actor::Supervisor => "supervisor",
        Actor::Worker => "worker",
    };
    let reason = spec
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Manual selection");
    validate_text(reason)?;
    let recommendation = format!("Selected {label} (T{winning_task_id}) by {actor_name}: {reason}");
    let summary_json = serde_json::to_string(&json!({
        "resolved_by": actor_name,
        "label": label,
        "winning_task_id": winning_task_id,
        "reason": reason,
    }))?;
    db.execute(
        "DELETE FROM race_decision WHERE group_id = ?1",
        [spec.group_id],
    )?;
    db.execute(
        "INSERT INTO race_decision(
            group_id, status, winning_task_id, winning_report_id, winning_commit_oid,
            verdict, confidence, evidence_sufficient_prob, provider, model, recommendation, summary_json
         ) VALUES (?1,'winner_selected',?2,?3,?4,'approve',1.0,1.0,?5,'manual',?6,?7)",
        params![
            spec.group_id,
            winning_task_id,
            winning_report_id,
            winning_commit_oid,
            actor_name,
            recommendation,
            summary_json,
        ],
    )?;
    db.execute(
        "UPDATE race_group SET state = 'judged' WHERE id = ?1",
        [spec.group_id],
    )?;
    event(db, "race.judged", spec.group_id)?;
    status(db, spec.group_id)
}
