use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    engine::{Engine, Rejected, external_mutation_held, reject, require, validate_text},
    git_delivery as git, git_operations,
    history::{self, History},
    profiles,
    protocol::{Actor, Command, GrantScope, ProviderId, WorkScope, WorkerRole},
    provider_run_store as provider_runs,
    runtime_specs::{RuntimeAntigravitySpec, RuntimeCodexSpec, RuntimeOmpSpec},
    scheduler,
    verification::automatic,
    worker_roles::RoleScope,
};

const CRITERION: &str = "Đáp ứng yêu cầu trong phạm vi policy.";
const VERIFIER_REF: &str = "automatic_verification";

mod dispatch;
mod policy;

pub use dispatch::{
    Dispatch, admit_next, check_proposal_gate, continue_if_ready, dispatch_context,
    maybe_schedule_integration, record_plan_blocker,
};
pub use policy::{
    AntigravityRuntime, ApprovedRepository, AutomationLimits, AutomationPolicy, ClaudeRuntime,
    CodexRuntime, Runtime, checked_repository, provider_id_of,
};
use policy::{
    RepositoryIdentity, canonical_policy, current_policy, default_blocked_timeout_secs,
    default_drive_deadline_secs, default_max_reworks_per_task, default_max_runtime_retries,
    default_no_progress_timeout_secs, default_worktree_retention_policy, managed_profile,
    profile_snapshots, provision_path, repo_paths, required_providers, run_slot, snapshot_matches,
    verifier,
};

