//! Durable Git intents and the guarded claim / perform / settle boundary.
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::{Engine, database_file_identity, dispatch_error, reject, require};
use crate::git_delivery as git;
use crate::history::{self, History};
use crate::protocol::{Actor, Command, failure};
use crate::supervisor_continuation::{self, WakeEvent, WakeSource};
use crate::verification::{self, Profile, Seal};

mod driver;
mod reconcile;

use driver::{
    Completion, DriverReceipt, Observation, check_registration, complete, for_path, observe_owned,
    observe_repo, receipt_directory, registered,
};
pub use driver::{dir_identity, drive, prune_approved_integration_refs};
pub use reconcile::{
    ASYNC_CAPACITY, ASYNC_EXECUTORS, abandon, check_async_capacity, drive_scheduled, failpoint,
    has_reconciliation_scope, inspect, project, reconcile, recover_claims, scheduled, status,
    verification_admission_available,
};
use reconcile::{InjectedFailure, event, event_seq, revalidate_observation, settle, update_reply};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Action {
    Provision {
        result: Value,
    },
    Verify {
        base: String,
        argv: Option<Vec<String>>,
        attempt: Option<i64>,
        head: String,
        #[serde(default)]
        seal: Option<Box<Seal>>,
    },
    Combine {
        combine: git::CombinePlan,
    },
    Integrate {
        integrate: crate::git_integration::IntegrationPlan,
    },
    Author {
        draft: git::AuthoredDraft,
    },
    Cleanup {
        branch: String,
    },
    RefApply {
        delivery: i64,
        target: String,
        old: String,
        candidate: String,
    },
}

impl Action {
    fn kind(&self) -> &'static str {
        match self {
            Self::Provision { .. } => "provision",
            Self::Verify { .. } => "verify",
            Self::Combine { .. } => "combine",
            Self::Integrate { .. } => "integrate",
            Self::Author { .. } => "author",
            Self::Cleanup { .. } => "cleanup",
            Self::RefApply { .. } => "ref_apply",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Registration {
    pub(super) directory: (u64, u64),
    pub(super) git_dir: PathBuf,
    pub(super) git_directory: (u64, u64),
}

#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    pub(super) action: Action,
    pub(super) repository: PathBuf,
    pub(super) common: PathBuf,
    pub(super) repo_directory: (u64, u64),
    pub(super) worktree: PathBuf,
    pub(super) resource: String,
    pub(super) registration: Option<Registration>,
}

pub const DRIVER_VERBS: &[&str] = &[
    "git.worktree_prepare",
    "git.worktree_verify",
    "git.worktree_cleanup",
    "git.candidate_commit",
    "git.delivery_combine",
    "git.delivery_apply",
];

pub fn is_driver(command: &Command) -> bool {
    matches!(
        command,
        Command::GitWorktreePrepare { .. }
            | Command::GitWorktreeVerify { .. }
            | Command::GitWorktreeCleanup { .. }
            | Command::GitCandidateCommit { .. }
            | Command::GitDeliveryCombine { .. }
            | Command::GitDeliveryApply { .. }
    )
}

pub struct Admission<'a> {
    pub actor: Actor,
    pub principal: &'a str,
    pub request: &'a str,
    pub history: &'a History,
    pub root: &'a Path,
    pub command: &'a Command,
}

