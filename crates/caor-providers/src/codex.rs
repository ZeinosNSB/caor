use std::collections::HashSet;
use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::Observation;
use super::binding::{SessionBinding, Submission, nonblocking, send_rpc};
use super::worker_broker::WorkerBroker;
use crate::provider_runs::Run;
use caor_engine::engine::{Engine, FakeProvider};
use caor_runtime::managed::{AfterProviderSpawn, OutputProcess};
#[cfg(not(target_os = "macos"))]
use caor_runtime::process::SANDBOX_HOME;
use caor_runtime::process::{
    DEFAULT_SANDBOX_PATH, ENV_AGENT_SOCK, ENV_GRANT_FILE, LaunchBuilder, probe_version_with_env,
    resolve_executable,
};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const MCP_DISCOVERY_PAGE_LIMIT: usize = 8;
const MCP_DISCOVERY_SWEEP_LIMIT: usize = 32;
const MCP_DISCOVERY_DELAY: Duration = Duration::from_millis(250);
const CANARY_SERVER: &str = "orchestration_engine";
pub use caor_engine::provider_catalog::CODEX_TRUSTED_PROFILE as TRUSTED_PROFILE;
const SUPERVISOR_OPS: &str = "objective.get,role.discover,supervisor.briefing,intervention.ask,task.create,task.fan_out,task.depend,task.revise,task.assign,task.follow_up,group.status,race.create,race.status,race.resolve,inbox.list,result.get,delegation.get,git.delivery_status,objective.propose_completion";

pub use caor_engine::runtime_specs::CodexMode as Mode;
pub use caor_engine::runtime_specs::RuntimeCodexSpec;

#[derive(Clone)]
pub struct Config {
    pub spec: RuntimeCodexSpec,
    self_bin: PathBuf,
    executable: PathBuf,
}

impl Config {
    pub fn from_runtime(spec: RuntimeCodexSpec) -> Result<Self> {
        ensure!(
            (10..=600).contains(&spec.turn_timeout_secs),
            "codex.turn_timeout_secs must be 10..=600"
        );
        ensure!(
            (1..=16).contains(&spec.max_turns),
            "codex.max_turns must be 1..=16"
        );
        if spec.mode != Mode::Offline {
            ensure!(
                spec.acknowledge_provider_policy_trust,
                "Trusted Native requires acknowledge_provider_policy_trust=true"
            );
            let auth = spec
                .auth_json
                .as_ref()
                .context("codex.auth_json path is required for native authentication")?;
            ensure!(auth.is_file(), "codex.auth_json must be a regular file");
        }
        if spec.mode == Mode::TrustedNative {
            ensure!(
                (10..=600).contains(&spec.invocation_timeout_secs),
                "codex.invocation_timeout_secs must be 10..=600"
            );
            ensure!(
                spec.config_toml
                    .as_ref()
                    .is_some_and(|p| p.is_absolute() && p.is_file()),
                "Trusted Native requires an explicit native config file"
            );
        }
        let self_bin = match &spec.self_bin {
            Some(p) => p.canonicalize().context("canonicalize codex self_bin")?,
            None => std::env::current_exe().context("locate current caor binary")?,
        };
        ensure!(self_bin.is_file(), "self_bin must be a file");
        let executable = resolve_executable(spec.executable.as_deref(), "codex")?;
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
            "requested Codex execution profile is not configured"
        );
        ensure!(
            fs::symlink_metadata(agent_socket).is_ok_and(|m| m.file_type().is_socket()),
            "agent socket is required for scoped MCP bridge"
        );

