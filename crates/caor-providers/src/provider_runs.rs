use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{antigravity, claude, codex, omp};
use caor_engine::engine::{
    Engine, FakeProvider, event, record_activation, record_session_for_provider,
};
use caor_engine::protocol::{Actor, Command, GrantScope, ProviderId, Request};
use caor_engine::provider_run_store::finish;

pub struct Run {
    pub id: i64,
    pub provider: ProviderId,
    pub grant_id: i64,
    pub attempt_id: Option<i64>,
    pub token: String,
    pub profile_revision: String,
}

pub struct SupervisorRuntime {
    pub omp: Option<omp::Config>,
    pub codex: Option<codex::Config>,
    pub antigravity: Option<antigravity::Config>,
    pub claude: Option<claude::Config>,
    pub agent_socket: Option<PathBuf>,
}

type OwnedInvocation = Box<dyn crate::ProviderInvocation>;

pub fn recover(engine: &Engine) -> Result<()> {
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut query = tx.prepare_cached(
        "SELECT id,state='requested' FROM provider_run WHERE state IN ('requested','starting','ready','stopping')
        AND NOT (state='requested' AND grant_id IN (SELECT grant_id FROM automatic_unstarted_grant)) ORDER BY id",
    )?;
    let rows = query
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(query);
    for (id, pending) in rows {
        if pending {
            finish(&tx, id, "failed", "interrupted_before_spawn", None)?;
        } else {
            finish(&tx, id, "uncertain", "daemon_lost_process_handle", None)?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn claim(engine: &Engine) -> Result<Option<Run>> {
    let mut db = engine.connect()?;
    // A blocked automatic run keeps its reservation without blocking another
    // slot. One Supervisor plus the scheduler's 64 Workers bounds this scan.
    let ids = db
        .prepare_cached("SELECT id FROM provider_run WHERE state='requested' ORDER BY id LIMIT 65")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if ids.is_empty() {
        return Ok(None);
    }
    let automatic = caor_engine::automation::dispatch_context(&db)?;
    if automatic.is_some()
        && caor_engine::git_operations::failpoint("automation_requested").is_err()
    {
        return Ok(None);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut work = None;
    for id in ids {
        let Some((run, revoked)) = tx
            .query_row(
                "SELECT r.id,r.provider,g.id,g.token,g.attempt_id,g.revoked,r.profile_revision
                 FROM provider_run r
                 JOIN agent_grant g ON g.id=r.grant_id
                 JOIN run_identity i ON i.run_id=r.id AND i.grant_id=g.id
                 JOIN history h ON h.generation=i.origin_generation AND h.mode='active'
                 WHERE r.state='requested' AND r.id=?1",
                [id],
                |row| {
                    let p_str: String = row.get(1)?;
                    let provider = match p_str.as_str() {
                        "omp" => ProviderId::Omp,
                        "codex" => ProviderId::Codex,
                        "antigravity" => ProviderId::Antigravity,
                        "claude" => ProviderId::Claude,
                        other => {
                            return Err(rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                format!("unknown provider id: {other}").into(),
                            ));
                        }
                    };
                    Ok((
                        Run {
                            id: row.get(0)?,
                            provider,
                            grant_id: row.get(2)?,
                            token: row.get(3)?,
                            attempt_id: row.get(4)?,
                            profile_revision: row.get(6)?,
                        },
                        row.get::<_, bool>(5)?,
                    ))
                },
            )
            .optional()?
        else {
            continue;
        };
        if revoked {
            finish(&tx, run.id, "failed", "revoked_before_spawn", None)?;
            break;
        }
        if let Some(context) = &automatic
            && !context.claim_allowed(engine, &tx, run.attempt_id, None)?
        {
            continue;
        }
        if let Some(attempt) = run.attempt_id {
            if automatic.is_none()
                && !(engine.read_only_omp_rehearsal() && run.provider == ProviderId::Omp)
                && let Err(error) = caor_engine::git_operations::worker_worktree_scope(&tx, attempt)
            {
                tracing::warn!(error = %format!("{error:#}"), "provider claim held before launch");
                return Ok(None);
            }
            let changed = tx.execute(
                "UPDATE effect SET state='claimed' WHERE attempt_id=?1
                    AND state='pending' AND activation_backend='native'",
                [attempt],
            )?;
            ensure!(
                changed == 1,
                "missing pending native activation for requested provider run"
            );
            event(&tx, "effect.claimed", attempt)?;
        }
        tx.execute(
            "UPDATE provider_run SET state='starting' WHERE id=?1",
            [run.id],
        )?;
        event(&tx, "provider.starting", run.id)?;
        work = Some(run);
        break;
    }
    tx.commit()?;
    Ok(work)
}

fn poll(engine: &Engine, id: i64, invocation: &mut OwnedInvocation) -> Result<bool> {
    let mut connection = engine.connect()?;
    let (state, revoked): (String, bool) = connection.query_row(
        "SELECT r.state,g.revoked FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id WHERE r.id=?1",
        [id], |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    let observation = match invocation.observe(state == "stopping" || revoked) {
        Ok(observation) => observation,
        Err(_) => {
            invocation.close_control("provider_observation_failed");
            crate::Observation::Finished {
                state: "uncertain",
                reason: "provider_observation_failed",
                code: None,
            }
        }
    };
    match observation {
        crate::Observation::Pending => Ok(true),
        crate::Observation::Ready(session) => {
            match bind_ready(engine, &mut connection, id, invocation, &session) {
                Ok(true) => {
                    if invocation.start_turn().is_err() {
                        invocation.close_control("turn_control_unavailable");
                    }
                }
                Ok(false) => invocation.close_control("admission_scope_lost"),
                Err(_) => invocation.close_control("session_binding_failed"),
            }
            Ok(true)
        }
        crate::Observation::ScopeVerified => {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if tx.execute("UPDATE provider_run SET scope_verified=1 WHERE id=?1 AND state='ready' AND scope_verified=0", [id])? == 1 {
                event(&tx, "provider.scope_verified", id)?;
            }
            tx.commit()?;
            Ok(true)
        }
        crate::Observation::Finished {
            state,
            reason,
            code,
        } => {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            finish(&tx, id, state, reason, code)?;
            tx.commit()?;
            Ok(false)
        }
    }
}

fn bind_ready(
    engine: &Engine,
    connection: &mut Connection,
    id: i64,
    invocation: &OwnedInvocation,
    session: &str,
) -> Result<bool> {
    if engine.restore_quarantined() {
        return Ok(false);
    }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let provider = invocation.provider_id();
    let provider_name = invocation.provider_name();
    let cli_version = invocation.cli_version()?;
    let grant = invocation.grant_id();
    let attempt = invocation.attempt_id();
    let updated = tx.execute(
        "UPDATE provider_run SET state='ready' WHERE id=?1 AND state='starting'
         AND provider=?2 AND grant_id=?3 AND EXISTS(
            SELECT 1 FROM agent_grant g
            JOIN run_identity r ON r.run_id=provider_run.id AND r.grant_id=g.id
            JOIN grant_identity gi ON gi.grant_id=g.id AND gi.origin_generation=r.origin_generation
            JOIN history h ON h.generation=r.origin_generation AND h.mode='active'
            LEFT JOIN attempt a ON a.id=g.attempt_id
            LEFT JOIN attempt_identity ai ON ai.attempt_id=a.id AND ai.origin_generation=h.generation
            LEFT JOIN task t ON t.id=a.task_id
            WHERE g.id=?3 AND g.revoked=0 AND g.role=provider_run.role
            AND gi.attempt_id IS ?4 AND g.attempt_id IS ?4
            AND (g.role='supervisor' OR (a.state='queued' AND a.cancel_requested=0
                 AND ai.attempt_id IS NOT NULL AND a.task_rev=g.task_rev
                 AND t.revision=g.task_rev AND t.objective_id=g.objective_id)))",
        params![id, provider_name, grant, attempt],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    let profile: String = tx.query_row(
        "SELECT profile_revision FROM provider_run WHERE id=?1",
        [id],
        |r| r.get(0),
    )?;
    record_session_for_provider(&tx, provider, grant, cli_version, session, Some(&profile))?;
    if let Some(model) = invocation.reported_model() {
        tx.execute(
            "UPDATE provider_run SET reported_model=?2 WHERE id=?1",
            params![id, model],
        )?;
    }
    event(&tx, "provider.ready", id)?;
    if let Some(attempt) = attempt {
        let changed = tx.execute(
            "UPDATE effect SET state='observed' WHERE attempt_id=?1
            AND state='claimed' AND activation_backend='native'",
            [attempt],
        )?;
        ensure!(
            changed == 1,
            "missing claimed activation for a ready provider run"
        );
        record_activation(&tx, attempt)?;
    }
    let bound = invocation.bound_scope(&tx)?;
    if !bound {
        return Ok(false);
    }
    tx.commit()?;
    Ok(true)
}

fn dispatch_pending_workers(engine: &Engine, runtime: &SupervisorRuntime) -> Result<()> {
    let pending: Vec<(i64, i64, Option<String>)> = {
        let db = engine.connect()?;
        let mut stmt = db.prepare_cached(
            "SELECT a.id, a.task_rev, e.native_provider
             FROM attempt a
             JOIN effect e ON e.attempt_id = a.id
             WHERE a.state = 'queued'
               AND NOT EXISTS(SELECT 1 FROM automation_task_revision s WHERE s.task_id=a.task_id)
               AND e.state = 'pending'
               AND e.activation_backend = 'native'
               AND (a.scope_kind != 'worktree' OR EXISTS (
                   SELECT 1 FROM managed_writer_ready w
                   WHERE w.attempt_id=a.id AND w.worktree_path=a.worktree_path
               ))
               AND NOT EXISTS (
                   SELECT 1 FROM provider_run pr
                   JOIN agent_grant g ON g.id = pr.grant_id
                   WHERE g.attempt_id = a.id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM agent_grant g
                   WHERE g.attempt_id = a.id AND g.revoked = 0
               )
             ORDER BY a.id ASC",
        )?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let has_omp_auto = runtime.omp.as_ref().is_some_and(|c| c.auto_dispatch);
    for (attempt_id, task_rev, native_provider) in pending {
        let provider = match native_provider.as_deref() {
            Some("codex") if runtime.codex.is_some() => ProviderId::Codex,
            Some("antigravity") if runtime.antigravity.is_some() => ProviderId::Antigravity,
            Some("claude") if runtime.claude.is_some() => ProviderId::Claude,
            Some("omp") if has_omp_auto => ProviderId::Omp,
            None if runtime.codex.is_some() => ProviderId::Codex,
            None if runtime.antigravity.is_some() => ProviderId::Antigravity,
            None if runtime.claude.is_some() => ProviderId::Claude,
            None if has_omp_auto => ProviderId::Omp,
            _ => continue,
        };
        let mut db = engine.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let grant = caor_engine::engine::issue_grant(
            &tx,
            GrantScope::Worker {
                attempt_id,
                task_rev,
            },
        )?;
        let grant_id = grant["grant_id"]
            .as_i64()
            .context("automatic Worker grant ID")?;
        caor_engine::provider_run_store::request(&tx, provider, grant_id, false, false)?;
        tx.commit()?;
    }
    Ok(())
}

fn dispatch_pending_supervisor(
    engine: &Engine,
    fake: &FakeProvider,
    runtime: &SupervisorRuntime,
) -> Result<()> {
    let target: Option<(String, String, bool)> = {
        let db = engine.connect()?;
        let has_obj: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM objective WHERE id=1) AND NOT EXISTS(SELECT 1 FROM automation_run)",
            [],
            |r| r.get(0),
        )?;
        let has_sup_run_or_grant: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_grant WHERE role='supervisor') OR EXISTS(SELECT 1 FROM provider_run WHERE role='supervisor')",
            [],
            |r| r.get(0),
        )?;
        if !has_obj || has_sup_run_or_grant {
            None
        } else {
            db.query_row(
                "SELECT p.provider, p.lifecycle_mode, p.admitted
                 FROM objective_profile op
                 JOIN agent_profile p ON p.id = op.supervisor_profile_id
                 WHERE op.objective_id = 1 AND p.role = 'supervisor' AND p.enabled = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
        }
    };
    let Some((provider, lifecycle_mode, admitted)) = target else {
        return Ok(());
    };
    let chosen = match provider.as_str() {
        "codex"
            if runtime
                .codex
                .as_ref()
                .is_some_and(|c| c.spec.mode == codex::Mode::Offline) =>
        {
            ProviderId::Codex
        }
        "antigravity"
            if runtime
                .antigravity
                .as_ref()
                .is_some_and(|c| c.spec.mode == "offline_acp") =>
        {
            ProviderId::Antigravity
        }
        "claude"
            if runtime
                .claude
                .as_ref()
                .is_some_and(|c| c.spec.mode == claude::Mode::Offline) =>
        {
            ProviderId::Claude
        }
        "omp"
            if runtime.omp.as_ref().is_some_and(|c| {
                c.runtime_spec().is_some_and(|s| s.mode == "native")
                    || (admitted && lifecycle_mode == "managed_offline" && c.auto_dispatch)
            }) =>
        {
            ProviderId::Omp
        }
        _ => return Ok(()),
    };
    let res = engine.handle(
        Actor::Operator,
        Request {
            v: 1,
            history: Some(engine.history_id()?),
            request_id: "ade-auto-grant-supervisor".into(),
            command: Command::IssueGrant {
                scope: GrantScope::Supervisor,
            },
        },
        fake,
    )?;
    if res["ok"] != true {
        return Ok(());
    }
    let Some(grant_id) = res["result"]["grant_id"].as_i64() else {
        return Ok(());
    };
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _ = caor_engine::provider_run_store::request(&tx, chosen, grant_id, false, false)?;
    tx.commit()?;
    Ok(())
}

#[allow(dead_code)]
pub fn supervise(
    engine: Engine,
    fake: Arc<FakeProvider>,
    config: omp::Config,
    root: &Path,
) -> Result<()> {
    supervise_multi(
        engine,
        fake,
        SupervisorRuntime {
            omp: Some(config),
            codex: None,
            antigravity: None,
            claude: None,
            agent_socket: None,
        },
        root,
    )
}

fn settle_launch_failure(engine: &Engine, id: i64, error: &anyhow::Error) -> Result<()> {
    let (state, reason) = if error.is::<caor_runtime::managed::AfterProviderSpawn>() {
        ("uncertain", "launch_ownership_unproven")
    } else {
        ("failed", "preflight_or_spawn_failed")
    };
    // Adapter details can contain host paths. The persisted reason is safe
    // to expose and distinguishes the two recovery contracts.
    tracing::warn!(run_id = id, reason, "provider run event");
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    finish(&tx, id, state, reason, None)?;
    tx.commit()?;
    Ok(())
}

pub fn supervise_multi(
    engine: Engine,
    fake: Arc<FakeProvider>,
    runtime: SupervisorRuntime,
    root: &Path,
) -> Result<()> {
    let mut owned: BTreeMap<i64, OwnedInvocation> = BTreeMap::new();
    let (liveness_tx, liveness_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let liveness_engine = engine.clone();
    std::thread::spawn(move || {
        while liveness_rx.recv().is_ok() {
            let classifier = caor_engine::judgment::resolve_liveness_classifier(&liveness_engine);
            if let Err(error) = caor_engine::liveness::reap_overdue_with_classifier(
                &liveness_engine,
                caor_engine::liveness::now_secs(),
                classifier.as_deref(),
            ) {
                tracing::warn!(error = %format!("{error:#}"), "liveness reaper failed");
            }
        }
    });
    loop {
        if let Err(error) = caor_engine::automation::admit_next(&engine) {
            tracing::warn!(error = %format!("{error:#}"), "automatic admission failed");
        }
        if let Err(error) = caor_engine::automation::continue_if_ready(&engine) {
            tracing::warn!(error = %format!("{error:#}"), "automatic continuation failed");
        }
        let _ = liveness_tx.try_send(());
        if let Err(error) = dispatch_pending_supervisor(&engine, &fake, &runtime) {
            tracing::warn!(error = %format!("{error:#}"), "auto supervisor dispatch failed");
        }
        if let Err(error) = dispatch_pending_workers(&engine, &runtime) {
            tracing::warn!(error = %format!("{error:#}"), "auto dispatch failed");
        }
        if let Some(run) = claim(&engine)? {
            let id = run.id;
            let launched: Result<OwnedInvocation> = match run.provider {
                ProviderId::Omp => match runtime.omp.as_ref() {
                    Some(cfg) if cfg.runtime_spec().is_some_and(|spec| spec.mode == "native") => {
                        match runtime.agent_socket.as_deref() {
                            Some(sock) => {
                                let spec = cfg.runtime_spec().expect("checked native spec");
                                crate::omp_acp::AcpConfig::new(
                                    spec.omp_executable.as_deref(),
                                    None,
                                    spec.model.clone(),
                                    spec.session_timeout_secs,
                                )
                                .and_then(|acp| {
                                    acp.launch(root, run, sock, engine.clone(), Arc::clone(&fake))
                                })
                                .map(|inv| Box::new(inv) as OwnedInvocation)
                            }
                            None => Err(anyhow::anyhow!(
                                "OMP native ACP mode requires an agent socket"
                            )),
                        }
                    }
                    Some(cfg) => cfg
                        .launch(root, run, engine.clone(), Arc::clone(&fake))
                        .map(|inv| Box::new(inv) as OwnedInvocation),
                    None => Err(anyhow::anyhow!("OMP runtime is not configured")),
                },
                ProviderId::Codex => {
                    match (runtime.codex.as_ref(), runtime.agent_socket.as_deref()) {
                        (Some(cfg), Some(sock)) => cfg
                            .launch(root, run, sock, engine.clone(), Arc::clone(&fake))
                            .map(|inv| Box::new(inv) as OwnedInvocation),
                        _ => Err(anyhow::anyhow!(
                            "Codex runtime or agent socket is not configured"
                        )),
                    }
                }
                ProviderId::Antigravity => {
                    match (
                        runtime.antigravity.as_ref(),
                        runtime.agent_socket.as_deref(),
                    ) {
                        (Some(cfg), Some(sock)) => cfg
                            .launch(root, run, sock, engine.clone(), Arc::clone(&fake))
                            .map(|inv| Box::new(inv) as OwnedInvocation),
                        _ => Err(anyhow::anyhow!(
                            "Antigravity runtime or agent socket is not configured"
                        )),
                    }
                }
                ProviderId::Claude => {
                    match (runtime.claude.as_ref(), runtime.agent_socket.as_deref()) {
                        (Some(cfg), Some(sock)) => cfg
                            .launch(root, run, sock, engine.clone(), Arc::clone(&fake))
                            .map(|inv| Box::new(inv) as OwnedInvocation),
                        _ => Err(anyhow::anyhow!(
                            "Claude runtime or agent socket is not configured"
                        )),
                    }
                }
            };
            match launched {
                Ok(process) => {
                    owned.insert(id, process);
                }
                Err(error) => settle_launch_failure(&engine, id, &error)?,
            }
        }
        let mut ended = Vec::new();
        for (&id, invocation) in &mut owned {
            if !poll(&engine, id, invocation)? {
                ended.push(id);
            }
        }
        for id in ended {
            owned.remove(&id);
        }
        thread::sleep(Duration::from_millis(40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caor_engine::provider_run_store::{inspect, request, request_stop};

    fn fixture(root: &Path) -> (Engine, caor_engine::engine::PooledConnection) {
        let engine = Engine::initialize(root).unwrap();
        let db = engine.connect().unwrap();
        db.execute_batch(
            "INSERT INTO objective VALUES (1,'Synthetic','Evidence');
             INSERT INTO task(id,objective_id,revision,brief,criterion,state) VALUES (1,1,1,'Fixture','Criterion','queued');
             INSERT INTO attempt(id,task_id,task_rev,state) VALUES (1,1,1,'queued');
             INSERT INTO effect(attempt_id,state,activation_backend) VALUES (1,'pending','native');
             INSERT INTO agent_grant(objective_id,role,attempt_id,task_rev,token)
                 VALUES(1,'worker',1,1,'synthetic-token');",
        ).unwrap();
        (engine, db)
    }

    #[test]
    fn pending_provision_does_not_admit_or_claim_managed_writer() {
        let root = tempfile::tempdir().unwrap();
        let (engine, db) = fixture(root.path());
        let run = request(&db, ProviderId::Omp, 1, false, false).unwrap();
        let id = run["run_id"].as_i64().unwrap();
        // Reproduce a writer reservation whose provision intent committed
        // but whose Git registration and owner proof have yet to settle.
        db.execute_batch("UPDATE attempt SET scope_kind='worktree',worktree_path='/fixture/tree' WHERE id=1;
            INSERT INTO git_repo(id,canonical_root,git_common_dir) VALUES(1,'/fixture/repo','/fixture/repo/.git');
            INSERT INTO git_worktree(id,repo_id,attempt_id,worktree_path,branch,base_oid,state)
                VALUES(1,1,1,'/fixture/tree','candidate','base','uncertain');
            INSERT INTO managed_worktree(worktree_id,repo_id,resource_id,owner_generation,owner_attempt_id,phase)
                SELECT 1,1,'fixture',generation,1,'planned' FROM history WHERE mode='active';").unwrap();
        assert!(caor_engine::git_operations::worker_worktree_scope(&db, 1).is_err());
        assert!(claim(&engine).unwrap().is_none());
        assert_eq!(inspect(&db, id).unwrap()["state"], "requested");
        assert_eq!(
            engine.projection().unwrap()["tasks"][0]["effect"],
            "pending"
        );
    }

    #[test]
    fn stopping_before_claim_revokes_grant_and_releases_only_unstarted_effect() {
        let root = tempfile::tempdir().unwrap();
        let (engine, mut connection) = fixture(root.path());
        let tx = connection.transaction().unwrap();
        let run = request(&tx, ProviderId::Omp, 1, false, false).unwrap();
        let id = run["run_id"].as_i64().unwrap();
        assert_eq!(
            request_stop(&tx, id).unwrap()["reason"],
            "cancelled_before_spawn"
        );
        tx.commit().unwrap();
        assert!(claim(&engine).unwrap().is_none());
        assert_eq!(
            engine.projection().unwrap()["tasks"][0]["effect"],
            "abandoned"
        );
        let revoked: bool = connection
            .query_row("SELECT revoked FROM agent_grant", [], |r| r.get(0))
            .unwrap();
        assert!(revoked);
    }

    #[test]
    fn claim_without_exit_evidence_recovers_as_uncertain_and_never_falls_back_to_fake() {
        let root = tempfile::tempdir().unwrap();
        let (engine, connection) = fixture(root.path());
        let run = request(&connection, ProviderId::Omp, 1, false, false).unwrap();
        let id = run["run_id"].as_i64().unwrap();
        assert_eq!(claim(&engine).unwrap().unwrap().id, id);
        let fake = FakeProvider::new(root.path()).unwrap();
        engine.recover(&fake).unwrap();
        recover(&engine).unwrap();
        assert_eq!(inspect(&connection, id).unwrap()["state"], "uncertain");
        assert_eq!(
            engine.projection().unwrap()["tasks"][0]["effect"],
            "uncertain"
        );
        assert!(!engine.drive_one(&fake).unwrap());
        assert!(request_stop(&connection, id).is_err());
    }

    #[test]
    fn initialization_error_after_spawn_revokes_without_releasing() {
        let root = tempfile::tempdir().unwrap();
        let (engine, db) = fixture(root.path());
        let run = request(&db, ProviderId::Omp, 1, false, false).unwrap();
        let id = run["run_id"].as_i64().unwrap();
        assert_eq!(claim(&engine).unwrap().unwrap().id, id);
        let error = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            .context(caor_runtime::managed::AfterProviderSpawn);
        settle_launch_failure(&engine, id, &error).unwrap();
        assert_eq!(inspect(&db, id).unwrap()["state"], "uncertain");
        assert!(
            db.query_row("SELECT revoked FROM agent_grant WHERE id=1", [], |r| r
                .get::<_, bool>(0))
                .unwrap()
        );
        assert_eq!(
            engine.projection().unwrap()["tasks"][0]["effect"],
            "uncertain"
        );
        assert!(claim(&engine).unwrap().is_none());
        assert_eq!(
            db.query_row("SELECT state FROM attempt WHERE id=1", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "queued"
        );
    }

    #[test]
    fn proven_preflight_failure_records_missing_report_and_releases_the_attempt() {
        let root = tempfile::tempdir().unwrap();
        let (engine, mut connection) = fixture(root.path());
        let run = request(&connection, ProviderId::Omp, 1, false, false).unwrap();
        let id = run["run_id"].as_i64().unwrap();
        assert_eq!(claim(&engine).unwrap().unwrap().id, id);
        let tx = connection.transaction().unwrap();
        finish(&tx, id, "failed", "preflight_or_spawn_failed", None).unwrap();
        tx.commit().unwrap();
        let task = &engine.projection().unwrap()["tasks"][0];
        assert_eq!(task["state"], "failed");
        assert_eq!(task["effect"], "abandoned");
        assert!(inspect(&connection, id).unwrap()["session_id"].is_null());
        let events: u32 = connection
            .query_row(
                "SELECT COUNT(*) FROM event WHERE kind='assignment.ended_without_report'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);
    }
}
