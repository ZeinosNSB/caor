//! OMP provider adapter (`omp --mode acp`) using the shared
//! `caor mcp-scoped` bridge and `WorkerBroker`, matching `antigravity.rs`
//! and `claude.rs` without Bun relay or JS extension files.

use std::fs::{self, Permissions};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::Observation;
use super::binding::send_rpc;
use super::mcp::worker_ops;
use super::worker_broker::WorkerBroker;
use crate::provider_runs::Run;
use caor_engine::engine::{Engine, FakeProvider};
use caor_engine::protocol::ProviderId;
use caor_runtime::managed::OutputProcess;
use caor_runtime::process::{ENV_AGENT_SOCK, ENV_GRANT_FILE, probe_version, resolve_executable};

pub use caor_engine::runtime_specs::RuntimeOmpSpec;

/// Placeholder for the removed legacy OMP Bun-relay invocation type.
/// Native OMP runs use [`AcpInvocation`].
pub struct Invocation;

impl crate::ProviderInvocation for Invocation {
    fn provider_id(&self) -> ProviderId {
        ProviderId::Omp
    }
    fn grant_id(&self) -> i64 {
        0
    }
    fn attempt_id(&self) -> Option<i64> {
        None
    }
    fn cli_version(&self) -> Result<&str> {
        Ok("unobserved")
    }
    fn observe(&mut self, _stop_requested: bool) -> Result<Observation> {
        Ok(Observation::Finished {
            state: "stopped",
            reason: "legacy_removed",
            code: None,
        })
    }
    fn start_turn(&mut self) -> Result<()> {
        Ok(())
    }
    fn close_control(&mut self, _reason: &'static str) {}
}

#[derive(Clone)]
pub struct Config {
    rehearsal: Option<(PathBuf, bool)>,
    runtime: Option<RuntimeOmpSpec>,
    pub auto_dispatch: bool,
    pub pinned_upstream: bool,
}

impl Config {
    pub fn new(omp: &Path, bun: &Path) -> Result<Self> {
        let omp = omp
            .canonicalize()
            .context("locate the installed OMP entry point")?;
        let packages = omp
            .ancestors()
            .nth(4)
            .context("expected OMP under its node_modules directory")?;
        ensure!(
            omp == packages.join("@oh-my-pi/pi-coding-agent/dist/cli.js") && omp.is_file(),
            "expected the installed OMP CLI package entry point"
        );
        let bun = bun
            .canonicalize()
            .context("locate the installed Bun binary")?;
        ensure!(bun.is_file(), "expected an installed Bun binary");
        Ok(Self {
            rehearsal: None,
            runtime: None,
            auto_dispatch: false,
            pinned_upstream: false,
        })
    }

    pub fn from_runtime(mut spec: RuntimeOmpSpec) -> Result<Self> {
        ensure!(
            matches!(
                spec.mode.as_str(),
                "managed_offline" | "authenticated" | "native"
            ),
            "omp.mode must be 'managed_offline', 'authenticated', or 'native'"
        );
        ensure!(
            (1..=64).contains(&spec.max_requests_per_run),
            "omp.max_requests_per_run must be 1..=64"
        );
        ensure!(
            (1..=256).contains(&spec.max_requests_total),
            "omp.max_requests_total must be 1..=256"
        );
        ensure!(
            (1..=120).contains(&spec.request_timeout_secs),
            "omp.request_timeout_secs must be 1..=120"
        );
        ensure!(
            (10..=1800).contains(&spec.session_timeout_secs),
            "omp.session_timeout_secs must be 10..=1800"
        );
        ensure!(
            (64..=8192).contains(&spec.max_output_tokens),
            "omp.max_output_tokens must be 64..=8192"
        );
        if spec.model.as_deref().is_some_and(|m| !m.is_empty()) {
            spec.upstream_model()?;
        }
        ensure!(
            spec.context_window > spec.max_output_tokens,
            "omp.context_window must exceed max_output_tokens"
        );
        if spec.mode == "authenticated" {
            ensure!(
                spec.mock_relay_socket.is_none(),
                "omp.mock_relay_socket requires managed_offline mode"
            );
            let models = spec
                .models_yml
                .as_ref()
                .context("omp.models_yml is required in authenticated mode")?;
            let canon = models
                .canonicalize()
                .context("canonicalize omp.models_yml")?;
            ensure!(canon.is_file(), "omp.models_yml must be a regular file");
            spec.models_yml = Some(canon);
        } else if spec.mode != "native" {
            ensure!(
                spec.expected_upstream_url.is_none(),
                "omp.expected_upstream_url requires authenticated mode"
            );
        }
        let omp = match &spec.omp_executable {
            Some(path) => {
                ensure!(
                    path.is_absolute(),
                    "omp.omp_executable must be an absolute path"
                );
                path.clone()
            }
            None => resolve_executable(None, "omp")?,
        };
        if spec.mode == "native" {
            let auto_dispatch = spec.auto_dispatch.unwrap_or(false);
            return Ok(Self {
                rehearsal: None,
                runtime: Some(spec),
                auto_dispatch,
                pinned_upstream: false,
            });
        }
        let bun = resolve_executable(spec.bun_executable.as_deref(), "bun")?;
        let mut cfg = Self::new(&omp, &bun)?;
        cfg.auto_dispatch = spec.auto_dispatch.unwrap_or(spec.mode == "managed_offline");
        cfg.runtime = Some(spec);
        Ok(cfg)
    }

