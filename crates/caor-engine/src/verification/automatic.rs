//! Durable admission of Operator-configured candidate verification.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Profile, Seal};
use crate::{
    engine::{Engine, event},
    git_operations as git,
    history::{self, History},
    protocol::{Actor, Command},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(try_from = "ConfigInput", into = "ConfigInput")]
pub struct Config {
    repo_path: PathBuf,
    profile: Profile,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConfigInput {
    repo_path: PathBuf,
    test_argv: Vec<String>,
    timeout_ms: Option<u64>,
}

impl Config {
    pub fn applies_to(&self, repo: &Path) -> bool {
        self.repo_path == repo
    }
}

impl From<Config> for ConfigInput {
    fn from(config: Config) -> Self {
        Self {
            repo_path: config.repo_path,
            test_argv: config
                .profile
                .argv
                .expect("automatic verification requires tests"),
            timeout_ms: Some(config.profile.timeout_ms),
        }
    }
}

impl TryFrom<ConfigInput> for Config {
    type Error = anyhow::Error;

    fn try_from(input: ConfigInput) -> Result<Self> {
        ensure!(
            input.repo_path.is_absolute(),
            "automatic_verification.repo_path must be absolute"
        );
        let repo_path = input
            .repo_path
            .canonicalize()
            .context("resolve automatic_verification.repo_path")?;
        ensure!(
            repo_path.is_dir(),
            "automatic_verification.repo_path must be a directory"
        );
        Ok(Self {
            repo_path,
            profile: Profile::new(Some(input.test_argv), input.timeout_ms)?,
        })
    }
}

pub fn check_head_moved(db: &Connection, attempt_id: i64, candidate_oid: &str) -> Result<()> {
    let start_oid: Option<String> = db
        .query_row(
            "SELECT l.start_oid
             FROM attempt a
             JOIN automation_task_lineage l
               ON l.task_id=a.task_id AND l.task_rev=a.task_rev
             WHERE a.id=?1
               AND l.kind IN ('rework', 'integration_fix')
               AND l.start_oid IS NOT NULL",
            [attempt_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(start_oid) = start_oid
        && start_oid == candidate_oid
    {
        return Err(crate::engine::Rejected(
            "NO_PROGRESS_COMMIT",
            "rework or integration_fix attempt must advance candidate commit beyond start_oid; use report.submit(kind=\"blocked\") if no change is possible",
        )
        .into());
    }
    Ok(())
}

pub fn enqueue(db: &Connection, report: i64, config: &Config) -> Result<()> {
    if let Some((attempt_id, commit_oid)) = db
        .query_row(
            "SELECT attempt_id, commit_oid FROM report_candidate WHERE report_id=?1 AND commit_oid IS NOT NULL",
            [report],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        check_head_moved(db, attempt_id, &commit_oid)?;
    }
    let inserted = db.execute(
        "INSERT INTO automatic_verification(report_id,profile)
         SELECT c.report_id,?2 FROM report_candidate c
         JOIN git_worktree w ON w.id=c.worktree_id
         JOIN git_repo r ON r.id=w.repo_id
         JOIN attempt a ON a.id=c.attempt_id
         WHERE c.report_id=?1 AND c.commit_oid IS NOT NULL
           AND a.scope_kind='worktree' AND r.canonical_root=?3",
        params![
            report,
            serde_json::to_string(&config.profile)?,
            config.repo_path.to_str()
        ],
    )?;
    if inserted != 0 {
        event(db, "verification.queued", report)?;
    }
    Ok(())
}

pub fn stale_at_claim(
    db: &Connection,
    operation: &str,
    seal: &Seal,
    path: &Path,
) -> Result<Option<i64>> {
    let (report, current): (i64, bool) = db.query_row(
        "SELECT q.report_id, q.disposition='admitted' AND a.state='reported'
           AND a.cancel_requested=0 AND t.revision=s.task_rev
           AND w.candidate_oid IS s.commit_oid AND m.owner_attempt_id IS s.attempt_id
           AND NOT EXISTS (SELECT 1 FROM report_rejection re WHERE re.report_id=q.report_id)
         FROM verification_seal s
         JOIN attempt a ON a.id=s.attempt_id AND a.task_id=s.task_id AND a.task_rev=s.task_rev
         JOIN task t ON t.id=s.task_id
         JOIN delegation d ON d.attempt_id=s.attempt_id
         JOIN report_candidate c ON c.attempt_id=s.attempt_id AND c.generation=s.generation
           AND c.worktree_id=s.worktree_id AND c.commit_oid=s.commit_oid AND c.report_id=d.final_report_id
         JOIN automatic_verification q ON q.report_id=c.report_id AND q.profile=s.profile
         JOIN git_worktree w ON w.id=s.worktree_id
         JOIN managed_worktree m ON m.worktree_id=s.worktree_id
         WHERE s.operation_id=?1",
        [operation],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((!current || !seal.matches_head(path)?).then_some(report))
}

// Selection excludes temporary holds and work already taken by the manual
// verifier. Eligibility is checked again under the same write lock as T1.
const NEXT: &str = "SELECT q.report_id, q.profile, w.worktree_path, w.base_oid, c.attempt_id, c.commit_oid
    FROM automatic_verification q
    JOIN report_candidate c ON c.report_id=q.report_id
    JOIN history h ON h.generation=c.generation AND h.mode='active' AND h.recovery_id IS NULL
    JOIN git_worktree w ON w.id=c.worktree_id
    JOIN managed_worktree m ON m.worktree_id=w.id AND m.phase='usable'
      AND m.owner_attempt_id=c.attempt_id AND m.owner_generation=c.generation
    JOIN attempt a ON a.id=c.attempt_id AND a.state='reported'
    JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
    WHERE q.disposition='queued'
      AND NOT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')
      AND NOT EXISTS(SELECT 1 FROM review WHERE report_id=q.report_id)
      AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=q.report_id)
      AND NOT EXISTS(SELECT 1 FROM git_repo_fence f WHERE f.repo_id=w.repo_id)
      AND NOT EXISTS(SELECT 1 FROM managed_worktree hold WHERE hold.repo_id=w.repo_id AND hold.phase='quarantined')
      AND NOT EXISTS(SELECT 1 FROM provider_run p JOIN agent_grant g ON g.id=p.grant_id
          WHERE g.attempt_id=a.id AND p.state IN ('requested','starting','ready','stopping','uncertain'))
      AND NOT EXISTS(SELECT 1 FROM verification_seal s JOIN git_operation o USING(operation_id)
          WHERE s.attempt_id=a.id AND s.generation=c.generation AND s.worktree_id=w.id
            AND s.commit_oid=c.commit_oid AND s.profile=q.profile
            AND o.phase IN ('planned','claimed','applied','unresolved'))
    ORDER BY q.report_id LIMIT 1";

pub fn admit_next(engine: &Engine) -> Result<()> {
    let mut db = engine.connect()?;
    if !db.query_row(&format!("SELECT EXISTS({NEXT})"), [], |row| {
        row.get::<_, bool>(0)
    })? {
        return Ok(());
    }
    let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if git::check_async_capacity(&tx).is_err() || !git::verification_admission_available(&tx)? {
        return Ok(());
    }
    let next = tx
        .query_row(NEXT, [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .optional()?;
    let Some((report, profile, worktree_path, base_oid, attempt_id, expected_candidate_oid)) = next
    else {
        return Ok(());
    };
    let profile: Profile = serde_json::from_str(&profile)?;
    let command = Command::GitWorktreeVerify {
        worktree_path,
        base_oid,
        attempt_id,
        expected_candidate_oid,
        test_argv: profile.argv,
        timeout_ms: Some(profile.timeout_ms),
    };
    let history = History::load(&tx)?;
    let operation = history::opaque_id()?;
    let id = format!("auto-verify-{operation}");
    let encoded = serde_json::to_string(&command)?;
    if crate::maintenance::check_command_budget(
        &tx,
        engine.state_root(),
        history.id.generation.len() + "operator".len() + id.len() + encoded.len(),
    )
    .is_err()
    {
        return Ok(());
    }
    let savepoint = tx.savepoint()?;
    let receipt = json!({
        "v":1, "ok":true, "request_id":id, "history":history.id, "disposition":"accepted",
        "result":{"phase":"planned", "operation_id":operation}
    });
    history::record(
        &savepoint,
        &history.id.generation,
        "operator",
        &id,
        &encoded,
        &receipt,
    )?;
    let admission = git::admit(
        &savepoint,
        &operation,
        git::Admission {
            actor: Actor::Operator,
            principal: "operator",
            request: &id,
            history: &history,
            root: engine.state_root(),
            command: &command,
        },
    );
    if let Err(error) = &admission
        && error.downcast_ref::<rusqlite::Error>().is_some()
    {
        return admission;
    }
    let admitted = admission.is_ok();
    if admitted {
        git::failpoint("before_intent_commit")?;
        savepoint.commit()?;
    } else {
        savepoint.finish()?;
        event(&tx, "verification.admission_failed", report)?;
    }
    tx.execute(
        "UPDATE automatic_verification SET disposition=?2 WHERE report_id=?1",
        params![report, if admitted { "admitted" } else { "failed" }],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_head_moved;
    use rusqlite::Connection;

    #[test]
    fn head_moved_rejects_unchanged_rework_and_integration_fix_only() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE attempt (id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL, task_rev INTEGER NOT NULL);
             CREATE TABLE automation_task_lineage (
                 task_id INTEGER NOT NULL,
                 task_rev INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 start_oid TEXT,
                 PRIMARY KEY(task_id, task_rev)
             );",
        )
        .unwrap();
        let old_oid = "1111111111111111111111111111111111111111";
        let new_oid = "2222222222222222222222222222222222222222";
        db.execute_batch(&format!(
            "INSERT INTO attempt VALUES (1, 10, 1);
             INSERT INTO attempt VALUES (2, 10, 2);
             INSERT INTO attempt VALUES (3, 10, 3);
             INSERT INTO attempt VALUES (4, 10, 4);
             INSERT INTO automation_task_lineage VALUES (10, 2, 'rework', '{old_oid}');
             INSERT INTO automation_task_lineage VALUES (10, 3, 'integration_fix', '{old_oid}');
             INSERT INTO automation_task_lineage VALUES (10, 4, 'runtime_retry', '{old_oid}');"
        ))
        .unwrap();

        assert!(check_head_moved(&db, 1, old_oid).is_ok());

        let err = check_head_moved(&db, 2, old_oid).unwrap_err();
        let rejected = err.downcast_ref::<crate::engine::Rejected>().unwrap();
        assert_eq!(rejected.0, "NO_PROGRESS_COMMIT");
        assert!(check_head_moved(&db, 2, new_oid).is_ok());

        let err = check_head_moved(&db, 3, old_oid).unwrap_err();
        let rejected = err.downcast_ref::<crate::engine::Rejected>().unwrap();
        assert_eq!(rejected.0, "NO_PROGRESS_COMMIT");
        assert!(check_head_moved(&db, 3, new_oid).is_ok());

        assert!(check_head_moved(&db, 4, old_oid).is_ok());
    }
}
