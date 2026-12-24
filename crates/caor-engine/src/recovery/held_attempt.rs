use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row};
use serde::Serialize;

use crate::engine::reject;
use crate::history::History;

pub const ACTIVE_ATTEMPT: &str = "a.state IN ('queued','active','cancelling')";
pub const OCCUPIED_RUN: &str = "r.state IN ('requested','starting','ready','stopping','uncertain')";
pub const RESERVED_EFFECT: &str = "e.state IN ('pending','claimed','uncertain')";
pub const UNCERTAIN_FAKE_EFFECT: &str = "e.state='uncertain' AND e.activation_backend='fake'";

#[derive(Serialize)]
pub struct HoldEvidence {
    generation: String,
    quarantined: bool,
    attempt: Option<AttemptEvidence>,
    slot: SlotEvidence,
    grant: Option<GrantEvidence>,
    runs: Vec<RunEvidence>,
    activation: Option<ActivationHold>,
    writer_reserved: bool,
    worktree_identity: WorktreeIdentity,
    worktrees: Vec<WorktreeEvidence>,
    repo_operations: Vec<RepoHold>,
}

#[derive(Serialize)]
struct AttemptEvidence {
    attempt_id: i64,
    task_id: i64,
    task_rev: i64,
    state: String,
    stable_id: Option<String>,
    origin_generation: Option<String>,
}

#[derive(Serialize)]
struct SlotEvidence {
    role: &'static str,
    occupied: bool,
}

#[derive(Serialize)]
struct GrantEvidence {
    grant_id: i64,
    revoked: bool,
    origin_generation: Option<String>,
    session_attached: bool,
    #[serde(skip)]
    has_run: bool,
}

impl GrantEvidence {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            grant_id: row.get("grant_id")?,
            revoked: row.get("revoked")?,
            origin_generation: row.get("grant_generation")?,
            session_attached: row.get("session_attached")?,
            has_run: row.get("has_run")?,
        })
    }
}

#[derive(Serialize)]
struct RunEvidence {
    run_id: i64,
    stable_id: Option<String>,
    origin_generation: Option<String>,
    grant: GrantEvidence,
    state: String,
    reason_code: Option<ReasonCode>,
    missing_evidence: Option<MissingEvidence>,
    #[serde(skip)]
    occupied: bool,
}