pub fn admit(db: &Connection, id: &str, input: Admission<'_>) -> Result<()> {
    let Admission {
        actor,
        principal,
        request,
        history,
        root,
        command,
    } = input;
    require(
        actor == Actor::Operator
            || matches!(
                (actor, command),
                (Actor::Supervisor, Command::GitWorktreeVerify { .. })
                    | (Actor::Worker, Command::GitCandidateCommit { .. })
            ),
        "DENIED",
        "Git operation is outside the channel's role",
    )?;
    require(
        history.mode == "active",
        "RESTORE_QUARANTINED",
        "history is quarantined",
    )?;
    let restored: bool = db.query_row(
        "SELECT recovery_id IS NOT NULL FROM history WHERE generation=?1",
        [&history.id.generation],
        |r| r.get(0),
    )?;
    require(
        !restored,
        "RECOVERY_HOLD",
        "Git mutations on restored state await resource reconciliation",
    )?;
    if matches!(
        command,
        Command::GitWorktreeVerify { .. } | Command::GitDeliveryCombine { .. }
    ) {
        require(
            verification_admission_available(db)?,
            "VERIFICATION_BUSY",
            "verification admission limit reached",
        )?;
    }
    let (worktree_id, action) = match command {
        Command::GitWorktreePrepare {
            repo_path,
            worktree_path,
            branch,
            base_rev,
            attempt_id,
            work_scope,
            retention_policy,
        } => {
            let record = git::reserve_worktree(
                db,
                Path::new(repo_path),
                Path::new(worktree_path),
                branch,
                base_rev.as_deref(),
                *attempt_id,
                work_scope.as_deref(),
                retention_policy.as_deref(),
                request == format!("auto-provision-{id}"),
            )?;
            let id = record["worktree_id"].as_i64().context("worktree id")?;
            (id, Action::Provision { result: record })
        }
        Command::GitWorktreeVerify {
            worktree_path,
            base_oid,
            test_argv,
            attempt_id,
            timeout_ms,
            expected_candidate_oid,
        } => {
            failpoint("verification_before_sealing")?;
            let path = Path::new(worktree_path).canonicalize()?;
            let id = for_path(db, &path)?;
            let evidence = git::observe_verifier(db, &path, base_oid, *attempt_id)?;
            let head = evidence["head_oid"]
                .as_str()
                .context("verification head")?
                .to_owned();
            require(
                expected_candidate_oid
                    .as_ref()
                    .is_none_or(|expected| expected == &head),
                "STALE_CANDIDATE_OID",
                "expected candidate differs from worktree HEAD",
            )?;
            let profile = Profile::new(test_argv.clone(), *timeout_ms)?;
            let seal = Seal::capture(db, id, &path, base_oid, &head, profile)?;
            seal.validate_head(&path)?;
            failpoint("verification_after_sealing")?;
            (
                id,
                Action::Verify {
                    base: base_oid.clone(),
                    argv: test_argv.clone(),
                    attempt: *attempt_id,
                    head,
                    seal: Some(Box::new(seal)),
                },
            )
        }
        Command::GitCandidateCommit {
            worktree_path,
            message,
            attempt_id,
            author_name,
            author_email,
        } => {
            let draft = git::plan_candidate_commit(
                db,
                actor,
                Path::new(worktree_path),
                message,
                *attempt_id,
                author_name.as_deref(),
                author_email.as_deref(),
            )?;
            (draft.worktree_id, Action::Author { draft })
        }
        Command::GitWorktreeCleanup {
            repo_path,
            worktree_path,
            branch,
        } => {
            let checked = git::preflight_cleanup(
                db,
                Path::new(repo_path),
                Path::new(worktree_path),
                branch.as_deref(),
            )?;
            let id = checked["worktree_id"]
                .as_i64()
                .context("cleanup worktree ID")?;
            let branch = checked["branch_retained"]
                .as_str()
                .context("cleanup branch")?
                .to_owned();
            (id, Action::Cleanup { branch })
        }
        Command::GitDeliveryCombine {
            delivery_id,
            combine_worktree_path,
            test_argv,
        } => {
            let combine = git::plan_combine(
                db,
                root,
                *delivery_id,
                Path::new(combine_worktree_path),
                test_argv.clone(),
            )?;
            (combine.worktree, Action::Combine { combine })
        }
        Command::GitDeliveryApply { delivery_id } => {
            let checked = git::preflight_ref_apply(db, root, *delivery_id)?;
            let id = checked["worktree_id"]
                .as_i64()
                .context("delivery worktree ID")?;
            let value = |key: &str| {
                checked[key]
                    .as_str()
                    .with_context(|| format!("delivery {key}"))
                    .map(str::to_owned)
            };
            (
                id,
                Action::RefApply {
                    delivery: *delivery_id,
                    target: value("target_ref")?,
                    old: value("expected_old_oid")?,
                    candidate: value("result_oid")?,
                },
            )
        }
        _ => unreachable!("only declared drivers can admit"),
    };
    let (repo_id, worktree, repository, common, attempt): (
        i64,
        String,
        String,
        String,
        Option<i64>,
    ) = db.query_row(
        "SELECT w.repo_id,w.worktree_path,r.canonical_root,r.git_common_dir,w.attempt_id
            FROM git_worktree w JOIN git_repo r ON r.id=w.repo_id WHERE w.id=?1",
        [worktree_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    check_repo_unfenced(db, repo_id)?;
    let provisioning = matches!(&action, Action::Provision { .. });
    if provisioning {
        db.execute("INSERT INTO managed_worktree(worktree_id,repo_id,resource_id,owner_generation,owner_attempt_id,phase)
            VALUES (?1,?2,?3,?4,?5,'planned')",
            params![worktree_id,repo_id,history::opaque_id()?,history.id.generation,attempt])?;
    }
    let phase = if provisioning { "planned" } else { "usable" };
    let record: Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT resource_id,registration_identity,repo_identity FROM managed_worktree
         WHERE worktree_id=?1 AND owner_generation=?2 AND owner_attempt_id IS ?3 AND phase=?4",
            params![worktree_id, history.id.generation, attempt, phase],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((resource, reg_json, repo_json)) = record else {
        return reject(
            "RECOVERY_HOLD",
            "worktree ownership is unresolved or historical",
        );
    };
    let common = PathBuf::from(common);
    let repo_directory = dir_identity(&common)?;
    if let Some(token) = repo_json {
        require(
            serde_json::from_str::<(u64, u64)>(&token)? == repo_directory,
            "OWNERSHIP_UNPROVEN",
            "Git common directory changed",
        )?;
    }
    let plan = Plan {
        action,
        repository: repository.into(),
        common,
        repo_directory,
        worktree: worktree.into(),
        resource,
        registration: reg_json.map(|s| serde_json::from_str(&s)).transpose()?,
    };
    let epoch: i64 = db.query_row(
        "UPDATE managed_worktree SET fencing_epoch=fencing_epoch+1 WHERE worktree_id=?1
        RETURNING fencing_epoch",
        [worktree_id],
        |r| r.get(0),
    )?;
    db.execute("INSERT INTO git_operation(operation_id,repo_id,worktree_id,generation,principal,request_id,
        expected_epoch,kind,plan,phase) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'planned')",
        params![id,repo_id,worktree_id,history.id.generation,principal,request,epoch,plan.action.kind(),serde_json::to_string(&plan)?])?;
    db.execute(
        "INSERT INTO git_repo_fence VALUES (?1,?2)",
        params![repo_id, id],
    )?;
    if let Action::Verify {
        seal: Some(seal), ..
    } = &plan.action
    {
        seal.record(db, id)?;
    }
    event(db, "git.operation_planned", worktree_id, id)?;
    Ok(())
}

