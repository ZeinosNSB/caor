use std::collections::{HashMap, HashSet};
use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::Observation;
use super::binding::{SessionBinding, Submission, nonblocking, send_rpc};
use super::mcp::worker_ops;
use super::worker_broker::WorkerBroker;
use crate::provider_runs::Run;
use caor_engine::engine::{Engine, FakeProvider};
use caor_runtime::managed::{AfterProviderSpawn, OutputProcess};
use caor_runtime::process::{
    DEFAULT_SANDBOX_PATH, ENV_AGENT_SOCK, ENV_GRANT_FILE, LaunchBuilder, probe_version,
    resolve_executable,
};

const AGY_SERVER: &str = "orchestration_engine";
const AGY_DIRECT_PREFIX: &str = "mcp_orchestration_engine_";
const ACP_VERSION: u64 = 1;
const MAX_PERMISSION_REQUESTS: usize = 128;
const MAX_TOOL_CALLS_PER_PROMPT: usize = 128;
const SUPERVISOR_OPS: &str = "objective.get,role.discover,supervisor.briefing,intervention.ask,task.create,task.fan_out,task.depend,task.revise,task.assign,task.follow_up,group.status,race.create,race.status,race.resolve,inbox.list,result.get,delegation.get,git.delivery_status,objective.propose_completion";

pub use caor_engine::runtime_specs::RuntimeAntigravitySpec;

#[derive(Clone)]
pub struct Config {
    pub spec: RuntimeAntigravitySpec,
    self_bin: PathBuf,
    executable: PathBuf,
}