        let cli_version = probe_version_with_env(
            &self.executable,
            "codex",
            &["/home/probe/.codex"],
            &[("CODEX_HOME", "/home/probe/.codex")],
        );
        let root = tempfile::Builder::new()
            .prefix("codex-caor-")
            .tempdir_in(state)?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        let grant_file = root.path().join("grant");
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&grant_file)?
            .write_all(run.token.as_bytes())?;

        let mut mcp_socket = agent_socket.to_path_buf();
        let mut broker = None;
        let mut writable = false;
        let mut composed_prompt: Option<String> = None;
        let ops = if let Some(attempt) = run.attempt_id {
            let db = engine.connect()?;
            let item = caor_engine::engine::assignment(&db, attempt)?;
            if let Some(scope) = &item.worker_scope {
                ensure!(
                    (item.scope_kind == "worktree")
                        == matches!(scope, caor_engine::worker_roles::RoleScope::Worktree { .. }),
                    "attempt scope disagrees with the pinned task revision",
                );
            }
            let (allow_validation_exec, allow_judge_eval) = super::mcp::worker_capability_flags(
                item.worker_scope.as_ref(),
                item.worker_role.as_ref(),
            );
            let worktree_scopes = caor_engine::git_operations::worker_worktree_scope(&db, attempt)?;
            writable = worktree_scopes.is_some();
            let scoped_ops = super::mcp::worker_ops(
                writable,
                item.candidate.is_some(),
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
                        attempt_id: attempt,
                        brief: &item.brief,
                        criterion: &item.criterion,
                        scope: &effective_scope,
                        follow_up_context: None,
                        skills: &[],
                        allowed_tools: &tool_names,
                        has_candidate_review: item.candidate.is_some(),
                    },
                );
                composed_prompt = Some(composed.combined_prompt);
            }
            if let Some(scopes) = worktree_scopes {
                let path: String = db.query_row(
                    "SELECT worktree_path FROM attempt WHERE id=?1",
                    [attempt],
                    |row| row.get(0),
                )?;
                let path = PathBuf::from(path)
                    .canonicalize()
                    .context("canonicalize Codex writable attempt worktree")?;
                ensure!(path.is_dir(), "worktree_path must be a directory");
                mcp_socket = root.path().join("worker.sock");
                broker = Some(WorkerBroker::start(
                    &mcp_socket,
                    engine.clone(),
                    fake,
                    run.token.clone(),
                    Some(attempt),
                    path.clone(),
                    Some(path),
                    scopes
                        .split(',')
                        .map(|scope| scope.trim().to_owned())
                        .collect(),
                )?);
            } else {
                let work_root = if let Some(wt) = item.worktree_path.as_deref() {
                    let canon = PathBuf::from(wt)
                        .canonicalize()
                        .context("canonicalize Codex attempt worktree")?;
                    ensure!(canon.is_dir(), "worktree_path must be a directory");
                    canon
                } else {
                    ensure!(
                        !allow_validation_exec,
                        "validation execution requires a valid worktree_path"
                    );
                    let fallback = root.path().join("work");
                    fs::create_dir_all(&fallback)?;
                    fallback
                };
                mcp_socket = root.path().join("worker.sock");
                broker = Some(WorkerBroker::start(
                    &mcp_socket,
                    engine.clone(),
                    fake,
                    run.token.clone(),
                    Some(attempt),
                    work_root,
                    None,
                    vec![],
                )?);
            }
            scoped_ops.join(",")
        } else {
            SUPERVISOR_OPS.to_owned()
        };

        let mut builder = if mode != Mode::Offline {
            let mut b = LaunchBuilder::online(&["/etc/codex"]);
            if let Some(ref auth) = self.spec.auth_json {
                b.ro_bind(auth, "/home/probe/.codex/auth.json");
            }
            if let Some(ref cfg) = self.spec.config_toml
                && (mode == Mode::TrustedNative || cfg.is_file())
            {
                b.ro_bind(cfg, "/home/probe/.codex/config.toml");
            }
            b
        } else {
            // Never mount host credentials into an offline sandbox.
            LaunchBuilder::offline()
        };

        #[cfg(not(target_os = "macos"))]
        builder
            .dir(SANDBOX_HOME)
            .dir("/home/probe/.codex")
            .env("HOME", SANDBOX_HOME)
            .env("CODEX_HOME", "/home/probe/.codex");
        #[cfg(target_os = "macos")]
        {
            let host_codex_home = root.path().join(".codex");
            std::fs::create_dir_all(&host_codex_home)?;
            if mode != Mode::Offline {
                if let Some(ref auth) = self.spec.auth_json {
                    let _ = std::fs::copy(auth, host_codex_home.join("auth.json"));
                }
                if let Some(ref cfg) = self.spec.config_toml
                    && cfg.is_file()
                {
                    let _ = std::fs::copy(cfg, host_codex_home.join("config.toml"));
                }
            }
            builder
                .bind_home(root.path())
                .env("CODEX_HOME", host_codex_home.to_string_lossy().into_owned());
        }
        builder.env("PATH", DEFAULT_SANDBOX_PATH).chdir("/tmp");
        let bridge = builder.agent_bridge(&self.self_bin, &mcp_socket, &grant_file);
        let exe_in_sandbox = builder.executable(&self.executable, "codex");
        let mut cmd = builder.into_command(&exe_in_sandbox);
        cmd.args([
            "-c",
            &format!("mcp_servers.{CANARY_SERVER}.command=\"{}\"", bridge.binary),
            "-c",
            &format!("mcp_servers.{CANARY_SERVER}.args=[\"mcp-scoped\", \"{ops}\"]"),
            "-c",
            &format!(
                "mcp_servers.{CANARY_SERVER}.env_vars=[\"{ENV_AGENT_SOCK}\",\"{ENV_GRANT_FILE}\"]"
            ),
        ]);
        if mode == Mode::TrustedNative {
            cmd.args([
                "-c",
                "agents.enabled=false",
                "-c",
                "features.multi_agent_v2.enabled=false",
                "-c",
                "features.multi_agent_v2.disable_native_tools=true",
                "-c",
                "approval_policy=\"on-request\"",
                "-c",
                "sandbox_mode=\"read-only\"",
            ]);
        }
        cmd.arg("app-server");

        if mode != Mode::Offline {
            cmd.arg("--strict-config");
        }
        let binding = SessionBinding::load(engine.clone(), &run)?;
        let mut process = OutputProcess::spawn(&mut cmd, Stdio::piped())?;
        let mut input = process.take_stdin().context(AfterProviderSpawn)?;
        nonblocking(&input).context(AfterProviderSpawn)?;
        send_rpc(
            &mut input,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {"name": "caor", "version": env!("CARGO_PKG_VERSION")},
                    "capabilities": {"experimentalApi": true}
                }
            }),
        )
        .context(AfterProviderSpawn)?;

        Ok(Invocation {
            cli_version,
            process,
            input: Some(input),
            _broker: broker,
            _root: root,
            engine,
            binding,
            model: self.spec.model.clone(),
            reasoning_effort: self.spec.reasoning_effort.clone(),
            mode,
            ops,
            writable,
            attempt_id: run.attempt_id,
            composed_prompt,
            prompt_uncertain: false,
            turn_timeout: Duration::from_secs(self.spec.turn_timeout_secs),
            invocation_deadline: (mode == Mode::TrustedNative)
                .then(|| Instant::now() + Duration::from_secs(self.spec.invocation_timeout_secs)),
            max_turns: self.spec.max_turns,
            grant_id: run.grant_id,
            phase: Phase::AwaitInit,
            mcp_discovery: McpDiscovery::default(),
            next_rpc_id: 2,
            thread_id: None,
            active_turn_id: None,
            interrupt_rpc_id: None,
            turns_sent: 0,
            last_report_count: 0,
            stop_reason: None,
            deadline: Instant::now() + Duration::from_secs(20),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    AwaitInit,
    AwaitMcpList,
    AwaitMcpRetry,
    AwaitThreadStart,
    Ready,
    RunningTurn,
    WaitingForWorkers,
    Finishing,
}

impl super::ProviderInvocation for Invocation {
    fn provider_id(&self) -> caor_engine::protocol::ProviderId {
        caor_engine::protocol::ProviderId::Codex
    }

    fn grant_id(&self) -> i64 {
        self.grant_id
    }

    fn attempt_id(&self) -> Option<i64> {
        self.attempt_id
    }

    fn cli_version(&self) -> Result<&str> {
        Ok(self.cli_version.as_deref().unwrap_or("unobserved"))
    }

    fn reported_model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn bound_scope(&self, db: &rusqlite::Connection) -> Result<bool> {
        Invocation::bound_scope(self, db)
    }

    fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        Invocation::observe(self, stop_requested)
    }

    fn start_turn(&mut self) -> Result<()> {
        Invocation::start_turn(self)
    }

    fn close_control(&mut self, reason: &'static str) {
        Invocation::close_control(self, reason)
    }
}

