use std::fs::{self, Permissions};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::Observation;
use super::mcp::worker_ops;
use super::worker_broker::WorkerBroker;
use crate::provider_runs::Run;
use caor_engine::engine::{Engine, FakeProvider};
use caor_engine::protocol::ProviderId;
use caor_runtime::managed::OutputProcess;
use caor_runtime::process::{
    DEFAULT_SANDBOX_PATH, ENV_AGENT_SOCK, ENV_GRANT_FILE, LaunchBuilder, SANDBOX_HOME,
    probe_version, resolve_executable,
};

const CLAUDE_SERVER: &str = "orchestration_engine";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const SUPERVISOR_OPS: &str = "objective.get,role.discover,supervisor.briefing,intervention.ask,task.create,task.fan_out,task.depend,task.revise,task.assign,task.follow_up,group.status,race.create,race.status,race.resolve,inbox.list,result.get,delegation.get,git.delivery_status,objective.propose_completion";

pub use caor_engine::provider_catalog::CLAUDE_TRUSTED_PROFILE as TRUSTED_PROFILE;
pub use caor_engine::runtime_specs::ClaudeMode as Mode;
pub use caor_engine::runtime_specs::RuntimeClaudeSpec;

#[derive(Clone)]
pub struct Config {
    pub spec: RuntimeClaudeSpec,
    self_bin: PathBuf,
    executable: PathBuf,
}

impl Config {
    pub fn from_runtime(spec: RuntimeClaudeSpec) -> Result<Self> {
        ensure!(
            (10..=600).contains(&spec.turn_timeout_secs),
            "claude.turn_timeout_secs must be 10..=600"
        );
        ensure!(
            (1..=16).contains(&spec.max_turns),
            "claude.max_turns must be 1..=16"
        );
        if spec.mode == Mode::TrustedNative {
            ensure!(
                spec.acknowledge_provider_policy_trust,
                "Claude Trusted Native requires acknowledge_provider_policy_trust=true"
            );
            ensure!(
                (10..=600).contains(&spec.invocation_timeout_secs),
                "claude.invocation_timeout_secs must be 10..=600"
            );
            ensure!(
                spec.config_dir
                    .as_ref()
                    .is_some_and(|p| p.is_absolute() && p.is_dir()),
                "Claude Trusted Native requires an explicit native config_dir"
            );
        }
        let self_bin = match &spec.self_bin {
            Some(p) => p.canonicalize().context("canonicalize claude self_bin")?,
            None => std::env::current_exe().context("locate current caor binary")?,
        };
        ensure!(self_bin.is_file(), "self_bin must be a file");
        let executable = resolve_executable(spec.executable.as_deref(), "claude")?;
        Ok(Self {
            spec,
            self_bin,
            executable,
        })
    }

    pub fn launch(
        &self,
        state: &Path,
        run: Run,
        agent_socket: &Path,
        engine: Engine,
        fake: Arc<FakeProvider>,
    ) -> Result<Invocation> {
        let mode = self.spec.mode;
        ensure!(
            (mode == Mode::TrustedNative) == (run.profile_revision == TRUSTED_PROFILE),
            "requested Claude execution profile is not configured"
        );
        ensure!(
            fs::symlink_metadata(agent_socket).is_ok_and(|m| m.file_type().is_socket()),
            "agent socket is required for Claude scoped MCP bridge"
        );

        let cli_version = probe_version(&self.executable, "claude");
        let root = tempfile::Builder::new()
            .prefix("claude-caor-")
            .tempdir_in(state)?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;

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
            if let Some(scope) = &item.worker_scope {
                ensure!(
                    (item.scope_kind == "worktree")
                        == matches!(scope, caor_engine::worker_roles::RoleScope::Worktree { .. }),
                    "attempt scope disagrees with the pinned task revision",
                );
            }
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
                    .context("canonicalize Claude attempt worktree")?;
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
                let tool_names = scoped_ops
                    .iter()
                    .map(|op| (*op).to_owned())
                    .collect::<Vec<_>>();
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
                if let Some(wt) = item.worktree_path.as_deref() {
                    let canon = PathBuf::from(wt)
                        .canonicalize()
                        .context("canonicalize Claude attempt worktree")?;
                    ensure!(canon.is_dir(), "worktree_path must be a directory");
                    Some(canon)
                } else {
                    None
                }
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
        let is_writable_worktree = writable_worktree.is_some();

        let (broker_guard, mcp_sock_path) = if let Some(ref wt) = writable_worktree {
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
            let work_root = match fallback_work_root {
                Some(canon) => canon,
                None => {
                    ensure!(
                        !allow_validation_exec,
                        "validation execution requires a valid worktree_path"
                    );
                    let fallback = root.path().join("work");
                    fs::create_dir_all(&fallback)?;
                    fallback
                }
            };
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
                is_writable_worktree,
                has_candidate_review,
                allow_validation_exec,
                allow_judge_eval,
            )
            .join(",")
        } else {
            SUPERVISOR_OPS.to_owned()
        };