impl Config {
    pub fn from_runtime(spec: RuntimeAntigravitySpec) -> Result<Self> {
        ensure!(
            matches!(
                spec.mode.as_str(),
                "offline_acp" | "managed_native_readonly"
            ),
            "antigravity.mode must be 'offline_acp' or 'managed_native_readonly'"
        );
        ensure!(
            (5..=600).contains(&spec.turn_timeout_secs),
            "antigravity.turn_timeout_secs must be 5..=600"
        );
        ensure!(
            (1..=16).contains(&spec.max_turns),
            "antigravity.max_turns must be 1..=16"
        );
        if spec.mode == "managed_native_readonly" {
            ensure!(
                spec.allow_reduced_trust_agy,
                "antigravity.mode='managed_native_readonly' requires explicit allow_reduced_trust_agy=true"
            );
            let token = spec.auth_token_path.as_ref().context(
                "antigravity.auth_token_path is required in managed_native_readonly mode",
            )?;
            ensure!(
                token.is_file(),
                "antigravity.auth_token_path must be a regular file"
            );
        }
        let self_bin = match &spec.self_bin {
            Some(p) => p.canonicalize().context("canonicalize agy self_bin")?,
            None => std::env::current_exe().context("locate current caor binary")?,
        };
        ensure!(self_bin.is_file(), "self_bin must be a file");
        let executable = resolve_executable(spec.executable.as_deref(), "agy")?;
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
        ensure!(
            fs::symlink_metadata(agent_socket).is_ok_and(|m| m.file_type().is_socket()),
            "agent socket is required for Antigravity scoped MCP bridge"
        );
        let cli_version = probe_version(&self.executable, "agy");
        let root = tempfile::Builder::new()
            .prefix("agy-caor-")
            .tempdir_in(state)?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        let home = root.path().join("home");
        let cfg_dir = home.join(".gemini/config");
        let cli_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&cfg_dir)?;
        fs::create_dir_all(&cli_dir)?;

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
                    .context("canonicalize AGY attempt worktree")?;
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
                        .context("canonicalize AGY attempt worktree")?;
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
        // Advertise scoped schemas directly. The vendor's lazy path normally
        // needs a native file read to discover each schema, which we don't grant.
        let eager_tools = super::mcp::scoped_tool_names(&ops)
            .map(|name| (name.to_owned(), json!({"eager": true})))
            .collect::<serde_json::Map<String, Value>>();
        let grant_file = root.path().join("grant");
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&grant_file)?
                .write_all(run.token.as_bytes())?;
        }
        let mut builder = if self.spec.mode == "managed_native_readonly" {
            LaunchBuilder::online(&[])
        } else {
            LaunchBuilder::offline()
        };

        let bridge = builder.agent_bridge(&self.self_bin, &mcp_sock_path, &grant_file);
        fs::write(
            cfg_dir.join("mcp_config.json"),
            serde_json::to_vec(&json!({
                "mcpServers": {
                    AGY_SERVER: {
                        "command": bridge.binary,
                        "args": ["mcp-scoped", ops],
                        "tools": eager_tools,
                        "env": {
                            ENV_AGENT_SOCK: bridge.socket,
                            ENV_GRANT_FILE: bridge.grant_file,
                        }
                    }
                }
            }))?,
        )?;

        builder
            .bind_home(&home)
            .env("PATH", DEFAULT_SANDBOX_PATH)
            .chdir("/tmp");
        if let Some(ref token_path) = self.spec.auth_token_path
            && token_path.is_file()
        {
            builder.ro_bind(
                token_path,
                "/home/probe/.gemini/antigravity-cli/antigravity-oauth-token",
            );
        }
        if let Some(ref id_path) = self.spec.installation_id_path
            && id_path.is_file()
        {
            builder.ro_bind(
                id_path,
                "/home/probe/.gemini/antigravity-cli/installation_id",
            );
        }

        let exe_in_sandbox = builder.executable(&self.executable, "agy");
        let mut cmd = builder.into_command(&exe_in_sandbox);
        cmd.args([
            "acp",
            "--stdio",
            "--sandbox",
            "--disable-telemetry",
            "--include-default-customizations=false",
        ]);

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
                    "protocolVersion": ACP_VERSION,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "caor", "version": env!("CARGO_PKG_VERSION")}
                }
            }),
        )
        .context(AfterProviderSpawn)?;

        Ok(Invocation {
            cli_version,
            process,
            input: Some(input),
            _worker_broker: broker_guard,
            _root: root,
            engine,
            binding,
            turn_timeout: Duration::from_secs(self.spec.turn_timeout_secs),
            max_turns: self.spec.max_turns,
            grant_id: run.grant_id,
            run_id: run.id,
            attempt_id: run.attempt_id,
            composed_prompt,
            is_writable_worktree,
            ops,
            session_id: None,
            phase: Phase::AwaitInit,
            next_rpc_id: 3,
            active_prompt_id: None,
            permission_ids: HashSet::new(),
            tool_calls: HashMap::new(),
            retired_tool_calls: HashSet::new(),
            turns_sent: 0,
            prompt_uncertain: false,
            stop_reason: None,
            deadline: Instant::now() + Duration::from_secs(20),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    AwaitInit,
    AwaitSessionNew,
    AwaitBinding,
    Ready,
}

impl super::ProviderInvocation for Invocation {
    fn provider_id(&self) -> caor_engine::protocol::ProviderId {
        caor_engine::protocol::ProviderId::Antigravity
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
    _worker_broker: Option<WorkerBroker>,
    _root: TempDir,
    engine: Engine,
    binding: SessionBinding,
    turn_timeout: Duration,
    max_turns: u32,
    pub grant_id: i64,
    run_id: i64,
    pub attempt_id: Option<i64>,
    composed_prompt: Option<String>,
    is_writable_worktree: bool,
    ops: String,
    session_id: Option<String>,
    phase: Phase,
    next_rpc_id: u64,
    active_prompt_id: Option<u64>,
    permission_ids: HashSet<String>,
    tool_calls: HashMap<String, AcpToolCall>,
    retired_tool_calls: HashSet<String>,
    turns_sent: u32,
    prompt_uncertain: bool,
    stop_reason: Option<&'static str>,
    deadline: Instant,
}

impl Invocation {
    pub fn close_control(&mut self, reason: &'static str) {
        if self.stop_reason.is_none() {
            self.stop_reason = Some(reason);
            self.deadline = self.deadline.min(Instant::now() + Duration::from_secs(2));
        }
        self.input.take();
    }

    pub fn start_turn(&mut self) -> Result<()> {
        ensure!(
            self.phase == Phase::AwaitBinding,
            "ACP session has not negotiated"
        );
        self.phase = Phase::Ready;
        let prompt = if let Some(composed) = self.composed_prompt.clone() {
            composed
        } else if let Some(aid) = self.attempt_id {
            if self.is_writable_worktree {
                format!(
                    "You are a scoped coding Worker for attempt {aid}. Use inbox_list, assignment_get and message_ack. Read and edit only your assigned scope with MCP. Commit with git_candidate_commit and submit the final report with report_submit. Independent verification is performed by the engine."
                )
            } else {
                format!(
                    "You are a read-only Worker for attempt {aid}. Use inbox_list, assignment_get, and message_ack, then use report_submit(kind='final'). Do not run shell commands or modify files."
                )
            }
        } else {
            "Call supervisor_briefing to inspect the open objective, existing tasks, reports, and any Operator feedback. Address feedback before proposing completion again. For new work, use objective_get and role_discover, then decompose it with the scoped orchestration tools. Do not run shell commands.".into()
        };
        self.send_scoped_prompt(&prompt)
    }

    fn send_scoped_prompt(&mut self, prompt: &str) -> Result<()> {
        self.send_prompt(&format!(
            "Use only the directly advertised {AGY_DIRECT_PREFIX}* tools. Do not read tool schema files or invoke native shell or filesystem tools. {prompt}"
        ))
    }

    pub fn bound_scope(&self, db: &Connection) -> Result<bool> {
        self.binding.current(db, self.session_id.as_deref())
    }

    fn send_prompt(&mut self, text: &str) -> Result<()> {
        ensure!(
            self.phase == Phase::Ready
                && self.stop_reason.is_none()
                && self.input.is_some()
                && self.active_prompt_id.is_none()
                && self.turns_sent < self.max_turns,
            "ACP prompt not ready"
        );
        let rpc_id = self.next_rpc_id;
        let frame = json!({
            "jsonrpc": "2.0", "id": rpc_id, "method": "session/prompt",
            "params": {
                "sessionId": self.session_id,
                "prompt": [{"type": "text", "text": text}],
            },
        });
        let stdin = self.input.as_mut().context("ACP control pipe is closed")?;
        match self
            .binding
            .submit(self.session_id.as_deref(), stdin, &frame, acp_failpoint)?
        {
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
        self.retired_tool_calls
            .extend(self.tool_calls.drain().map(|(id, _)| id));
        self.active_prompt_id = Some(rpc_id);
        self.deadline = Instant::now() + self.turn_timeout;
        Ok(())
    }

    fn permission(&mut self, id: &Value, params: &Value) -> Result<()> {
        let same_session = self.session_matches(params);
        let valid_id = id.is_i64() || id.as_str().is_some_and(valid_identity);
        let fresh = valid_id
            && self.permission_ids.len() < MAX_PERMISSION_REQUESTS
            && self.permission_ids.insert(id.to_string());
        let option = allow_once_option(&params["options"]);
        let tool = &params["toolCall"];
        let eligible = if !same_session {
            Err("acp_cross_session_permission")
        } else if !fresh {
            Err("acp_duplicate_or_invalid_permission")
        } else {
            self.correlate_tool(tool, false).and_then(|call| {
                if call.allowed_once {
                    Err("acp_tool_permission_already_selected")
                } else if !call.scoped() {
                    Err("acp_tool_identity_incomplete")
                } else {
                    option.ok_or("acp_invalid_permission_options")
                }
            })
        };
        let mut db = self.engine.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let selected = match eligible {
            Ok(option) if self.bound_scope(&tx)? => Ok(option),
            Ok(_) => Err("acp_permission_scope_lost"),
            Err(reason) => Err(reason),
        };
        let outcome = match selected {
            Ok(option) => json!({"outcome": "selected", "optionId": option}),
            Err(reason) => {
                caor_engine::engine::event(&tx, reason, self.run_id)?;
                json!({"outcome": "cancelled"})
            }
        };
        if let Some(stdin) = self.input.as_mut() {
            send_rpc(
                stdin,
                &json!({
                    "jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}
                }),
            )?;
        }
        tx.commit()?;
        if selected.is_ok()
            && let Some(call) = tool["toolCallId"]
                .as_str()
                .and_then(|id| self.tool_calls.get_mut(id))
        {
            call.allowed_once = true;
        }
        if (!same_session || !fresh)
            && let Err(reason) = selected
        {
            self.stop_for_tool(reason);
        }
        Ok(())
    }

    fn session_matches(&self, params: &Value) -> bool {
        self.session_id
            .as_deref()
            .is_some_and(|id| params["sessionId"] == id)
    }

    fn correlate_tool(
        &mut self,
        update: &Value,
        incremental: bool,
    ) -> Result<&mut AcpToolCall, &'static str> {
        if self.phase != Phase::Ready || self.active_prompt_id.is_none() {
            return Err("acp_tool_outside_prompt");
        }
        let id = update["toolCallId"]
            .as_str()
            .filter(|id| valid_identity(id))
            .ok_or("acp_malformed_tool_update")?;
        if self.retired_tool_calls.contains(id) {
            return Err("acp_stale_tool_call");
        }
        let present = self.tool_calls.get(id);
        let mut call = present.cloned().unwrap_or_default();
        call.merge(update, &self.ops)?;
        if present.is_none() {
            // A peer can send permission first or omit the recommended announcement.
            // An update with neither a known ID nor a complete identity establishes nothing.
            if incremental && !call.scoped() {
                return Err("acp_unknown_tool_call");
            }
            if self.tool_calls.len() >= MAX_TOOL_CALLS_PER_PROMPT {
                return Err("acp_tool_call_limit");
            }
        }
        Ok(self
            .tool_calls
            .entry(id.to_owned())
            .insert_entry(call)
            .into_mut())
    }

    fn stop_for_tool(&mut self, reason: &'static str) {
        self.prompt_uncertain |= self.active_prompt_id.is_some();
        self.close_control(reason);
    }

    fn observe_update(&mut self, update: &Value) {
        let Some(kind) = update["sessionUpdate"].as_str() else {
            self.stop_for_tool("acp_malformed_session_update");
            return;
        };
        if matches!(kind, "tool_call" | "tool_call_update") {
            let tool_name = match self.correlate_tool(update, kind == "tool_call_update") {
                Err(reason) => {
                    self.stop_for_tool(reason);
                    return;
                }
                Ok(call) => call.tool.clone(),
            };
            if let Some(aid) = self.attempt_id
                && let Some(status_str) = update["status"].as_str()
                && matches!(status_str, "completed" | "failed")
            {
                let tool_name = tool_name.as_deref().unwrap_or("mcp_tool");
                let op = match tool_name {
                    "repo_read" | "candidate_inspect" => {
                        caor_protocol::observability::ActivityOp::Read
                    }
                    "worktree_write" => caor_protocol::observability::ActivityOp::Modify,
                    "git_candidate_commit" => caor_protocol::observability::ActivityOp::Commit,
                    _ => caor_protocol::observability::ActivityOp::Test,
                };
                let tool_status = if status_str == "failed" {
                    caor_protocol::observability::ActivityStatus::Error
                } else {
                    caor_protocol::observability::ActivityStatus::Ok
                };
                let _ = self
                    .engine
                    .record_activity(&caor_engine::activity::RecordActivityInput {
                        attempt_id: aid,
                        provider_run_id: Some(self.run_id),
                        session_id: self.session_id.as_deref(),
                        source: caor_protocol::observability::ActivitySource::ProviderNative,
                        tier: caor_protocol::observability::ActivityTier::Observed,
                        op,
                        file_path: ".",
                        tool_name: Some(tool_name),
                        tool_status,
                        ts_ms: None,
                    });
            }
        }
    }

    fn is_goal_complete(&self) -> Result<bool> {
        let conn = self.engine.connect();
        if let Some(aid) = self.attempt_id {
            let Ok(conn) = conn else {
                return Ok(false);
            };
            Ok(conn
                .query_row(
                    "SELECT state='reported' FROM attempt WHERE id=?1",
                    [aid],
                    |r| r.get(0),
                )
                .unwrap_or(false))
        } else {
            let db = conn?;
            caor_engine::operator_lifecycle::proposal_blocks_supervisor(&db)
        }
    }

    pub fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        if stop_requested {
            self.close_control("operator_stop");
        }
        if let Some(status) = self.process.try_wait()? {
            return Ok(Observation::Finished {
                state: if status.success()
                    && !self.prompt_uncertain
                    && (self.active_prompt_id.is_none() || self.stop_reason.is_some())
                {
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
        if Instant::now() >= self.deadline {
            if self.stop_reason.is_none() {
                self.close_control("deadline_exceeded");
                self.deadline = Instant::now() + Duration::from_secs(2);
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

        let mut announce_ready = false;
        let mut continuation = false;
        for _ in 0..caor_runtime::managed::OUTPUT_QUEUE {
            if self.stop_reason.is_some() {
                break;
            }
            let Ok(line) = self.process.messages.try_recv() else {
                break;
            };
            let Ok(msg) = decode_rpc(&line) else {
                self.close_control("acp_invalid_frame");
                break;
            };
            if let Some(method) = msg["method"].as_str() {
                if msg.get("result").is_some() || msg.get("error").is_some() {
                    self.close_control("acp_invalid_frame");
                    break;
                }
                match (method, msg.get("id")) {
                    ("session/request_permission", Some(id)) => {
                        self.permission(id, &msg["params"])?
                    }
                    ("session/update", None) if self.session_matches(&msg["params"]) => {
                        self.observe_update(&msg["params"]["update"]);
                    }
                    ("session/update" | "session/completed", None)
                        if self.session_id.is_some() && !self.session_matches(&msg["params"]) =>
                    {
                        self.stop_for_tool("acp_cross_session_event");
                    }
                    ("session/completed", None) if self.session_matches(&msg["params"]) => {}
                    (_, Some(id)) => {
                        if let Some(stdin) = self.input.as_mut() {
                            send_rpc(
                                stdin,
                                &json!({"jsonrpc": "2.0", "id": id,
                                "error": {"code": -32601, "message": "operation unavailable"}}),
                            )?;
                        }
                        self.stop_for_tool("acp_unsupported_operation");
                    }
                    _ => self.close_control("acp_unexpected_notification"),
                }
                continue;
            }
            let expected_id = match self.phase {
                Phase::AwaitInit => Some(1),
                Phase::AwaitSessionNew => Some(2),
                Phase::AwaitBinding => None,
                Phase::Ready => self.active_prompt_id,
            };
            if expected_id.is_none()
                || msg["id"].as_u64() != expected_id
                || msg.get("method").is_some()
                || (msg.get("result").is_some() == msg.get("error").is_some())
            {
                self.close_control("acp_uncorrelated_response");
                break;
            }
            let result = &msg["result"];
            match self.phase {
                Phase::AwaitInit => {
                    if result["protocolVersion"].as_u64() != Some(ACP_VERSION)
                        || !result
                            .pointer("/agentCapabilities/promptCapabilities")
                            .is_some_and(Value::is_object)
                    {
                        self.close_control("acp_incompatible_initialize");
                        continue;
                    }
                    if let Some(stdin) = self.input.as_mut() {
                        send_rpc(
                            stdin,
                            &json!({
                                "jsonrpc": "2.0", "id": 2, "method": "session/new",
                                "params": {"cwd": "/tmp", "mcpServers": []}
                            }),
                        )?;
                        self.phase = Phase::AwaitSessionNew;
                    }
                }
                Phase::AwaitSessionNew => {
                    if let Some(err) = msg.get("error") {
                        let reason = if err["code"].as_i64() == Some(-32000) {
                            "auth_required"
                        } else {
                            "session_new_failed"
                        };
                        self.close_control(reason);
                        continue;
                    }
                    let Some(session_id) =
                        result["sessionId"].as_str().filter(|id| valid_identity(id))
                    else {
                        self.close_control("acp_invalid_session_id");
                        continue;
                    };
                    self.session_id = Some(session_id.to_owned());
                    self.phase = Phase::AwaitBinding;
                    announce_ready = true;
                }
                Phase::Ready => {
                    self.active_prompt_id = None;
                    if !matches!(
                        result["stopReason"].as_str(),
                        Some("end_turn" | "max_tokens" | "max_turn_requests")
                    ) {
                        self.close_control("prompt_failed");
                    } else {
                        match self.is_goal_complete() {
                            Ok(true) => self.close_control("exited"),
                            Ok(false) if self.turns_sent < self.max_turns => continuation = true,
                            Ok(false) => self.close_control("max_turns_reached"),
                            Err(_) => {
                                let reason = "acp_supervisor_proposal_state_unavailable";
                                tracing::warn!(run_id = self.run_id, reason, "provider run event");
                                self.close_control(reason);
                            }
                        }
                    }
                }
                Phase::AwaitBinding => {
                    unreachable!("a session awaiting binding has no outstanding response")
                }
            }
        }
        if self.stop_reason.is_none() {
            if announce_ready {
                return Ok(Observation::Ready(
                    self.session_id.clone().context("ACP session missing")?,
                ));
            }
            if continuation {
                let prompt = if self.attempt_id.is_some() {
                    "Continue the assigned workflow within your current scope and submit a final report via report_submit."
                } else {
                    "Use supervisor_briefing to review available Worker reports and Operator feedback. Use objective_propose_completion when the objective is complete."
                };
                self.send_scoped_prompt(prompt)?;
            }
        }
        Ok(Observation::Pending)
    }
}

// Retain only the identity needed for authorization, never raw input or output.
#[derive(Clone, Default)]
struct AcpToolCall {
    program: Option<String>,
    server: Option<String>,
    tool: Option<String>,
    allowed_once: bool,
}

impl AcpToolCall {
    fn merge(&mut self, update: &Value, ops: &str) -> Result<(), &'static str> {
        merge_tool_identity(
            &mut self.program,
            &update["name"],
            "acp_malformed_tool_program",
            "acp_conflicting_tool_program",
        )?;
        if let Some(program) = self
            .program
            .as_deref()
            .filter(|name| *name != "call_mcp_tool")
        {
            let tool = program
                .strip_prefix(AGY_DIRECT_PREFIX)
                .ok_or_else(|| match program {
                    "read_file" => "acp_native_read_file_unavailable",
                    name if name.starts_with("mcp_") => "acp_unscoped_mcp_server",
                    _ => "acp_unsupported_tool_program",
                })?;
            if !super::mcp::scoped_tool_registered(ops, tool) {
                return Err("acp_unscoped_mcp_tool");
            }
            if self
                .server
                .as_deref()
                .is_some_and(|server| server != AGY_SERVER)
            {
                return Err("acp_conflicting_tool_server_selector");
            }
            if self.tool.as_deref().is_some_and(|prior| prior != tool) {
                return Err("acp_conflicting_tool_name_selector");
            }
            self.server.get_or_insert_with(|| AGY_SERVER.to_owned());
            self.tool.get_or_insert_with(|| tool.to_owned());
            // A direct name carries the target. Its inputs are entirely MCP
            // payload and cannot redirect it to a different server or tool.
            return Ok(());
        }
        // Pinned AGY mirrors the dispatcher input into the legacy ACP args
        // extension and standard rawInput. Compare only its top-level selectors;
        // Arguments belongs to the target tool and has no routing authority.
        for (input, invalid_container) in [
            (&update["args"], "acp_malformed_tool_args"),
            (&update["rawInput"], "acp_malformed_tool_raw_input"),
        ] {
            if input.is_null() {
                continue;
            }
            let fields = input.as_object().ok_or(invalid_container)?;
            if let Some(server) = fields.get("ServerName") {
                merge_tool_identity(
                    &mut self.server,
                    server,
                    "acp_malformed_tool_server_selector",
                    "acp_conflicting_tool_server_selector",
                )?;
            }
            if let Some(tool) = fields.get("ToolName") {
                merge_tool_identity(
                    &mut self.tool,
                    tool,
                    "acp_malformed_tool_name_selector",
                    "acp_conflicting_tool_name_selector",
                )?;
            }
        }
        if self
            .server
            .as_deref()
            .is_some_and(|server| server != AGY_SERVER)
        {
            return Err("acp_unscoped_mcp_server");
        }
        if self
            .tool
            .as_deref()
            .is_some_and(|tool| !super::mcp::scoped_tool_registered(ops, tool))
        {
            return Err("acp_unscoped_mcp_tool");
        }
        Ok(())
    }

    fn scoped(&self) -> bool {
        self.program.is_some() && self.server.is_some() && self.tool.is_some()
    }
}

fn merge_tool_identity(
    field: &mut Option<String>,
    observed: &Value,
    malformed: &'static str,
    conflict: &'static str,
) -> Result<(), &'static str> {
    if observed.is_null() {
        return Ok(());
    }
    let value = observed
        .as_str()
        .filter(|value| valid_identity(value))
        .ok_or(malformed)?;
    match field.as_deref() {
        Some(prior) if prior != value => Err(conflict),
        Some(_) => Ok(()),
        None => {
            *field = Some(value.to_owned());
            Ok(())
        }
    }
}

fn valid_identity(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_:.".contains(&byte))
}

fn allow_once_option(options: &Value) -> Option<&str> {
    let options = options.as_array()?;
    let mut seen = HashSet::new();
    let mut allow = None;
    for option in options {
        let id = option["optionId"]
            .as_str()
            .filter(|id| valid_identity(id))?;
        if !seen.insert(id) {
            return None;
        }
        if option["kind"] == "allow_once" && allow.replace(id).is_some() {
            return None;
        }
    }
    allow
}

fn acp_failpoint(point: &str) -> bool {
    cfg!(debug_assertions) && std::env::var("CAOR_TEST_ACP_FAILURE").as_deref() == Ok(point)
}

fn decode_rpc(line: &[u8]) -> Result<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    let message = UniqueJson::deserialize(&mut deserializer)?.0;
    deserializer.end()?;
    ensure!(
        message["jsonrpc"] == "2.0" && message.is_object(),
        "invalid ACP envelope"
    );
    Ok(message)
}

// serde_json::Value defaults to last-key-wins. Identity and permission
// objects must have exactly one interpretation throughout the boundary.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = UniqueJson;
            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a JSON value with unique object keys")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut object = serde_json::Map::new();
                while let Some((key, UniqueJson(value))) = map.next_entry::<String, UniqueJson>()? {
                    if object.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate ACP object key"));
                    }
                }
                Ok(UniqueJson(Value::Object(object)))
            }
            fn visit_seq<S: serde::de::SeqAccess<'de>>(
                self,
                mut seq: S,
            ) -> std::result::Result<Self::Value, S::Error> {
                let mut values = Vec::new();
                while let Some(UniqueJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueJson(Value::Array(values)))
            }
            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::from(value)))
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                value: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::from(value)))
            }
            fn visit_i64<E: serde::de::Error>(
                self,
                value: i64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::from(value)))
            }
            fn visit_u64<E: serde::de::Error>(
                self,
                value: u64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::from(value)))
            }
            fn visit_f64<E: serde::de::Error>(
                self,
                value: f64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::from(value)))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::Null))
            }
        }
        input.deserialize_any(Visitor)
    }
}