impl RunEvidence {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let state: String = row.get("state")?;
        let occupied = row.get("occupied")?;
        let reason_code = match state.as_str() {
            "uncertain" => Some(ReasonCode::OwnershipUnproven),
            _ if occupied => Some(ReasonCode::ProviderSlotOccupied),
            _ => None,
        };
        let missing_evidence = match state.as_str() {
            "uncertain" => Some(MissingEvidence::ExitHandle),
            "starting" | "ready" | "stopping" => Some(MissingEvidence::ExitObservation),
            _ => None,
        };
        Ok(Self {
            run_id: row.get("run_id")?,
            stable_id: row.get("stable_id")?,
            origin_generation: row.get("run_generation")?,
            grant: GrantEvidence::from_row(row)?,
            state,
            reason_code,
            missing_evidence,
            occupied,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ReasonCode {
    OwnershipUnproven,
    ProviderSlotOccupied,
    ActivationUncertain,
    RepoOperationPending,
    RepoOperationUnresolved,
    WorktreeHold,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum MissingEvidence {
    ExitHandle,
    ExitObservation,
    WorktreeIdentity,
    ActivationObservation,
    ValidatedGitOutcome,
}

#[derive(Serialize)]
struct OperationHint<T> {
    op: &'static str,
    body: T,
}

#[derive(Clone, Copy, Serialize)]
struct AttemptId {
    attempt_id: i64,
}

#[derive(Serialize)]
struct GitOperationId {
    operation_id: String,
}

#[derive(Serialize)]
struct ActivationHold {
    reason_code: ReasonCode,
    missing_evidence: MissingEvidence,
    reconcile: Vec<OperationHint<AttemptId>>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum WorktreeIdentity {
    Known,
    Unknown,
    NotApplicable,
}

#[derive(Serialize)]
struct WorktreeEvidence {
    worktree_id: i64,
    repo_id: i64,
    resource_id: Option<String>,
    owner_attempt_id: Option<i64>,
    owner_generation: Option<String>,
    fencing_epoch: Option<i64>,
    phase: Option<String>,
    identity: WorktreeIdentity,
    reason_code: Option<ReasonCode>,
    missing_evidence: Option<MissingEvidence>,
    #[serde(skip)]
    retained: bool,
}

#[derive(Serialize)]
struct RepoHold {
    operation_id: String,
    repo_id: i64,
    worktree_id: i64,
    resource_id: Option<String>,
    owner_attempt_id: Option<i64>,
    generation: String,
    expected_epoch: i64,
    kind: String,
    phase: String,
    reason_code: ReasonCode,
    missing_evidence: MissingEvidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconcile: Option<OperationHint<GitOperationId>>,
}

const GRANT_COLUMNS: &str = "g.id AS grant_id,g.revoked,gi.origin_generation AS grant_generation,
    EXISTS(SELECT 1 FROM provider_session s WHERE s.grant_id=g.id) AS session_attached,
    EXISTS(SELECT 1 FROM provider_run previous WHERE previous.grant_id=g.id) AS has_run";
const GRANT_IDENTITY: &str = "LEFT JOIN grant_identity gi ON gi.grant_id=g.id";
const RUN_COLUMNS: &str =
    "r.id AS run_id,r.state,ri.stable_id,ri.origin_generation AS run_generation";
const RUN_GRANT: &str = "JOIN agent_grant g ON g.id=r.grant_id
    LEFT JOIN run_identity ri ON ri.run_id=r.id AND ri.grant_id=g.id";

impl HoldEvidence {
    fn new(db: &Connection, role: &'static str) -> Result<Self> {
        let history = History::load(db)?;
        Ok(Self {
            generation: history.id.generation,
            quarantined: history.mode == "quarantined" || db.is_readonly("main")?,
            attempt: None,
            slot: SlotEvidence {
                role,
                occupied: false,
            },
            grant: None,
            runs: Vec::new(),
            activation: None,
            writer_reserved: false,
            worktree_identity: WorktreeIdentity::NotApplicable,
            worktrees: Vec::new(),
            repo_operations: Vec::new(),
        })
    }
}

pub fn held_attempt(db: &Connection, attempt_id: i64) -> Result<HoldEvidence> {
    let attempt = db
        .query_row(
            &format!(
                "SELECT a.task_id,a.task_rev,a.state,i.stable_id,i.origin_generation,
               {ACTIVE_ATTEMPT},a.worktree_path IS NOT NULL,({RESERVED_EFFECT}),
               e.state='uncertain',({UNCERTAIN_FAKE_EFFECT})
             FROM attempt a LEFT JOIN attempt_identity i ON i.attempt_id=a.id
             LEFT JOIN effect e ON e.attempt_id=a.id WHERE a.id=?1"
            ),
            [attempt_id],
            |row| {
                Ok((
                    AttemptEvidence {
                        attempt_id,
                        task_id: row.get(0)?,
                        task_rev: row.get(1)?,
                        state: row.get(2)?,
                        stable_id: row.get(3)?,
                        origin_generation: row.get(4)?,
                    },
                    row.get::<_, bool>(5)?,
                    row.get::<_, bool>(6)?,
                    row.get::<_, Option<bool>>(7)?.unwrap_or(false),
                    row.get::<_, Option<bool>>(8)?.unwrap_or(false),
                    row.get::<_, Option<bool>>(9)?.unwrap_or(false),
                ))
            },
        )
        .optional()?;
    let Some((attempt, active, declared_writer, effect_reserved, uncertain, uncertain_fake)) =
        attempt
    else {
        return reject("NOT_FOUND", "unknown attempt");
    };
    let mut evidence = HoldEvidence::new(db, "worker")?;
    let origin_is_current = attempt.origin_generation.as_ref() == Some(&evidence.generation);
    evidence.attempt = Some(attempt);
    evidence.grant = db
        .query_row(
            &format!(
                "SELECT {GRANT_COLUMNS} FROM agent_grant g {GRANT_IDENTITY}
                  WHERE g.attempt_id=?1 ORDER BY g.revoked,g.id DESC LIMIT 1"
            ),
            [attempt_id],
            GrantEvidence::from_row,
        )
        .optional()?;
    let mut runs = db.prepare(&format!(
        "SELECT {RUN_COLUMNS},{GRANT_COLUMNS},({OCCUPIED_RUN}) AS occupied
         FROM provider_run r {RUN_GRANT} {GRANT_IDENTITY}
         WHERE g.attempt_id=?1 AND ({OCCUPIED_RUN} OR r.id=(
             SELECT max(previous.id) FROM provider_run previous
             JOIN agent_grant owner ON owner.id=previous.grant_id WHERE owner.attempt_id=?1
         )) ORDER BY occupied DESC,r.id DESC"
    ))?;
    evidence.runs = runs
        .query_map([attempt_id], RunEvidence::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let holding_run = evidence.runs.iter().any(|run| run.occupied);
    evidence.slot.occupied = active || holding_run;
    if uncertain && (uncertain_fake || !holding_run) {
        let mut reconcile = Vec::new();
        if uncertain_fake
            && !holding_run
            && origin_is_current
            && !evidence.quarantined
            && !crate::engine::external_mutation_held(db)?
        {
            for op in ["reconcile.observe_fake", "reconcile.abandon_fake"] {
                reconcile.push(OperationHint {
                    op,
                    body: AttemptId { attempt_id },
                });
            }
        }
        evidence.activation = Some(ActivationHold {
            reason_code: ReasonCode::ActivationUncertain,
            missing_evidence: MissingEvidence::ActivationObservation,
            reconcile,
        });
    }

    let has_managed_resources = true;
    let (ownership, managed_join) = if has_managed_resources {
        (
            "m.resource_id,m.owner_attempt_id,m.owner_generation,m.fencing_epoch,m.phase,
             m.directory_identity IS NOT NULL AND m.registration_identity IS NOT NULL AND m.repo_identity IS NOT NULL",
            "LEFT JOIN managed_worktree m ON m.worktree_id=w.id",
        )
    } else {
        // Schema 11 records the worktree and its attempt but has no managed identity.
        ("NULL,w.attempt_id,NULL,NULL,NULL,0", "")
    };
    let mut worktrees = db.prepare(&format!(
        "SELECT w.id,w.repo_id,{ownership},w.state<>'cleaned'
         FROM git_worktree w {managed_join}
         WHERE w.attempt_id=?1 OR w.worktree_path=(SELECT worktree_path FROM attempt WHERE id=?1)
         ORDER BY w.id",
    ))?;
    evidence.worktrees = worktrees
        .query_map([attempt_id], |row| {
            let identified = row.get::<_, bool>(7)?;
            let retained = row.get::<_, bool>(8)?;
            let phase: Option<String> = row.get(6)?;
            let held = retained && (!identified || phase.as_deref() == Some("quarantined"));
            Ok(WorktreeEvidence {
                worktree_id: row.get(0)?,
                repo_id: row.get(1)?,
                resource_id: row.get(2)?,
                owner_attempt_id: row.get(3)?,
                owner_generation: row.get(4)?,
                fencing_epoch: row.get(5)?,
                phase,
                identity: if identified {
                    WorktreeIdentity::Known
                } else {
                    WorktreeIdentity::Unknown
                },
                reason_code: held.then_some(ReasonCode::WorktreeHold),
                missing_evidence: (retained && !identified)
                    .then_some(MissingEvidence::WorktreeIdentity),
                retained,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_tree = !evidence.worktrees.is_empty();
    evidence.writer_reserved = (active || holding_run || effect_reserved)
        && (declared_writer || evidence.worktrees.iter().any(|tree| tree.retained));
    evidence.worktree_identity = if has_tree
        && evidence
            .worktrees
            .iter()
            .all(|tree| matches!(tree.identity, WorktreeIdentity::Known))
    {
        WorktreeIdentity::Known
    } else if has_tree || declared_writer {
        WorktreeIdentity::Unknown
    } else {
        WorktreeIdentity::NotApplicable
    };

    // Registered Git operations and repository fences arrived with managed resources.
    if !has_managed_resources {
        return Ok(evidence);
    }
    let mut operations = db.prepare(
        "SELECT o.operation_id,o.repo_id,o.worktree_id,owner.resource_id,owner.owner_attempt_id,
                o.generation,o.expected_epoch,o.kind,o.phase
         FROM git_repo_fence f JOIN git_operation o ON o.operation_id=f.operation_id
         LEFT JOIN managed_worktree owner ON owner.worktree_id=o.worktree_id
         WHERE EXISTS(SELECT 1 FROM git_worktree w JOIN attempt a ON a.id=?1
                      WHERE w.repo_id=f.repo_id AND (w.attempt_id=a.id OR w.worktree_path=a.worktree_path))
         ORDER BY o.repo_id",
    )?;
    evidence.repo_operations = operations
        .query_map([attempt_id], |row| {
            let phase: String = row.get(8)?;
            let reason_code = match phase.as_str() {
                "planned" | "claimed" => ReasonCode::RepoOperationPending,
                _ => ReasonCode::RepoOperationUnresolved,
            };
            Ok(RepoHold {
                operation_id: row.get(0)?,
                repo_id: row.get(1)?,
                worktree_id: row.get(2)?,
                resource_id: row.get(3)?,
                owner_attempt_id: row.get(4)?,
                generation: row.get(5)?,
                expected_epoch: row.get(6)?,
                kind: row.get(7)?,
                phase,
                reason_code,
                missing_evidence: MissingEvidence::ValidatedGitOutcome,
                reconcile: None,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !evidence.quarantined {
        for operation in &mut evidence.repo_operations {
            if crate::git_operations::has_reconciliation_scope(db, &operation.operation_id)? {
                operation.reconcile = Some(OperationHint {
                    op: "git.operation_reconcile",
                    body: GitOperationId {
                        operation_id: operation.operation_id.clone(),
                    },
                });
            }
        }
    }
    Ok(evidence)
}

/// Existing run reservations take precedence over scoped grants, including
/// those that have been revoked without an observed process exit.
pub fn supervisor_hold(db: &Connection) -> Result<Option<HoldEvidence>> {
    let run = db
        .query_row(
            &format!(
                "SELECT {RUN_COLUMNS},{GRANT_COLUMNS},1 AS occupied
                  FROM provider_run r {RUN_GRANT} {GRANT_IDENTITY}
                  WHERE r.role='supervisor' AND {OCCUPIED_RUN} ORDER BY r.id LIMIT 1"
            ),
            [],
            RunEvidence::from_row,
        )
        .optional()?;
    let mut evidence = HoldEvidence::new(db, "supervisor")?;
    if let Some(run) = run {
        evidence.runs.push(run);
    } else {
        evidence.grant = db
            .query_row(
                &format!(
                    "SELECT {GRANT_COLUMNS}
                     FROM agent_grant g JOIN grant_identity gi ON gi.grant_id=g.id
                     JOIN history h ON h.generation=gi.origin_generation AND h.mode='active'
                     WHERE g.role='supervisor' AND g.revoked=0"
                ),
                [],
                GrantEvidence::from_row,
            )
            .optional()?;
        if evidence.grant.is_none() {
            return Ok(None);
        }
    }
    evidence.slot.occupied = true;
    Ok(Some(evidence))
}

impl HoldEvidence {
    /// The existing provider.start command consumes a previously issued grant.
    /// Its own grant is eligible only before it has carried a run or session.
    pub fn is_unbound_grant(&self, grant_id: i64) -> bool {
        self.grant.as_ref().is_some_and(|grant| {
            grant.grant_id == grant_id && !grant.session_attached && !grant.has_run
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_slot_tracks_scoped_grants_sessions_and_occupied_runs() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::engine::Engine::migrate(&mut db).unwrap();
        db.execute("INSERT INTO objective VALUES(1,'fixture','done')", [])
            .unwrap();
        assert!(supervisor_hold(&db).unwrap().is_none());
        db.execute_batch(
            "INSERT INTO agent_grant(id,objective_id,role,token) VALUES(1,1,'supervisor','unused');",
        ).unwrap();
        assert!(supervisor_hold(&db).unwrap().unwrap().is_unbound_grant(1));
        assert!(!supervisor_hold(&db).unwrap().unwrap().is_unbound_grant(2));
        db.execute_batch("INSERT INTO provider_session VALUES(1,'omp','fixture','0.0','offline');")
            .unwrap();
        let attached = supervisor_hold(&db).unwrap().unwrap();
        assert!(attached.grant.as_ref().unwrap().session_attached);
        assert!(!attached.is_unbound_grant(1));
        assert!(attached.runs.is_empty());

        db.execute_batch(
            "UPDATE agent_grant SET revoked=1 WHERE id=1;
             INSERT INTO agent_grant(id,objective_id,role,token) VALUES(2,1,'supervisor','run');
             INSERT INTO provider_run(id,grant_id,role,provider,profile_revision,state)
              VALUES(1,2,'supervisor','omp','fixture','requested');",
        )
        .unwrap();
        for state in ["requested", "starting", "ready", "stopping", "uncertain"] {
            db.execute("UPDATE provider_run SET state=?1", [state])
                .unwrap();
            let hold = supervisor_hold(&db).unwrap().unwrap();
            assert_eq!(hold.runs[0].state, state);
            assert!(!hold.is_unbound_grant(2));
        }
        db.execute_batch(
            "UPDATE agent_grant SET revoked=1 WHERE id=2;
             INSERT INTO agent_grant(id,objective_id,role,token) VALUES(3,1,'supervisor','new');",
        )
        .unwrap();
        let hold = supervisor_hold(&db).unwrap().unwrap();
        assert!(hold.runs[0].grant.revoked);
        assert!(!hold.is_unbound_grant(3));
        db.execute_batch("UPDATE provider_run SET state='exited'")
            .unwrap();
        assert!(supervisor_hold(&db).unwrap().unwrap().is_unbound_grant(3));
    }
}