        let mcp_config_path = root.path().join("mcp_config.json");
        let mut builder = if mode == Mode::TrustedNative {
            LaunchBuilder::online(&[])
        } else {
            LaunchBuilder::offline()
        };
        let bridge = builder.agent_bridge(&self.self_bin, &mcp_sock_path, &grant_file);
        fs::write(
            &mcp_config_path,
            serde_json::to_vec(&json!({
                "mcpServers": {
                    CLAUDE_SERVER: {
                        "command": bridge.binary,
                        "args": ["mcp-scoped", ops],
                        "env": {
                            ENV_AGENT_SOCK: bridge.socket,
                            ENV_GRANT_FILE: bridge.grant_file,
                        }
                    }
                }
            }))?,
        )?;
        #[cfg(target_os = "macos")]
        let mcp_config_arg = mcp_config_path.to_string_lossy().into_owned();
        #[cfg(not(target_os = "macos"))]
        let mcp_config_arg = "/tmp/mcp_config.json".to_owned();
        builder
            .bind_home(&home)
            .env("PATH", DEFAULT_SANDBOX_PATH)
            .ro_bind(&mcp_config_path, "/tmp/mcp_config.json")
            .chdir("/tmp");

        if mode == Mode::TrustedNative
            && let Some(ref cfg_dir) = self.spec.config_dir
        {
            let target_dir = format!("{SANDBOX_HOME}/.claude");
            builder.ro_bind_env("CLAUDE_CONFIG_DIR", cfg_dir, &target_dir);
        }

        let exe_in_sandbox = builder.executable(&self.executable, "claude");
        if Path::new("/opt/claude-code").is_dir() {
            builder.ro_bind("/opt/claude-code", "/opt/claude-code");
        }
        let mut cmd = builder.into_command(&exe_in_sandbox);
        cmd.args([
            "-p",
            "--no-session-persistence",
            "--input-format",
            "text",
            "--output-format",
            "stream-json",
            "--verbose",
            "--strict-mcp-config",
            "--mcp-config",
            &mcp_config_arg,
            "--max-turns",
        ])
        .arg(self.spec.max_turns.to_string());

        if let Some(model) = self.spec.model.as_deref().filter(|m| !m.is_empty()) {
            cmd.args(["--model", model]);
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut process = OutputProcess::spawn(&mut cmd, Stdio::piped())?;
        let stdin = process.take_stdin().context("claude stdin pipe")?;

        let prompt = composed_prompt.unwrap_or_else(|| {
            if run.attempt_id.is_some() {
                caor_engine::provider_catalog::WORKER_PROMPT.to_owned()
            } else {
                caor_engine::provider_catalog::SUPERVISOR_PROMPT.to_owned()
            }
        });

        Ok(Invocation {
            grant_id: run.grant_id,
            run_id: run.id,
            attempt_id: run.attempt_id,
            engine,
            session_id: None,
            pending_tools: std::collections::HashMap::new(),
            process,
            stdin: Some(stdin),
            _root: root,
            _broker: broker_guard,
            cli_version: cli_version.unwrap_or_else(|| "unobserved".into()),
            reported_model: None,
            prompt,
            turn_started: false,
            ready_sent: false,
            scope_verified: false,
            scope_verified_sent: false,
            deadline: Instant::now() + Duration::from_secs(self.spec.turn_timeout_secs),
            closing: None,
        })
    }
}