    pub fn uses_read_only_rehearsal(&self) -> bool {
        self.rehearsal.is_some()
    }

    pub fn runtime_spec(&self) -> Option<&RuntimeOmpSpec> {
        self.runtime.as_ref()
    }

    pub fn with_rehearsal(mut self, root: PathBuf, authenticated: bool) -> Self {
        self.rehearsal = Some((root, authenticated));
        self
    }

    pub fn launch(
        &self,
        _state: &Path,
        _run: Run,
        _engine: Engine,
        _fake: Arc<FakeProvider>,
    ) -> Result<Invocation> {
        bail!(
            "legacy OMP Bun relay/JS extensions have been removed; use omp.mode = \"native\" (ACP + mcp-scoped)"
        )
    }
}

const ACP_VERSION: u64 = 1;
const OMP_MCP_SERVER: &str = "orchestration_engine";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const SUPERVISOR_OPS: &str = "objective.get,role.discover,supervisor.briefing,intervention.ask,task.create,task.fan_out,task.depend,task.revise,task.assign,task.follow_up,group.status,race.create,race.status,race.resolve,inbox.list,result.get,delegation.get,git.delivery_status,objective.propose_completion";

#[derive(Clone)]
pub struct AcpConfig {
    pub executable: PathBuf,
    pub self_bin: PathBuf,
    pub model: Option<String>,
    pub turn_timeout_secs: u64,
}

impl AcpConfig {
    pub fn new(
        executable: Option<&Path>,
        self_bin: Option<&Path>,
        model: Option<String>,
        turn_timeout_secs: u64,
    ) -> Result<Self> {
        ensure!(
            (10..=1800).contains(&turn_timeout_secs),
            "omp.session_timeout_secs must be 10..=1800"
        );
        let self_bin = match self_bin {
            Some(p) => p.canonicalize().context("canonicalize omp self_bin")?,
            None => std::env::current_exe().context("locate current caor binary")?,
        };
        ensure!(self_bin.is_file(), "self_bin must be a file");
        let executable = resolve_executable(executable, "omp")?;
        Ok(Self {
            executable,
            self_bin,
            model,
            turn_timeout_secs,
        })
    }

    pub fn launch(
        &self,
        state: &Path,
        run: Run,
        agent_socket: &Path,
        engine: Engine,
        fake: Arc<FakeProvider>,
    ) -> Result<AcpInvocation> {
        ensure!(
            fs::symlink_metadata(agent_socket).is_ok_and(|m| m.file_type().is_socket()),
            "agent socket is required for OMP ACP scoped MCP bridge"
        );
        let cli_version = probe_version(&self.executable, "omp");
        let root = tempfile::Builder::new()
            .prefix("omp-caor-")
            .tempdir_in(state)?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        let work_dir = root.path().join("work");
        fs::create_dir_all(&work_dir)?;

        let grant_file = root.path().join("grant");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&grant_file)?
            .write_all(run.token.as_bytes())?;