pub struct Invocation {
    pub cli_version: Option<String>,
    process: OutputProcess,
    input: Option<ChildStdin>,
    _broker: Option<WorkerBroker>,
    _root: TempDir,
    engine: Engine,
    binding: SessionBinding,
    model: Option<String>,
    reasoning_effort: String,
    mode: Mode,
    ops: String,
    writable: bool,
    prompt_uncertain: bool,
    pub attempt_id: Option<i64>,
    composed_prompt: Option<String>,
    turn_timeout: Duration,
    invocation_deadline: Option<Instant>,
    max_turns: u32,
    pub grant_id: i64,
    phase: Phase,
    mcp_discovery: McpDiscovery,
    next_rpc_id: u64,
    thread_id: Option<String>,
    active_turn_id: Option<String>,
    interrupt_rpc_id: Option<u64>,
    turns_sent: u32,
    last_report_count: i64,
    stop_reason: Option<&'static str>,
    deadline: Instant,
}

impl Invocation {
    pub fn close_control(&mut self, reason: &'static str) {
        if self.stop_reason.is_some() {
            return;
        }
        self.stop_reason = Some(reason);
        self.deadline = Instant::now() + SHUTDOWN_GRACE;
        let running = self.phase == Phase::RunningTurn;
        self.phase = Phase::Finishing;
        if running && let (Some(stdin), Some(thread_id)) = (&mut self.input, &self.thread_id) {
            let id = self.next_rpc_id;
            self.next_rpc_id += 1;
            // The native protocol also accepts an empty ID to interrupt startup.
            let turn_id = self.active_turn_id.as_deref().unwrap_or_default();
            if send_rpc(
                stdin,
                &json!({
                    "jsonrpc": "2.0", "id": id, "method": "turn/interrupt",
                    "params": {"threadId": thread_id, "turnId": turn_id}
                }),
            )
            .is_ok()
            {
                self.interrupt_rpc_id = Some(id);
                return;
            }
        }
        self.input.take();
    }