pub struct Invocation {
    pub grant_id: i64,
    run_id: i64,
    pub attempt_id: Option<i64>,
    engine: Engine,
    session_id: Option<String>,
    pending_tools: std::collections::HashMap<
        String,
        (caor_protocol::observability::ActivityOp, String, String),
    >,
    process: OutputProcess,
    stdin: Option<ChildStdin>,
    _root: TempDir,
    _broker: Option<WorkerBroker>,
    cli_version: String,
    reported_model: Option<String>,
    prompt: String,
    turn_started: bool,
    ready_sent: bool,
    scope_verified: bool,
    scope_verified_sent: bool,
    deadline: Instant,
    closing: Option<(Instant, &'static str)>,
}

impl Invocation {
    fn drain_events(&mut self) -> Result<Option<Observation>> {
        let mut obs = None;
        while let Ok(raw) = self.process.messages.try_recv() {
            let Ok(msg) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            if msg["type"] == "system" && msg["subtype"] == "init" {
                if let Some(model) = msg["model"].as_str().filter(|m| !m.is_empty()) {
                    self.reported_model = Some(model.to_owned());
                }
                if msg["mcp_servers"].as_array().is_some_and(|servers| {
                    servers
                        .iter()
                        .any(|s| s["name"] == CLAUDE_SERVER && s["status"] == "connected")
                }) {
                    self.scope_verified = true;
                }
                if !self.ready_sent {
                    let sid = msg["session_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("claude-session")
                        .to_owned();
                    self.session_id = Some(sid.clone());
                    self.ready_sent = true;
                    obs = Some(Observation::Ready(sid));
                }
            } else if msg["type"] == "assistant" {
                if let Some(model) = msg["message"]["model"].as_str().filter(|m| !m.is_empty()) {
                    self.reported_model = Some(model.to_owned());
                }
                if self.attempt_id.is_some()
                    && let Some(blocks) = msg["message"]["content"].as_array()
                {
                    for block in blocks {
                        if block["type"] != "tool_use" || self.pending_tools.len() >= 256 {
                            continue;
                        }
                        let Some(id) = block["id"].as_str() else {
                            continue;
                        };
                        let Some(name) = block["name"].as_str() else {
                            continue;
                        };
                        let op = match name {
                            "Read" => caor_protocol::observability::ActivityOp::Read,
                            "Write" => caor_protocol::observability::ActivityOp::Create,
                            "Edit" | "MultiEdit" | "NotebookEdit" => {
                                caor_protocol::observability::ActivityOp::Modify
                            }
                            _ if name.ends_with("repo_read")
                                || name.ends_with("candidate_inspect") =>
                            {
                                caor_protocol::observability::ActivityOp::Read
                            }
                            _ if name.ends_with("worktree_write") => {
                                caor_protocol::observability::ActivityOp::Modify
                            }
                            _ if name.ends_with("git_candidate_commit") => {
                                caor_protocol::observability::ActivityOp::Commit
                            }
                            _ => caor_protocol::observability::ActivityOp::Test,
                        };
                        let path = block["input"]["file_path"]
                            .as_str()
                            .or_else(|| block["input"]["path"].as_str())
                            .unwrap_or(".")
                            .to_owned();
                        self.pending_tools
                            .insert(id.to_owned(), (op, path, name.to_owned()));
                    }
                }
            } else if msg["type"] == "user"
                && let Some(aid) = self.attempt_id
                && let Some(blocks) = msg["message"]["content"].as_array()
            {
                for block in blocks {
                    if block["type"] != "tool_result" {
                        continue;
                    }
                    let Some(id) = block["tool_use_id"].as_str() else {
                        continue;
                    };
                    if let Some((op, path, name)) = self.pending_tools.remove(id) {
                        let tool_status = if block["is_error"].as_bool().unwrap_or(false) {
                            caor_protocol::observability::ActivityStatus::Error
                        } else {
                            caor_protocol::observability::ActivityStatus::Ok
                        };
                        let _ = self.engine.record_activity(
                            &caor_engine::activity::RecordActivityInput {
                                attempt_id: aid,
                                provider_run_id: Some(self.run_id),
                                session_id: self.session_id.as_deref(),
                                source:
                                    caor_protocol::observability::ActivitySource::ProviderNative,
                                tier: caor_protocol::observability::ActivityTier::Observed,
                                op,
                                file_path: &path,
                                tool_name: Some(&name),
                                tool_status,
                                ts_ms: None,
                            },
                        );
                    }
                }
            }
        }
        if obs.is_none() && self.ready_sent && self.scope_verified && !self.scope_verified_sent {
            self.scope_verified_sent = true;
            obs = Some(Observation::ScopeVerified);
        }
        Ok(obs)
    }

    pub fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        if stop_requested {
            self.close_control("operator_stop");
        } else if self.closing.is_none() && Instant::now() >= self.deadline {
            self.close_control("turn_timeout");
        }
        if let Some(obs) = self.drain_events()? {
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
        self.turn_started = true;
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(self.prompt.as_bytes());
            let _ = stdin.flush();
            drop(stdin);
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

impl super::ProviderInvocation for Invocation {
    fn provider_id(&self) -> ProviderId {
        ProviderId::Claude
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
    fn from_runtime_rejects_invalid_bounds() {
        let spec = RuntimeClaudeSpec {
            executable: Some(PathBuf::from("/bin/sh")),
            self_bin: Some(PathBuf::from("/bin/sh")),
            model: None,
            mode: Mode::Offline,
            acknowledge_provider_policy_trust: false,
            config_dir: None,
            turn_timeout_secs: 5,
            max_turns: 4,
            invocation_timeout_secs: 60,
        };
        assert!(Config::from_runtime(spec).is_err());
    }

    #[test]
    fn from_runtime_requires_trust_ack_for_trusted_native() {
        let spec = RuntimeClaudeSpec {
            executable: Some(PathBuf::from("/bin/sh")),
            self_bin: Some(PathBuf::from("/bin/sh")),
            model: None,
            mode: Mode::TrustedNative,
            acknowledge_provider_policy_trust: false,
            config_dir: Some(PathBuf::from("/tmp")),
            turn_timeout_secs: 60,
            max_turns: 4,
            invocation_timeout_secs: 60,
        };
        assert!(Config::from_runtime(spec).is_err());
    }

    #[test]
    fn from_runtime_accepts_optional_model_none() {
        let spec = RuntimeClaudeSpec {
            executable: Some(PathBuf::from("/bin/sh")),
            self_bin: Some(PathBuf::from("/bin/sh")),
            model: None,
            mode: Mode::Offline,
            acknowledge_provider_policy_trust: false,
            config_dir: None,
            turn_timeout_secs: 60,
            max_turns: 4,
            invocation_timeout_secs: 60,
        };
        let cfg = Config::from_runtime(spec).expect("valid offline claude spec");
        assert!(cfg.spec.model.is_none());
    }
}