        let mut composed_prompt: Option<String> = None;
        let (
            writable_worktree,
            allowed_scopes,
            has_candidate_review,
            allow_validation_exec,
            allow_judge_eval,
            fallback_work_root,
        ) = if let Some(aid) = run.attempt_id {
            let conn = engine.connect()?;
            let item = caor_engine::engine::assignment(&conn, aid)?;
            let has_candidate_review = item.candidate.is_some();
            let (allow_validation_exec, allow_judge_eval) = super::mcp::worker_capability_flags(
                item.worker_scope.as_ref(),
                item.worker_role.as_ref(),
            );
            let (scope_kind, wt_path): (String, Option<String>) = conn.query_row(
                "SELECT scope_kind, worktree_path FROM attempt WHERE id=?1",
                [aid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (wt_canon, scopes) = if scope_kind == "worktree" {
                let wt = wt_path.context("worktree attempt missing worktree_path")?;
                let canon = PathBuf::from(wt)
                    .canonicalize()
                    .context("canonicalize OMP attempt worktree")?;
                ensure!(canon.is_dir(), "worktree_path must be a directory");
                let work_scope = caor_engine::git_operations::worker_worktree_scope(&conn, aid)?;
                let scopes = work_scope
                    .unwrap_or_else(|| ".".into())
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>();
                (Some(canon), scopes)
            } else {
                (None, vec![])
            };
            let scoped_ops = worker_ops(
                wt_canon.is_some(),
                has_candidate_review,
                allow_validation_exec,
                allow_judge_eval,
            );
            if let Some(role_snap) = &item.worker_role {
                let effective_scope = item
                    .worker_scope
                    .clone()
                    .unwrap_or(caor_engine::worker_roles::RoleScope::ReadOnly);
                let tool_names: Vec<String> =
                    scoped_ops.iter().map(|op| (*op).to_owned()).collect();
                let registry = engine.role_registry()?;
                let ws_instructions = item.worktree_path.as_deref().and_then(|p| {
                    caor_engine::prompt_composer::load_workspace_instructions(Path::new(p))
                });
                let composed = caor_engine::prompt_composer::compose_worker_prompt(
                    &caor_engine::prompt_composer::PromptInput {
                        base_contract: registry.base_contract(),
                        role: role_snap,
                        workspace_instructions: ws_instructions.as_deref(),
                        task_id: item.task_id,
                        task_rev: item.task_rev,
                        attempt_id: aid,
                        brief: &item.brief,
                        criterion: &item.criterion,
                        scope: &effective_scope,
                        follow_up_context: None,
                        skills: &[],
                        allowed_tools: &tool_names,
                        has_candidate_review,
                    },
                );
                composed_prompt = Some(composed.combined_prompt);
            }
            let fallback_wt = if wt_canon.is_none() {
                item.worktree_path
                    .as_deref()
                    .map(|wt| PathBuf::from(wt).canonicalize())
                    .transpose()
                    .context("canonicalize OMP attempt worktree")?
            } else {
                None
            };
            (
                wt_canon,
                scopes,
                has_candidate_review,
                allow_validation_exec,
                allow_judge_eval,
                fallback_wt,
            )
        } else {
            (None, vec![], false, false, false, None)
        };

        let is_writable = writable_worktree.is_some();
        let (broker, mcp_sock_path) = if let Some(ref wt) = writable_worktree {
            let sock = root.path().join("grant.sock");
            let broker = WorkerBroker::start(
                &sock,
                engine.clone(),
                fake,
                run.token.clone(),
                run.attempt_id,
                wt.clone(),
                Some(wt.clone()),
                allowed_scopes,
            )?;
            (Some(broker), sock)
        } else if run.attempt_id.is_some() {
            let work_root = fallback_work_root.unwrap_or_else(|| work_dir.clone());
            let sock = root.path().join("grant.sock");
            let broker = WorkerBroker::start(
                &sock,
                engine.clone(),
                fake,
                run.token.clone(),
                run.attempt_id,
                work_root,
                None,
                vec![],
            )?;
            (Some(broker), sock)
        } else {
            (None, agent_socket.to_path_buf())
        };

        let ops = if run.attempt_id.is_some() {
            worker_ops(
                is_writable,
                has_candidate_review,
                allow_validation_exec,
                allow_judge_eval,
            )
            .join(",")
        } else {
            SUPERVISOR_OPS.to_owned()
        };

        let mut cmd = std::process::Command::new(&self.executable);
        cmd.args(["--mode", "acp", "--no-session", "--no-extensions", "--cwd"])
            .arg(&work_dir);
        if let Some(model) = self.model.as_deref().filter(|m| !m.is_empty()) {
            cmd.args(["--model", model]);
        }
        let mut process = OutputProcess::spawn(&mut cmd, Stdio::piped())?;
        let mut stdin = process.take_stdin().context("omp acp stdin pipe")?;

        // Kick off ACP initialize handshake immediately.
        let _ = send_rpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": ACP_VERSION,
                    "clientCapabilities": {},
                    "clientInfo": { "name": "caor", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
        );
        let _ = stdin.flush();

        let prompt = composed_prompt.unwrap_or_else(|| {
            if run.attempt_id.is_some() {
                caor_engine::provider_catalog::WORKER_PROMPT.to_owned()
            } else {
                caor_engine::provider_catalog::SUPERVISOR_PROMPT.to_owned()
            }
        });

        Ok(AcpInvocation {
            grant_id: run.grant_id,
            run_id: run.id,
            attempt_id: run.attempt_id,
            engine,
            process,
            stdin: Some(stdin),
            _root: root,
            _broker: broker,
            cli_version: cli_version.unwrap_or_else(|| "unobserved".into()),
            reported_model: None,
            session_id: None,
            prompt,
            self_bin: self.self_bin.clone(),
            mcp_sock_path,
            grant_file,
            work_dir,
            ops,
            turn_started: false,
            closing: None,
            deadline: Instant::now() + Duration::from_secs(self.turn_timeout_secs),
        })
    }
}

pub struct AcpInvocation {
    pub grant_id: i64,
    run_id: i64,
    pub attempt_id: Option<i64>,
    engine: Engine,
    process: OutputProcess,
    stdin: Option<ChildStdin>,
    _root: TempDir,
    _broker: Option<WorkerBroker>,
    cli_version: String,
    reported_model: Option<String>,
    session_id: Option<String>,
    prompt: String,
    self_bin: PathBuf,
    mcp_sock_path: PathBuf,
    grant_file: PathBuf,
    work_dir: PathBuf,
    ops: String,
    turn_started: bool,
    closing: Option<(Instant, &'static str)>,
    deadline: Instant,
}

impl AcpInvocation {
    fn drain_events(&mut self) -> Option<Observation> {
        let mut obs = None;
        while let Ok(raw) = self.process.messages.try_recv() {
            let Ok(msg) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            let id = msg.get("id").and_then(Value::as_u64);
            if id == Some(1) && msg.get("result").is_some() {
                if let Some(ref mut stdin) = self.stdin {
                    let _ = send_rpc(
                        stdin,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "session/new",
                            "params": {
                                "cwd": self.work_dir,
                                "mcpServers": [{
                                    "name": OMP_MCP_SERVER,
                                    "command": self.self_bin,
                                    "args": ["mcp-scoped", self.ops],
                                    "env": [
                                        { "name": ENV_AGENT_SOCK, "value": self.mcp_sock_path },
                                        { "name": ENV_GRANT_FILE, "value": self.grant_file }
                                    ]
                                }]
                            }
                        }),
                    );
                    let _ = stdin.flush();
                }
            } else if id == Some(2)
                && let Some(result) = msg.get("result")
            {
                if let Some(model) = result["configOptions"]
                    .as_array()
                    .and_then(|opts| opts.iter().find(|o| o["id"] == "model"))
                    .and_then(|o| o["currentValue"].as_str())
                    .filter(|m| !m.is_empty())
                {
                    self.reported_model = Some(model.to_owned());
                }
                if let Some(sid) = result["sessionId"].as_str().filter(|s| !s.is_empty()) {
                    self.session_id = Some(sid.to_owned());
                    obs = Some(Observation::Ready(sid.to_owned()));
                }
            } else if msg.get("method").and_then(Value::as_str) == Some("session/update")
                && let Some(update) = msg.pointer("/params/update")
                && let Some(aid) = self.attempt_id
            {
                let kind = update["sessionUpdate"].as_str().unwrap_or("");
                if matches!(kind, "tool_call" | "tool_call_update")
                    && let Some(status_str) = update["status"].as_str()
                    && matches!(status_str, "completed" | "failed")
                {
                    // Never persist raw ACP `title` (may embed commands/args/secrets).
                    let tool_kind = update["kind"].as_str().unwrap_or("omp_tool");
                    let op = match tool_kind {
                        "read" => caor_protocol::observability::ActivityOp::Read,
                        "edit" | "write" => caor_protocol::observability::ActivityOp::Modify,
                        "delete" => caor_protocol::observability::ActivityOp::Delete,
                        _ => caor_protocol::observability::ActivityOp::Test,
                    };
                    let tool_status = if status_str == "failed" {
                        caor_protocol::observability::ActivityStatus::Error
                    } else {
                        caor_protocol::observability::ActivityStatus::Ok
                    };
                    let _ =
                        self.engine
                            .record_activity(&caor_engine::activity::RecordActivityInput {
                                attempt_id: aid,
                                provider_run_id: Some(self.run_id),
                                session_id: self.session_id.as_deref(),
                                source:
                                    caor_protocol::observability::ActivitySource::ProviderNative,
                                tier: caor_protocol::observability::ActivityTier::Observed,
                                op,
                                file_path: ".",
                                tool_name: Some(tool_kind),
                                tool_status,
                                ts_ms: None,
                            });
                }
            }
        }
        obs
    }