pub fn enqueue_integration(
    db: &Connection,
    root: &Path,
    integration_id: i64,
    run_id: i64,
    base_oid: String,
    inputs: Vec<crate::git_integration::IntegrationInput>,
    profile: Profile,
) -> Result<String> {
    let history = History::load(db)?;
    require(
        history.mode == "active",
        "RESTORE_QUARANTINED",
        "history is quarantined",
    )?;
    let restored: bool = db.query_row(
        "SELECT recovery_id IS NOT NULL FROM history WHERE generation=?1",
        [&history.id.generation],
        |r| r.get(0),
    )?;
    require(
        !restored,
        "RECOVERY_HOLD",
        "Git mutations on restored state await resource reconciliation",
    )?;
    require(
        verification_admission_available(db)?,
        "VERIFICATION_BUSY",
        "verification admission limit reached",
    )?;
    let worktree_id = inputs
        .iter()
        .map(|i| i.worktree_id)
        .min()
        .context("integration inputs must be non-empty")?;
    let (repo_id, worktree, repository, common, attempt): (
        i64,
        String,
        String,
        String,
        Option<i64>,
    ) = db.query_row(
        "SELECT w.repo_id,w.worktree_path,r.canonical_root,r.git_common_dir,w.attempt_id
            FROM git_worktree w JOIN git_repo r ON r.id=w.repo_id WHERE w.id=?1",
        [worktree_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    check_repo_unfenced(db, repo_id)?;
    let record: Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT resource_id,registration_identity,repo_identity FROM managed_worktree
         WHERE worktree_id=?1 AND owner_generation=?2 AND owner_attempt_id IS ?3 AND phase='usable'",
            params![worktree_id, history.id.generation, attempt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((resource, reg_json, repo_json)) = record else {
        return reject(
            "RECOVERY_HOLD",
            "worktree ownership is unresolved or historical",
        );
    };
    let common = PathBuf::from(common);
    let repo_directory = dir_identity(&common)?;
    if let Some(token) = repo_json {
        require(
            serde_json::from_str::<(u64, u64)>(&token)? == repo_directory,
            "OWNERSHIP_UNPROVEN",
            "Git common directory changed",
        )?;
    }
    let op = history::opaque_id()?;
    let request = format!("auto-integrate-{op}");
    let command_encoded = serde_json::to_string(&json!({
        "op": "git.integrate",
        "integration_id": integration_id,
        "run_id": run_id,
    }))?;
    check_async_capacity(db)?;
    crate::maintenance::check_command_budget(
        db,
        root,
        history.id.generation.len() + "operator".len() + request.len() + command_encoded.len(),
    )?;
    let receipt = json!({"v":1,"ok":true,"request_id":request,"history":history.id,
        "disposition":"accepted","result":{"phase":"planned","operation_id":op}});
    history::record(
        db,
        &history.id.generation,
        "operator",
        &request,
        &command_encoded,
        &receipt,
    )?;
    let plan = Plan {
        action: Action::Integrate {
            integrate: crate::git_integration::IntegrationPlan {
                integration_id,
                run_id,
                base_oid,
                inputs,
                profile,
            },
        },
        repository: repository.into(),
        common,
        repo_directory,
        worktree: worktree.into(),
        resource,
        registration: reg_json.map(|s| serde_json::from_str(&s)).transpose()?,
    };
    let epoch: i64 = db.query_row(
        "UPDATE managed_worktree SET fencing_epoch=fencing_epoch+1 WHERE worktree_id=?1
        RETURNING fencing_epoch",
        [worktree_id],
        |r| r.get(0),
    )?;
    db.execute(
        "INSERT INTO git_operation(operation_id,repo_id,worktree_id,generation,principal,request_id,
            expected_epoch,kind,plan,phase)
         VALUES (?1,?2,?3,?4,'operator',?5,?6,'integrate',?7,'planned')",
        params![
            op,
            repo_id,
            worktree_id,
            history.id.generation,
            request,
            epoch,
            serde_json::to_string(&plan)?
        ],
    )?;
    db.execute(
        "INSERT INTO git_repo_fence VALUES (?1,?2)",
        params![repo_id, op],
    )?;
    event(db, "git.operation_planned", worktree_id, &op)?;
    Ok(op)
}

pub fn check_repo_unfenced(db: &Connection, repo: i64) -> Result<()> {
    let blocked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_repo_fence WHERE repo_id=?1)
           OR EXISTS(SELECT 1 FROM managed_worktree WHERE repo_id=?1 AND phase='quarantined')",
        [repo],
        |r| r.get(0),
    )?;
    require(
        !blocked,
        "RECOVERY_HOLD",
        "repository has a pending or unresolved Git operation or ownership record",
    )
}