fn runtime_preflight(
    engine: &Engine,
    policy: &AutomationPolicy,
    profiles: &Value,
) -> Result<(Value, i64)> {
    let needed = required_providers(profiles)?;
    let workers = profiles["workers"]
        .as_array()
        .context("worker profile snapshots array")?;
    let all_profiles = || std::iter::once(&profiles["supervisor"]).chain(workers);
    let mut snapshots = serde_json::Map::new();
    let mut omp_used = 0i64;

    if needed.contains(&ProviderId::Omp) {
        let Some(runtime) = engine.automation_runtime.as_ref() else {
            return reject(
                "PROVIDER_DISABLED",
                "the configured OMP runtime is unavailable",
            );
        };
        require(
            runtime.enabled,
            "PROVIDER_DISABLED",
            "automatic OMP dispatch is disabled",
        )?;
        if let Some(blocker) = engine.provider_runtime_blocker("omp", Some(&runtime.mode)) {
            return blocker.reject();
        }
        require(
            runtime
                .omp_executable
                .iter()
                .chain(&runtime.bun_executable)
                .all(|path| path.is_file()),
            "PROVIDER_DISABLED",
            "restore the configured OMP executables",
        )?;
        require(
            runtime.mock_relay_socket.as_ref().is_none_or(|socket| {
                socket.is_absolute()
                    && socket
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.file_type().is_socket())
            }),
            "PROVIDER_DISABLED",
            "the configured offline OMP relay socket is unavailable",
        )?;
        if let Some(configured_model) = runtime.model.as_deref().filter(|m| !m.is_empty()) {
            let qualified = if configured_model.starts_with(&format!("{}/", runtime.route)) {
                configured_model.to_owned()
            } else {
                format!("{}/{}", runtime.route, configured_model)
            };
            let upstream = qualified
                .strip_prefix(&runtime.route)
                .and_then(|rest| rest.strip_prefix('/'));
            require(
                all_profiles()
                    .filter(|profile| profile["provider"] == "omp")
                    .all(|profile| {
                        (profile["model"] == qualified || profile["model"].as_str() == upstream)
                            && (runtime.mode != "authenticated"
                                || profile["auth_mode"] == "isolated_relay")
                    }),
                "PROFILE_RUNTIME_MISMATCH",
                "approved profile model does not match the configured OMP model",
            )?;
        } else {
            require(
                all_profiles()
                    .filter(|profile| profile["provider"] == "omp")
                    .all(|profile| {
                        runtime.mode != "authenticated" || profile["auth_mode"] == "isolated_relay"
                    }),
                "PROFILE_RUNTIME_MISMATCH",
                "authenticated OMP mode requires isolated_relay auth_mode",
            )?;
        }
        // The automatic relay reserves one byte on the stable lock inode before
        // replacing its JSON ledger. A crash between those writes must hold Run.
        let marker = match engine
            .state_root()
            .join("omp-budget.json.lock")
            .symlink_metadata()
        {
            Ok(file) if file.is_file() && file.nlink() == 1 => Some(file.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
            _ => None,
        };
        let ledger = crate::relay_budget::relay_ledger(
            engine.state_root(),
            u64::from(policy.limits.max_provider_requests).min(runtime.max_requests_total.into()),
            runtime.max_requests_per_run.into(),
        );
        require(
            ledger["state"] != "exhausted",
            "PROVIDER_BUDGET_EXHAUSTED",
            "the configured OMP request budget is exhausted",
        )?;
        omp_used = ledger["used"]
            .as_i64()
            .filter(|&used| marker.is_some_and(|reserved| used >= 0 && used as u64 >= reserved))
            .ok_or(Rejected(
                "PROVIDER_BUDGET_UNAVAILABLE",
                "the OMP request ledger is unavailable or behind its reservation",
            ))?;
        snapshots.insert("omp".into(), serde_json::to_value(runtime)?);
    }

    if needed.contains(&ProviderId::Codex) {
        let Some(runtime) = engine.automation_codex_runtime.as_ref() else {
            return reject(
                "PROVIDER_DISABLED",
                "the configured Codex offline runtime is unavailable",
            );
        };
        require(
            runtime.enabled && runtime.mode == "offline",
            "PROVIDER_DISABLED",
            "automatic Codex dispatch requires offline mode",
        )?;
        if let Some(blocker) = engine.provider_runtime_blocker("codex", Some(&runtime.mode)) {
            return blocker.reject();
        }
        require(
            runtime
                .executable
                .iter()
                .chain(&runtime.self_bin)
                .all(|path| path.is_file()),
            "PROVIDER_DISABLED",
            "restore the configured Codex executables",
        )?;
        if let Some(configured_model) = runtime.model.as_deref().filter(|m| !m.is_empty()) {
            require(
                all_profiles()
                    .filter(|profile| profile["provider"] == "codex")
                    .all(|profile| profile["model"] == configured_model),
                "PROFILE_RUNTIME_MISMATCH",
                "approved profile model does not match the configured Codex model",
            )?;
        }
        snapshots.insert("codex".into(), serde_json::to_value(runtime)?);
    }

    if needed.contains(&ProviderId::Antigravity) {
        let Some(runtime) = engine.automation_antigravity_runtime.as_ref() else {
            return reject(
                "PROVIDER_DISABLED",
                "the configured Antigravity offline runtime is unavailable",
            );
        };
        require(
            runtime.enabled && runtime.mode == "offline_acp",
            "PROVIDER_DISABLED",
            "automatic Antigravity dispatch requires offline_acp mode",
        )?;
        if let Some(blocker) = engine.provider_runtime_blocker("antigravity", Some(&runtime.mode)) {
            return blocker.reject();
        }
        require(
            runtime
                .executable
                .iter()
                .chain(&runtime.self_bin)
                .all(|path| path.is_file()),
            "PROVIDER_DISABLED",
            "restore the configured Antigravity executables",
        )?;
        if let Some(model) = &runtime.model {
            require(
                all_profiles()
                    .filter(|profile| profile["provider"] == "antigravity")
                    .all(|profile| profile["model"].as_str() == Some(model.as_str())),
                "PROFILE_RUNTIME_MISMATCH",
                "approved profile model does not match the configured Antigravity model",
            )?;
        }
        snapshots.insert("antigravity".into(), serde_json::to_value(runtime)?);
    }

    if needed.contains(&ProviderId::Claude) {
        let Some(runtime) = engine.automation_claude_runtime.as_ref() else {
            return reject(
                "PROVIDER_DISABLED",
                "the configured Claude offline runtime is unavailable",
            );
        };
        require(
            runtime.enabled && runtime.mode == "offline",
            "PROVIDER_DISABLED",
            "automatic Claude dispatch requires offline mode",
        )?;
        if let Some(blocker) = engine.provider_runtime_blocker("claude", Some(&runtime.mode)) {
            return blocker.reject();
        }
        require(
            runtime
                .executable
                .iter()
                .chain(&runtime.self_bin)
                .all(|path| path.is_file()),
            "PROVIDER_DISABLED",
            "restore the configured Claude executables",
        )?;
        if let Some(configured_model) = runtime.model.as_deref().filter(|m| !m.is_empty()) {
            require(
                all_profiles()
                    .filter(|profile| profile["provider"] == "claude")
                    .all(|profile| profile["model"] == configured_model),
                "PROFILE_RUNTIME_MISMATCH",
                "approved profile model does not match the configured Claude model",
            )?;
        }
        snapshots.insert("claude".into(), serde_json::to_value(runtime)?);
    }

    Ok((json!({"providers": snapshots}), omp_used))
}