    pub fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        if stop_requested {
            self.close_control("operator_stop");
        } else if self.closing.is_none() && Instant::now() >= self.deadline {
            self.close_control("turn_timeout");
        }
        if let Some(obs) = self.drain_events() {
            return Ok(obs);
        }
        if let Some(status) = self.process.try_wait()? {
            let reason = self.closing.map(|(_, r)| r).unwrap_or("process_exited");
            return Ok(Observation::Finished {
                state: if reason == "process_exited" {
                    "exited"
                } else {
                    "stopped"
                },
                reason,
                code: status.code(),
            });
        }
        if let Some((until, reason)) = self.closing
            && Instant::now() >= until
        {
            let _ = self.process.kill();
            let code = self
                .process
                .wait_bounded(Duration::from_secs(2))
                .ok()
                .and_then(|s| s.code());
            return Ok(Observation::Finished {
                state: "stopped",
                reason,
                code,
            });
        }
        Ok(Observation::Pending)
    }

    pub fn start_turn(&mut self) -> Result<()> {
        if self.turn_started {
            return Ok(());
        }
        let Some(ref sid) = self.session_id else {
            return Ok(());
        };
        self.turn_started = true;
        if let Some(ref mut stdin) = self.stdin {
            let _ = send_rpc(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "session/prompt",
                    "params": {
                        "sessionId": sid,
                        "prompt": [{ "type": "text", "text": self.prompt }]
                    }
                }),
            );
            let _ = stdin.flush();
        }
        Ok(())
    }

    pub fn close_control(&mut self, reason: &'static str) {
        if self.closing.is_none() {
            self.closing = Some((Instant::now() + SHUTDOWN_GRACE, reason));
            self.stdin.take();
        }
    }
}