pub fn check_writer_admission(db: &Connection, path: &str) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT w.worktree_path,
        m.phase='usable' AND m.owner_attempt_id IS NULL
        AND m.owner_generation=(SELECT generation FROM history WHERE mode='active')
        AND NOT EXISTS(SELECT 1 FROM git_repo_fence f WHERE f.repo_id=w.repo_id)
        AND NOT EXISTS(SELECT 1 FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
                       JOIN attempt a ON a.id=g.attempt_id
                       WHERE a.worktree_path=w.worktree_path AND a.scope_kind='worktree')
        FROM git_worktree w JOIN managed_worktree m ON m.worktree_id=w.id",
    )?;
    let held = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?;
    let path = Path::new(path);
    for candidate in held {
        let (registered, operator_owned) = candidate?;
        let candidate = Path::new(&registered);
        if candidate == path && operator_owned {
            // Preserve the Operator-provisioned workspace workflow. The
            // scheduler acquires an exclusive attempt reservation in T1.
            continue;
        }
        require(
            !path.starts_with(candidate) && !candidate.starts_with(path),
            "RECOVERY_HOLD",
            "writer path overlaps an existing resource ownership or tombstone",
        )?;
    }
    Ok(())
}

pub fn worker_worktree_scope(db: &Connection, attempt: i64) -> Result<Option<String>> {
    let (kind, path): (String, Option<String>) = db.query_row(
        "SELECT scope_kind,worktree_path FROM attempt WHERE id=?1",
        [attempt],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if kind != "worktree" {
        return Ok(None);
    }
    let path = path.context("writable attempt must name a worktree")?;
    let row=db.query_row(
        "SELECT w.work_scope,r.canonical_root,r.git_common_dir,w.resource_id,w.registration_identity,w.repo_identity
         FROM managed_writer_ready w JOIN git_repo r ON r.id=w.repo_id
         WHERE w.attempt_id=?1 AND w.worktree_path=?2",
        params![attempt,path],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,
          r.get::<_,String>(4)?,r.get::<_,String>(5)?))).optional()?;
    let Some((scope, repository, common, resource, registration, repo_identity)) = row else {
        return reject(
            "RECOVERY_HOLD",
            "managed writer requires a settled worktree owned by its attempt",
        );
    };
    let repository = PathBuf::from(repository);
    let common = PathBuf::from(common);
    let worktree = PathBuf::from(path);
    // The automatic scheduler has already observed Git before acquiring
    // the write lock. Check the recorded registration directly under lock.
    // The broker still performs full Git inspection before spawning OMP.
    if !db.is_autocommit()
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempt a JOIN automation_task_revision s
         ON s.task_id=a.task_id AND s.task_rev=a.task_rev WHERE a.id=?1)",
            [attempt],
            |r| r.get::<_, bool>(0),
        )?
    {
        let expected: Registration = serde_json::from_str(&registration)?;
        let admin = &expected.git_dir;
        require(
            dir_identity(&common)? == serde_json::from_str::<(u64, u64)>(&repo_identity)?
                && worktree.canonicalize()? == worktree
                && dir_identity(&worktree)? == expected.directory
                && dir_identity(admin)? == expected.git_directory
                && database_file_identity(&worktree.join(".git")).is_ok()
                && fs::read_to_string(worktree.join(".git"))?.trim()
                    == format!("gitdir: {}", admin.display())
                && Path::new(fs::read_to_string(admin.join("gitdir"))?.trim())
                    == worktree.join(".git")
                && fs::read_to_string(admin.join("orchestration-owner"))? == resource,
            "OWNERSHIP_UNPROVEN",
            "automatic worktree registration changed",
        )?;
        return Ok(Some(scope));
    }
    let (observed_root, observed_common) = git::canonicalize_repo(&repository)?;
    require(
        observed_root == repository
            && observed_common == common
            && dir_identity(&common)? == serde_json::from_str::<(u64, u64)>(&repo_identity)?,
        "OWNERSHIP_UNPROVEN",
        "managed writer repository identity changed",
    )?;
    check_registration(
        &worktree,
        &common,
        &resource,
        &serde_json::from_str(&registration)?,
    )?;
    Ok(Some(scope))
}