/// Conservative read-only baseline policy for fresh workspaces.
/// Never grants write access (`write_scopes` is empty); users can switch to
/// Worktree mode or adjust budgets in Settings -> Advanced -> Automation policy.
pub fn default_policy(
    repo_path: PathBuf,
    supervisor_profile_id: String,
    worker_profile_ids: Vec<String>,
) -> AutomationPolicy {
    AutomationPolicy {
        repo_path,
        supervisor_profile_id,
        worker_profile_ids,
        write_scopes: Vec::new(),
        provision_root: None,
        verifier_ref: None,
        worktree_retention_policy: default_worktree_retention_policy(),
        limits: AutomationLimits {
            max_tasks: 8,
            max_attempts: 16,
            max_supervisor_turns: 12,
            worker_capacity: 2,
            max_provider_requests: 64,
            max_reworks_per_task: default_max_reworks_per_task(),
            max_runtime_retries: default_max_runtime_retries(),
            no_progress_timeout_secs: default_no_progress_timeout_secs(),
            blocked_timeout_secs: default_blocked_timeout_secs(),
            drive_deadline_secs: default_drive_deadline_secs(),
        },
    }
}

/// Computes a read-only default policy suggestion from the first registered repo
/// and enabled admitted profiles without mutating the database.
pub fn suggest_default_policy(db: &Connection) -> Result<Option<AutomationPolicy>> {
    let Some(repo_root): Option<String> = db
        .query_row(
            "SELECT canonical_root FROM git_repo ORDER BY id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let Some(supervisor_id): Option<String> = db
        .query_row(
            "SELECT id FROM agent_profile
             WHERE role = 'supervisor' AND enabled = 1
             ORDER BY (admitted = 1 OR external_scoped_admitted = 1) DESC, admitted DESC, id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut stmt = db.prepare_cached(
        "SELECT id FROM agent_profile
         WHERE role = 'worker' AND enabled = 1 AND work_scope = 'read_only'
         ORDER BY (admitted = 1 OR external_scoped_admitted = 1) DESC, admitted DESC, id",
    )?;
    let worker_ids: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if worker_ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(default_policy(
        PathBuf::from(repo_root),
        supervisor_id,
        worker_ids,
    )))
}

pub fn set_policy(engine: &Engine, db: &Connection, input: &AutomationPolicy) -> Result<Value> {
    let history = History::load(db)?;
    let (repo, common) = repo_paths(&input.repo_path)?;
    let policy = canonical_policy(input, repo, &common)?;
    require(
        policy
            .provision_root
            .as_ref()
            .is_none_or(|root| root.starts_with(engine.state_root())),
        "INVALID_PROVISION_ROOT",
        "provision_root must be inside private state",
    )?;
    verifier(engine, &policy)?;
    profile_snapshots(db, &policy)?;
    let identity = RepositoryIdentity::observe(&policy.repo_path, &common)?;
    let repo_id = git::ensure_repo_row(db, &policy.repo_path, &common)?;
    let revision: i64 = db.query_row(
        "INSERT INTO automation_policy(generation,revision,repo_id,policy,repo_identity)
         SELECT ?1,coalesce(max(revision),0)+1,?2,?3,?4 FROM automation_policy WHERE generation=?1
         RETURNING revision",
        params![
            history.id.generation,
            repo_id,
            serde_json::to_string(&policy)?,
            serde_json::to_string(&identity)?,
        ],
        |row| row.get(0),
    )?;
    history::event(db, "automation.policy_set", revision)?;
    Ok(json!({"policy_revision":revision}))
}

pub fn start(
    engine: &Engine,
    db: &Connection,
    goal: &str,
    expected_policy_revision: i64,
) -> Result<Value> {
    validate_text(goal)?;
    let history = History::load(db)?;
    run_slot(db, &history)?;
    let Some(saved) = current_policy(db, &history.id.generation)? else {
        return reject("POLICY_REQUIRED", "set an automation policy before Run");
    };
    require(
        saved.revision == expected_policy_revision,
        "POLICY_REVISION_CONFLICT",
        "refresh the automation policy revision",
    )?;
    let profiles = profile_snapshots(db, &saved.policy)?;
    let (runtime, used) = runtime_preflight(engine, &saved.policy, &profiles)?;
    let verifier = verifier(engine, &saved.policy)?;
    let repository = checked_repository(db, &history.id.generation, saved.revision)?;
    if let Some(path) = &saved.policy.provision_root {
        require(
            provision_path(path, &repository.checkout, &repository.git_common_dir)? == *path,
            "INVALID_PROVISION_ROOT",
            "the configured provision_root identity changed",
        )?;
        git_operations::check_repo_unfenced(db, saved.repo_id)?;
    }
    let base_oid = git::git(
        &repository.checkout,
        &["rev-parse", "--verify", "HEAD^{commit}"],
    )
    .map_err(|_| {
        Rejected(
            "BASE_UNAVAILABLE",
            "repository HEAD does not resolve to a commit",
        )
    })?;
    repository.validate()?;

    db.execute(
        "INSERT INTO objective VALUES (1,?1,?2)",
        params![goal, CRITERION],
    )?;
    history::event(db, "objective.opened", 1)?;
    let run_id: i64 = db.query_row(
        "INSERT INTO automation_run(generation,objective_id,policy_revision,base_oid,
            profile_snapshots,verifier_snapshot,runtime_snapshot,provider_requests_used)
         VALUES (?1,1,?2,?3,?4,?5,?6,?7) RETURNING id",
        params![
            history.id.generation,
            saved.revision,
            base_oid,
            serde_json::to_string(&profiles)?,
            verifier.map(serde_json::to_string).transpose()?,
            serde_json::to_string(&runtime)?,
            used,
        ],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT INTO automation_launch_intent(run_id) VALUES (?1)",
        [run_id],
    )?;
    history::event(db, "automation.run_started", run_id)?;
    Ok(
        json!({"run_id":run_id,"objective_id":1,"policy_revision":saved.revision,"base_oid":base_oid}),
    )
}