impl super::ProviderInvocation for AcpInvocation {
    fn provider_id(&self) -> ProviderId {
        ProviderId::Omp
    }
    fn grant_id(&self) -> i64 {
        self.grant_id
    }
    fn attempt_id(&self) -> Option<i64> {
        self.attempt_id
    }
    fn cli_version(&self) -> Result<&str> {
        Ok(&self.cli_version)
    }
    fn reported_model(&self) -> Option<&str> {
        self.reported_model.as_deref()
    }
    fn bound_scope(&self, db: &rusqlite::Connection) -> Result<bool> {
        let active: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_grant g LEFT JOIN attempt a ON a.id=g.attempt_id \
             WHERE g.id=?1 AND g.revoked=0 AND (g.attempt_id IS NULL OR (a.cancel_requested=0 AND a.state NOT IN ('cancelled','failed'))))",
            [self.grant_id],
            |r| r.get(0),
        )?;
        Ok(active)
    }
    fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        Self::observe(self, stop_requested)
    }
    fn start_turn(&mut self) -> Result<()> {
        Self::start_turn(self)
    }
    fn close_control(&mut self, reason: &'static str) {
        Self::close_control(self, reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_config_rejects_out_of_bounds_timeout() {
        assert!(
            AcpConfig::new(
                Some(Path::new("/bin/sh")),
                Some(Path::new("/bin/sh")),
                None,
                5
            )
            .is_err()
        );
    }

    #[test]
    fn acp_config_accepts_none_model() {
        let cfg = AcpConfig::new(
            Some(Path::new("/bin/sh")),
            Some(Path::new("/bin/sh")),
            None,
            60,
        )
        .expect("valid omp acp config");
        assert!(cfg.model.is_none());
    }
}