    pub fn start_turn(&mut self) -> Result<()> {
        ensure!(
            self.phase == Phase::Ready,
            "Codex thread has not passed scoped discovery"
        );
        let prompt = if let Some(composed) = self.composed_prompt.clone() {
            composed
        } else if let Some(attempt) = self.attempt_id {
            if self.writable {
                format!(
                    "Use inbox_list, assignment_get and message_ack for attempt {attempt}. Use repo_read and worktree_write only in your assigned scope, submit a candidate with git_candidate_commit, then submit a final report bound to that candidate via report_submit."
                )
            } else {
                format!(
                    "Use inbox_list, assignment_get and message_ack for attempt {attempt}. Complete the read-only assignment and submit a final report via report_submit."
                )
            }
        } else {
            "Call supervisor_briefing to inspect the open objective, existing tasks, reports, and any Operator feedback. Address feedback before proposing completion again. For new work, use objective_get and role_discover, decompose the objective with task_fan_out or task_create, and assign suitable Workers with task_assign.".into()
        };
        self.send_next_turn(&prompt)
    }

    fn send_next_turn(&mut self, prompt: &str) -> Result<()> {
        ensure!(
            matches!(self.phase, Phase::Ready | Phase::WaitingForWorkers)
                && self.stop_reason.is_none()
                && self.turns_sent < self.max_turns,
            "Codex turn not ready"
        );
        if self
            .invocation_deadline
            .is_some_and(|end| Instant::now() >= end)
        {
            self.close_control("invocation_deadline_exceeded");
            return Ok(());
        }
        let stdin = self.input.as_mut().context("Codex control pipe closed")?;
        let thread_id = self
            .thread_id
            .as_deref()
            .context("Codex thread is missing")?;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": self.next_rpc_id,
            "method": "turn/start",
            "params": {
                "threadId": thread_id,
                "effort": self.reasoning_effort,
                "input": [{"type": "text", "text": prompt, "text_elements": []}],
            }
        });
        match self
            .binding
            .submit(Some(thread_id), stdin, &frame, |point| {
                cfg!(debug_assertions)
                    && std::env::var("CAOR_TEST_CODEX_FAILURE").as_deref() == Ok(point)
            })? {
            Submission::ScopeLost => {
                self.close_control("admission_scope_lost");
                return Ok(());
            }
            Submission::Uncertain => {
                self.prompt_uncertain = true;
                self.close_control("prompt_delivery_unverified");
                return Ok(());
            }
            Submission::Submitted => {}
        }
        self.next_rpc_id += 1;
        self.turns_sent += 1;
        self.active_turn_id = None;
        self.phase = Phase::RunningTurn;
        self.deadline = Instant::now() + self.turn_timeout;
        Ok(())
    }

    fn check_continuation(&mut self) -> Result<()> {
        let conn = self.engine.connect()?;
        if let Some(attempt) = self.attempt_id {
            let reported: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM attempt WHERE id=?1 AND state='reported')",
                [attempt],
                |row| row.get(0),
            )?;
            if reported {
                self.close_control("assignment_reported");
            } else if self.turns_sent >= self.max_turns {
                self.close_control("max_turns_reached");
            } else {
                self.send_next_turn("Finish the current assignment using the scoped MCP tools and submit your final report.")?;
            }
            return Ok(());
        }
        if caor_engine::operator_lifecycle::proposal_blocks_supervisor(&conn)? {
            self.phase = Phase::Finishing;
            self.close_control("completion_proposed");
            return Ok(());
        }
        if self.turns_sent >= self.max_turns {
            self.phase = Phase::Finishing;
            self.close_control("max_turns_reached");
            return Ok(());
        }
        let (total_attempts, reported_count): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN state='reported' THEN 1 END) FROM attempt",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if total_attempts > 0
            && reported_count == total_attempts
            && reported_count > self.last_report_count
        {
            if caor_engine::verification::any_awaiting_verification_for_reported_attempts(&conn)? {
                return Ok(());
            }
            self.last_report_count = reported_count;
            let prompt = "All assigned Worker attempts have submitted final reports and no independent verification is pending. Call supervisor_briefing or result_get to inspect every report and its verification status (verified, missing, failed, inconclusive, or not_required). Do not call task_follow_up while verification is pending; only use task_follow_up for a settled failure or an independent requirement. Call objective_propose_completion citing the final report IDs when ready. Do not run shell commands.";
            self.send_next_turn(prompt)?;
        }
        Ok(())
    }

    pub fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        if stop_requested {
            self.close_control("operator_stop");
        }
        if let Some(status) = self.process.try_wait()? {
            if self.phase == Phase::RunningTurn {
                return Ok(Observation::Finished {
                    state: "uncertain",
                    reason: "exit_with_unsettled_turn",
                    code: status.code(),
                });
            }
            return Ok(Observation::Finished {
                state: if status.success() && !self.prompt_uncertain {
                    "exited"
                } else {
                    "uncertain"
                },
                reason: self.stop_reason.unwrap_or(if status.success() {
                    "exited"
                } else {
                    "abnormal_wrapper_exit_unverified"
                }),
                code: status.code(),
            });
        }
        if self.stop_reason.is_none()
            && self
                .invocation_deadline
                .is_some_and(|end| Instant::now() >= end)
        {
            self.close_control("invocation_deadline_exceeded");
        }
        if Instant::now() >= self.deadline {
            if self.stop_reason.is_none() {
                let reason = match self.phase {
                    Phase::AwaitMcpList => "codex_mcp_discovery_timeout",
                    Phase::AwaitMcpRetry => self
                        .mcp_discovery
                        .last_pending
                        .unwrap_or("codex_mcp_discovery_timeout"),
                    _ => "deadline_exceeded",
                };
                self.close_control(reason);
                return Ok(Observation::Pending);
            }
            let code = self
                .process
                .kill()
                .and_then(|()| {
                    self.process
                        .wait_bounded(Duration::from_secs(2))
                        .map_err(std::io::Error::other)
                })
                .ok()
                .and_then(|status| status.code());
            return Ok(Observation::Finished {
                state: "uncertain",
                reason: "forced_shutdown_unverified",
                code,
            });
        }

        for _ in 0..caor_runtime::managed::OUTPUT_QUEUE {
            let Ok(line) = self.process.messages.try_recv() else {
                break;
            };
            let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let msg_id = msg.get("id").and_then(Value::as_u64);
            let raw_id = msg.get("id").cloned();
            let method = msg.get("method").and_then(Value::as_str);

            if self.phase == Phase::Finishing
                && msg_id.is_some()
                && msg_id == self.interrupt_rpc_id
                && method.is_none()
            {
                // A reply bounds protocol shutdown. Only the owned child wait proves exit.
                self.interrupt_rpc_id = None;
                self.input.take();
                continue;
            }
            let expected_reply = method.is_none() && msg_id == Some(self.next_rpc_id - 1);
            match (self.phase, expected_reply, method) {
                (_, _, Some("configWarning")) if self.mode != Mode::Offline => {
                    self.close_control("codex_config_warning");
                }
                (_, _, Some("thread/started")) if self.mode != Mode::Offline => {
                    match msg.pointer("/params/thread/id").and_then(Value::as_str) {
                        Some(id)
                            if !id.is_empty()
                                && self.thread_id.as_deref().is_none_or(|bound| bound == id) =>
                        {
                            self.thread_id = Some(id.to_owned());
                        }
                        _ => self.close_control("codex_session_changed"),
                    }
                }
                (_, _, Some("thread/closed" | "thread/archived")) if self.mode != Mode::Offline => {
                    self.close_control("codex_session_changed");
                }
                (Phase::AwaitInit, true, None) => {
                    if msg.get("result").is_none_or(Value::is_null) || msg.get("error").is_some() {
                        self.close_control("initialize_failed");
                        continue;
                    }
                    if let Some(stdin) = self.input.as_mut() {
                        send_rpc(stdin, &json!({"jsonrpc": "2.0", "method": "initialized"}))?;
                        let id = self.next_rpc_id;
                        self.next_rpc_id += 1;
                        let mut params = json!({
                            "cwd": "/tmp",
                            "allowProviderModelFallback": false, "ephemeral": true
                        });
                        if let Some(model) = self.model.as_deref().filter(|m| !m.is_empty()) {
                            params["model"] = json!(model);
                        }
                        if self.mode == Mode::Offline {
                            params["approvalPolicy"] = json!("untrusted");
                            params["sandbox"] = json!("read-only");
                        }
                        send_rpc(
                            stdin,
                            &json!({
                                "jsonrpc": "2.0", "id": id, "method": "thread/start", "params": params
                            }),
                        )?;
                        self.phase = Phase::AwaitThreadStart;
                    }
                }
                (Phase::AwaitThreadStart, true, None) => {
                    let result = &msg["result"];
                    let Some(tid) = result["thread"]["id"].as_str().filter(|id| !id.is_empty())
                    else {
                        self.close_control("thread_start_failed");
                        continue;
                    };
                    if self.mode != Mode::Offline
                        && self.thread_id.as_deref().is_some_and(|bound| bound != tid)
                    {
                        self.close_control("codex_session_changed");
                        continue;
                    }
                    if let Some(expected) = self.model.as_deref().filter(|m| !m.is_empty()) {
                        if result["model"] != expected {
                            self.close_control("unexpected_model");
                            continue;
                        }
                    } else if let Some(actual) = result["model"].as_str().filter(|m| !m.is_empty())
                    {
                        self.model = Some(actual.to_owned());
                    }
                    let approval = if self.mode == Mode::TrustedNative {
                        "on-request"
                    } else {
                        "untrusted"
                    };
                    if result["sandbox"]["type"] != "readOnly"
                        || result["sandbox"]["networkAccess"] != false
                        || result["approvalPolicy"] != approval
                    {
                        self.close_control("unexpected_thread_permissions");
                        continue;
                    }
                    if self.mode != Mode::Offline
                        && result["reasoningEffort"] != self.reasoning_effort
                    {
                        self.close_control("unexpected_reasoning_effort");
                        continue;
                    }
                    self.thread_id = Some(tid.into());
                    self.request_mcp_inventory(None)?;
                }
                (Phase::AwaitMcpList, true, None) => {
                    if msg.get("error").is_some() {
                        self.close_control("codex_mcp_discovery_rpc_error");
                        continue;
                    }
                    match self.mcp_discovery.page(&msg["result"], &self.ops) {
                        Ok(McpPage::More(cursor)) => self.request_mcp_inventory(Some(&cursor))?,
                        Ok(McpPage::Ready) => {
                            self.phase = Phase::Ready;
                            return Ok(Observation::Ready(
                                self.thread_id.clone().context("missing Codex thread")?,
                            ));
                        }
                        Ok(McpPage::Pending(reason)) => {
                            if self.mcp_discovery.sweeps >= MCP_DISCOVERY_SWEEP_LIMIT {
                                self.close_control(reason);
                            } else {
                                self.phase = Phase::AwaitMcpRetry;
                                self.mcp_discovery.last_pending = Some(reason);
                                self.mcp_discovery.retry_at =
                                    Some(Instant::now() + MCP_DISCOVERY_DELAY);
                            }
                        }
                        Err(reason) => self.close_control(reason),
                    }
                }
                (Phase::RunningTurn, true, None) => {
                    if let Some(turn_id) = msg["result"]["turn"]["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                    {
                        self.active_turn_id = Some(turn_id.into());
                    } else {
                        self.close_control("turn_start_failed");
                    }
                }
                (_, _, Some("mcpServer/elicitation/request")) if raw_id.is_some() => {
                    let server = msg.pointer("/params/serverName").and_then(Value::as_str);
                    let action =
                        if self.mode != Mode::TrustedNative && server == Some(CANARY_SERVER) {
                            "accept"
                        } else {
                            "decline"
                        };
                    if self.mode == Mode::TrustedNative && self.matches_turn(&msg) {
                        self.binding
                            .note_declined_approval(self.thread_id.as_deref())?;
                    }
                    if let Some(stdin) = self.input.as_mut() {
                        send_rpc(stdin, &json!({"id": raw_id, "result": {"action": action}}))?;
                    }
                }
                (
                    _,
                    _,
                    Some(
                        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval",
                    ),
                ) if raw_id.is_some() => {
                    if self.mode == Mode::TrustedNative {
                        if !self.matches_turn(&msg) {
                            self.close_control("native_approval_identity_mismatch");
                            continue;
                        }
                        self.binding
                            .note_declined_approval(self.thread_id.as_deref())?;
                    }
                    if let Some(stdin) = self.input.as_mut() {
                        send_rpc(
                            stdin,
                            &json!({"jsonrpc": "2.0", "id": raw_id, "result": {"decision": "decline"}}),
                        )?;
                    }
                }
                (_, _, Some(_)) if raw_id.is_some() => {
                    self.close_control("unexpected_server_request");
                }
                (_, _, Some("item/started" | "item/completed"))
                    if matches!(
                        msg.pointer("/params/item/type").and_then(Value::as_str),
                        Some("collabAgentToolCall" | "fileChange")
                    ) || (self.mode != Mode::TrustedNative
                        && msg.pointer("/params/item/type")
                            == Some(&json!("commandExecution"))) =>
                {
                    self.close_control("unexpected_native_tool_activity");
                }
                (Phase::RunningTurn, _, Some("item/started" | "item/completed"))
                    if self.mode == Mode::TrustedNative
                        && msg.pointer("/params/item/type") == Some(&json!("mcpToolCall"))
                        && (msg.pointer("/params/item/server").and_then(Value::as_str)
                            != Some(CANARY_SERVER)
                            || !msg["params"]["item"]["environmentId"].is_null()) =>
                {
                    // A native notification can arrive after execution. Stop the run;
                    // this neither authorizes the call nor proves it was prevented.
                    self.prompt_uncertain = true;
                    self.close_control("codex_unexpected_external_mcp_activity");
                }
                (Phase::RunningTurn, _, Some("item/started" | "item/completed"))
                    if self.mode == Mode::TrustedNative
                        && msg.pointer("/params/item/type") == Some(&json!("commandExecution"))
                        && !self.matches_turn(&msg) =>
                {
                    self.close_control("turn_identity_mismatch");
                }
                (Phase::RunningTurn, _, Some("turn/completed")) => {
                    if msg.pointer("/params/threadId").and_then(Value::as_str)
                        != self.thread_id.as_deref()
                        || self.active_turn_id.is_none()
                        || msg.pointer("/params/turn/id").and_then(Value::as_str)
                            != self.active_turn_id.as_deref()
                    {
                        self.close_control("turn_identity_mismatch");
                        continue;
                    }
                    let status = msg.pointer("/params/turn/status").and_then(Value::as_str);
                    if status != Some("completed") {
                        self.close_control("turn_failed");
                        continue;
                    }
                    self.active_turn_id = None;
                    self.phase = Phase::WaitingForWorkers;
                    self.deadline = Instant::now() + self.turn_timeout;
                    self.check_continuation()?;
                }
                (Phase::RunningTurn, _, Some("item/completed")) => {
                    if let Some(aid) = self.attempt_id {
                        let item_type = msg
                            .pointer("/params/item/type")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if matches!(item_type, "mcpToolCall" | "commandExecution") {
                            let tool = msg
                                .pointer("/params/item/tool")
                                .and_then(Value::as_str)
                                .unwrap_or(item_type);
                            let op = match tool {
                                "repo_read" | "candidate_inspect" => {
                                    caor_protocol::observability::ActivityOp::Read
                                }
                                "worktree_write" => {
                                    caor_protocol::observability::ActivityOp::Modify
                                }
                                "git_candidate_commit" => {
                                    caor_protocol::observability::ActivityOp::Commit
                                }
                                _ => caor_protocol::observability::ActivityOp::Test,
                            };
                            let status =
                                if msg.pointer("/params/item/status").and_then(Value::as_str)
                                    == Some("failed")
                                {
                                    caor_protocol::observability::ActivityStatus::Error
                                } else {
                                    caor_protocol::observability::ActivityStatus::Ok
                                };
                            let _ = self.engine.record_activity(
                                &caor_engine::activity::RecordActivityInput {
                                    attempt_id: aid,
                                    provider_run_id: None,
                                    session_id: self.thread_id.as_deref(),
                                    source: caor_protocol::observability::ActivitySource::ProviderNative,
                                    tier: caor_protocol::observability::ActivityTier::Observed,
                                    op,
                                    file_path: ".",
                                    tool_name: Some(tool),
                                    tool_status: status,
                                    ts_ms: None,
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        if self.phase == Phase::AwaitMcpRetry
            && self
                .mcp_discovery
                .retry_at
                .is_some_and(|at| Instant::now() >= at)
        {
            self.request_mcp_inventory(None)?;
        } else if self.phase == Phase::WaitingForWorkers {
            self.check_continuation()?;
        }

        Ok(Observation::Pending)
    }
}

impl Invocation {
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub fn bound_scope(&self, db: &rusqlite::Connection) -> Result<bool> {
        self.binding.current(db, self.thread_id.as_deref())
    }

    fn matches_turn(&self, msg: &Value) -> bool {
        self.phase == Phase::RunningTurn
            && self.active_turn_id.is_some()
            && msg.pointer("/params/threadId").and_then(Value::as_str) == self.thread_id.as_deref()
            && msg.pointer("/params/turnId").and_then(Value::as_str)
                == self.active_turn_id.as_deref()
    }

    fn request_policy(&mut self, method: &str, params: Value, phase: Phase) -> Result<()> {
        let stdin = self.input.as_mut().context("Codex control pipe closed")?;
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        send_rpc(
            stdin,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )?;
        self.phase = phase;
        Ok(())
    }

    fn request_mcp_inventory(&mut self, cursor: Option<&str>) -> Result<()> {
        if cursor.is_none() {
            self.mcp_discovery.sweeps += 1;
            self.mcp_discovery.cursors.clear();
            self.mcp_discovery.server = None;
        }
        self.request_policy(
            "mcpServerStatus/list",
            json!({"threadId": self.thread_id, "serverName": CANARY_SERVER,
                   "detail": "toolsAndAuthOnly", "cursor": cursor, "limit": 16}),
            Phase::AwaitMcpList,
        )
    }
}

#[derive(Default)]
struct McpDiscovery {
    server: Option<Result<McpPage, &'static str>>,
    cursors: HashSet<String>,
    sweeps: usize,
    retry_at: Option<Instant>,
    last_pending: Option<&'static str>,
}

enum McpPage {
    More(String),
    Pending(&'static str),
    Ready,
}

impl McpDiscovery {
    fn page(&mut self, result: &Value, ops: &str) -> Result<McpPage, &'static str> {
        let servers = result["data"].as_array().ok_or("codex_mcp_invalid_page")?;
        for server in servers {
            let name = server["name"].as_str().ok_or("codex_mcp_invalid_page")?;
            if name != CANARY_SERVER {
                // Other native servers are neither engine capabilities nor approved here.
                continue;
            }
            if self.server.is_some() || !server["environmentId"].is_null() {
                return Err("codex_mcp_ambiguous_engine_server");
            }
            self.server = Some(engine_mcp_inventory(server, ops));
        }
        if !result["nextCursor"].is_null() {
            let cursor = result["nextCursor"]
                .as_str()
                .filter(|cursor| !cursor.is_empty() && cursor.len() <= 2048)
                .ok_or("codex_mcp_invalid_cursor")?;
            if self.cursors.len() + 1 >= MCP_DISCOVERY_PAGE_LIMIT
                || !self.cursors.insert(cursor.to_owned())
            {
                return Err("codex_mcp_pagination_limit");
            }
            return Ok(McpPage::More(cursor.to_owned()));
        }
        self.server
            .take()
            .unwrap_or(Err("codex_mcp_engine_server_missing"))
    }
}

fn engine_mcp_inventory(server: &Value, ops: &str) -> Result<McpPage, &'static str> {
    match server["runtimeStatus"].as_str() {
        Some("connected") => {}
        Some("starting" | "notStarted") => {
            return Ok(McpPage::Pending("codex_mcp_startup_timeout"));
        }
        None if server["runtimeStatus"].is_null() => {
            return Ok(McpPage::Pending("codex_mcp_runtime_unavailable"));
        }
        Some("authenticationRequired") => return Err("codex_mcp_auth_required"),
        Some("failed") => return Err("codex_mcp_server_failed"),
        Some("disabled") => return Err("codex_mcp_server_disabled"),
        Some("cancelled") => return Err("codex_mcp_server_cancelled"),
        _ => return Err("codex_mcp_invalid_runtime_status"),
    }
    if !server["toolsError"].is_null() {
        return Err("codex_mcp_catalog_error");
    }
    let tools = server["tools"]
        .as_object()
        .ok_or("codex_mcp_invalid_catalog")?;
    let expected = ops.split(',');
    for op in expected.clone() {
        let name = op.replace('.', "_");
        let tool = tools.get(&name).ok_or("codex_mcp_required_tools_missing")?;
        if tool["name"].as_str() != Some(name.as_str()) {
            return Err("codex_mcp_tool_name_mismatch");
        }
    }
    if tools.len() != expected.count() {
        // The engine owns this server's role-specific catalog.
        return Err("codex_mcp_unexpected_engine_tools");
    }
    Ok(McpPage::Ready)
}