pub fn projection(engine: &Engine, db: &Connection, history: &History) -> Result<Value> {
    let run: Option<(i64, i64, String, i64, i64)> = db
        .query_row(
            "SELECT id,policy_revision,base_oid,supervisor_turns_used,provider_requests_used
             FROM automation_run",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let worker_roles = crate::worker_roles::presets_projection(db, &history.id.generation)?;
    let policy = current_policy(db, &history.id.generation)?;
    let blocker = (|| -> Result<()> {
        require(
            !engine.restore_quarantined(),
            "RESTORE_QUARANTINED",
            "recovery review is required",
        )?;
        run_slot(db, history)?;
        let Some(saved) = &policy else {
            return reject("POLICY_REQUIRED", "set an automation policy before Run");
        };
        let profiles = profile_snapshots(db, &saved.policy)?;
        verifier(engine, &saved.policy)?;
        runtime_preflight(engine, &saved.policy, &profiles)?;
        Ok(())
    })();
    let blocker = match blocker {
        Ok(()) => Value::Null,
        Err(error) => {
            let Some(rejected) = error.downcast_ref::<Rejected>() else {
                return Err(error);
            };
            json!({"code": rejected.code(), "message": rejected.message()})
        }
    };
    let mut blockers = Vec::new();
    if let Some((id, ..)) = run {
        let mut query = db.prepare_cached(
            "SELECT nullif(entity,0),attempt_id,code,message FROM automation_blocker
             WHERE run_id=?1 ORDER BY entity",
        )?;
        for row in query.query_map([id], |r| {
            Ok(json!({
                "task_id":r.get::<_,Option<i64>>(0)?,
                "attempt_id":r.get::<_,Option<i64>>(1)?,
                "code":r.get::<_,String>(2)?,"message":r.get::<_,String>(3)?
            }))
        })? {
            blockers.push(row?);
        }
    }
    let policy_json = policy
        .as_ref()
        .map(|saved| serde_json::to_value(&saved.policy))
        .transpose()?;
    let default_policy_json = if policy.is_none() {
        suggest_default_policy(db)?
            .map(|p| serde_json::to_value(&p))
            .transpose()?
    } else {
        None
    };
    let capabilities = json!([
        "automation.run",
        "automation.policy.set",
        "worker_role.upsert"
    ]);
    let races = crate::race::projection(db)?;
    Ok(json!({
        "capabilities":capabilities,
        "blockers":blockers,
        "races":races,
        "policy_revision":policy.as_ref().map(|saved| saved.revision),
        "policy":policy_json,
        "default_policy":default_policy_json,
        "worker_roles":worker_roles,
        "run_id":run.as_ref().map(|(id, ..)| *id),
        "run_policy_revision":run.as_ref().map(|(_, rev, ..)| *rev),
        "base_oid":run.as_ref().map(|(_, _, oid, ..)| oid.clone()),
        "supervisor_turns_used":run.as_ref().map(|(_, _, _, turns, _)| *turns),
        "provider_requests_used":run.as_ref().map(|(_, _, _, _, reqs)| *reqs),
        "blocker":blocker,
    }))
}

/// The provider run is bound to the automatic Run in the same transaction
/// that requests the OMP Supervisor. A continuation can bind a fresh run.
pub fn supervisor_run_for_grant(db: &Connection, grant_id: Option<i64>) -> Result<Option<i64>> {
    let Some(grant_id) = grant_id else {
        return Ok(None);
    };
    db.query_row(
        "SELECT b.automation_run_id FROM automation_supervisor_run b
         JOIN automation_run ar ON ar.id=b.automation_run_id
         JOIN provider_run pr ON pr.id=b.provider_run_id
         JOIN run_identity ri ON ri.run_id=pr.id AND ri.origin_generation=ar.generation
         JOIN agent_grant g ON g.id=pr.grant_id AND g.objective_id=ar.objective_id
         JOIN history h ON h.generation=ar.generation AND h.mode='active'
         WHERE g.id=?1 AND g.revoked=0 AND pr.state IN ('requested','starting','ready')",
        [grant_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}
