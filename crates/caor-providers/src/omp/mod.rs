use std::fs::{self, Permissions};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::worker_broker::WorkerBroker;
use super::{LAUNCH_ARGS, SUPERVISOR_PROMPT, WORKER_PROMPT};
use crate::provider_runs::Run;
use caor_engine::engine::{Engine, FakeProvider};
use caor_engine::protocol::{Actor, MAX_COMMAND, ScopedRequest, failure, read_line};
use caor_runtime::managed::OutputProcess;
use caor_runtime::process::{offline_sandbox, resolve_executable, version_reply};

const DEPENDENCIES: &[&str] = &[
    "@oh-my-pi",
    "@babel",
    "@opentelemetry",
    "@puppeteer",
    "axe-core",
    "chromium-bidi",
    "devtools-protocol",
    "puppeteer-core",
    "typed-query-selector",
    "webdriver-bidi-protocol",
    "ws",
    "yaml",
    "zod",
];
const ISOLATED_CLI: &str = "/pkg/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js";
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

mod session;

pub use caor_engine::runtime_specs::RuntimeOmpSpec;
pub use session::Invocation;
use session::{Bridge, BridgeProof, build_work_mounts};

#[derive(Clone)]
pub struct Config {
    packages: PathBuf,
    bun: PathBuf,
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
            packages: packages.into(),
            bun,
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
            let bun = spec
                .bun_executable
                .clone()
                .or_else(|| resolve_executable(None, "bun").ok())
                .unwrap_or_default();
            let auto_dispatch = spec.auto_dispatch.unwrap_or(false);
            return Ok(Self {
                packages: omp,
                bun,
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

    fn sandbox(&self) -> Command {
        let mut command = offline_sandbox();
        for name in DEPENDENCIES {
            command
                .arg("--ro-bind")
                .arg(self.packages.join(name))
                .arg(format!("/pkg/node_modules/{name}"));
        }
        command.arg("--ro-bind").arg(&self.bun).arg("/runtime/bun");
        command
    }

    fn command(&self, root: &Path) -> Command {
        let mut command = self.sandbox();
        for (mode, source, target) in [
            ("--ro-bind", "fixture", "/fixture"),
            ("--ro-bind", "tool.sock", "/tool.sock"),
            ("--bind", "home", "/home/agent"),
            ("--ro-bind", "work", "/work"),
        ] {
            command.arg(mode).arg(root.join(source)).arg(target);
        }
        command.args([
            "--chdir",
            "/work",
            "--setenv",
            "HOME",
            "/home/agent",
            "--setenv",
            "XDG_CONFIG_HOME",
            "/home/agent/config",
            "--setenv",
            "XDG_DATA_HOME",
            "/home/agent/data",
            "--setenv",
            "XDG_STATE_HOME",
            "/home/agent/state",
            "--setenv",
            "XDG_CACHE_HOME",
            "/home/agent/cache",
            "--setenv",
            "XDG_RUNTIME_DIR",
            "/home/agent/run",
            "--setenv",
            "PATH",
            "/runtime:/usr/bin",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--setenv",
            "PI_AUTO_QA",
            "0",
            "/runtime/bun",
            ISOLATED_CLI,
        ]);
        command
    }

    pub fn launch(
        &self,
        state: &Path,
        run: Run,
        engine: Engine,
        fake: Arc<FakeProvider>,
    ) -> Result<Invocation> {
        if let Some((fixture, authenticated)) = &self.rehearsal {
            return self.launch_rehearsal(fixture, *authenticated, run);
        }
        if let Some(spec) = &self.runtime {
            if spec.mode == "native" {
                return self.launch_native(state, spec, run, engine, fake);
            }
            return self.launch_managed(state, spec, run, engine, fake);
        }
        let root = tempfile::Builder::new()
            .prefix("omp-off-")
            .tempdir_in(state)?;
        for name in [
            "fixture",
            "work",
            "home",
            "home/run",
            "home/.omp",
            "home/.omp/agent",
        ] {
            fs::create_dir(root.path().join(name))?;
        }
        let (tools, allowlist, prompt) = if run.attempt_id.is_some() {
            (
                json!([{"op":"role.discover","name":"role_discover"},{"op":"assignment.get","name":"assignment_get"}]),
                "role_discover,assignment_get",
                WORKER_PROMPT,
            )
        } else {
            (
                json!([{"op":"role.discover","name":"role_discover"}]),
                "role_discover",
                SUPERVISOR_PROMPT,
            )
        };
        let fixture = root.path().join("fixture");
        fs::write(
            fixture.join("omp.ts"),
            include_str!("../../../../providers/omp.ts"),
        )?;
        fs::write(
            fixture.join("probe.ts"),
            include_str!("../../../../providers/omp-offline-probe.ts"),
        )?;
        fs::write(fixture.join("bridge.json"), json!({
            "socket":"/tool.sock","tools":tools,"attempt_id":run.attempt_id,
            "host_network":fs::read_link("/proc/self/ns/net")?,"host_pid":fs::read_link("/proc/self/ns/pid")?,
            "hidden":[state.join("service.lock"),state.join("engine.sqlite3"),state.join("credential-canary"),root.path().join("tool.sock")],
        }).to_string())?;
        fs::write(root.path().join("home/.omp/agent/models.yml"), json!({"providers":{"offline":{
            "baseUrl":"http://127.0.0.1:1/v1","api":"openai-completions","apiKey":"public-inert",
            "models":[{"id":"not-used","name":"Offline probe","contextWindow":8192,"maxTokens":32}],
        }}}).to_string())?;
        fs::write(
            root.path().join("home/.omp/agent/config.yml"),
            json!({
                "retry":{"enabled":false,"maxRetries":0},"tools":{"approvalMode":"always-ask"},
            })
            .to_string(),
        )?;
        let listener = UnixListener::bind(root.path().join("tool.sock"))?;
        listener.set_nonblocking(true)?;
        let cli_version = version_reply(self.command(root.path()).arg("--version"))
            .context("OMP executable did not report a valid version")?;

        let mut process = OutputProcess::spawn(
            self.command(root.path()).args(LAUNCH_ARGS).args([
                "--model",
                "offline/not-used",
                "-e",
                "/fixture/probe.ts",
                "--tools",
                allowlist,
                "--system-prompt",
                prompt,
            ]),
            Stdio::piped(),
        )?;
        let mut input = process.take_stdin().expect("provider RPC stdin is piped");
        let sent = writeln!(input, r#"{{"id":"engine-readiness","type":"get_state"}}"#);
        let proof = Arc::new(BridgeProof::default());
        let bridge = Bridge::start(
            listener,
            engine,
            fake,
            run.token,
            run.attempt_id.is_some(),
            Arc::clone(&proof),
        );
        Ok(Invocation {
            process,
            input: Some(input),
            _bridge: Some(bridge),
            _worker_broker: None,
            _relay: None,
            _root: Some(root),
            driver_summary_path: None,
            cli_version: Some(cli_version),
            turn_timeout: Duration::ZERO,
            proof,
            grant_id: run.grant_id,
            attempt_id: run.attempt_id,
            continuation: false,
            automatic_supervisor: false,
            session: None,
            ready: false,
            verification_requested: false,
            verified: false,
            stop_reason: None,
            deadline: Instant::now()
                + if sent.is_ok() {
                    Duration::from_secs(12)
                } else {
                    Duration::ZERO
                },
        })
    }
    fn launch_rehearsal(
        &self,
        fixture: &Path,
        authenticated: bool,
        run: Run,
    ) -> Result<Invocation> {
        let role = if run.attempt_id.is_some() {
            "worker"
        } else {
            "supervisor"
        };
        let stage = match run.attempt_id {
            Some(aid) if fixture.join(format!("worker-{aid}")).is_dir() => {
                fixture.join(format!("worker-{aid}"))
            }
            _ => fixture.join(role),
        };
        let mode = if authenticated { "live" } else { "mock" };
        let relay_dir = format!("state-{mode}");
        for dir in ["fixture", "home", "work", &relay_dir] {
            ensure!(
                stage.join(dir).canonicalize()? == stage.join(dir),
                "rehearsal directories may not be symlinks"
            );
        }
        let relay = stage.join(&relay_dir).join("m.sock");
        let grant = stage.join("grant.sock");
        ensure!(
            [&relay, &grant]
                .iter()
                .all(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket())),
            "missing scoped rehearsal sockets"
        );
        let relay_plan: Value =
            serde_json::from_slice(&fs::read(stage.join(&relay_dir).join("plan.json"))?)?;
        ensure!(
            relay_plan["mode"] == mode && relay_plan["role"] == role,
            "relay mode and role must match explicit launch configuration"
        );
        ensure!(
            fs::symlink_metadata(stage.join("fixture/worker.py")).is_ok_and(|m| m.is_file()),
            "the rehearsal fixture must provide a regular worker.py"
        );
        let cli_version = version_reply(self.sandbox().args([
            "--dir",
            "/home/worker",
            "--setenv",
            "HOME",
            "/home/worker",
            "/runtime/bun",
            ISOLATED_CLI,
            "--version",
        ]))
        .context("OMP executable did not report a valid version")?;
        let mut command = self.sandbox();
        for (mode, source, target) in [
            ("--ro-bind", stage.join("fixture"), "/fixture"),
            ("--ro-bind", grant, "/worker.sock"),
            ("--ro-bind", relay, "/model.sock"),
            ("--bind", stage.join("home"), "/home/worker"),
            ("--ro-bind", stage.join("work"), "/work"),
        ] {
            command.arg(mode).arg(source).arg(target);
        }
        command
            .args([
                "--chdir",
                "/work",
                "--setenv",
                "HOME",
                "/home/worker",
                "--setenv",
                "XDG_RUNTIME_DIR",
                "/home/worker/run",
                "--setenv",
                "PATH",
                "/runtime:/usr/bin",
                "--setenv",
                "CAOR_MANAGED_REHEARSAL",
                "1",
                "/usr/bin/python3",
                "/fixture/worker.py",
                "isolated",
            ])
            .arg(fs::read_link("/proc/self/ns/net")?);
        let mut process = OutputProcess::spawn(&mut command, Stdio::piped())?;
        let input = process.take_stdin();
        Ok(Invocation {
            process,
            input,
            _bridge: None,
            _worker_broker: None,
            _relay: None,
            _root: None,
            driver_summary_path: Some(stage.join("omp-summary.json")),
            cli_version: Some(cli_version),
            turn_timeout: Duration::from_secs(if authenticated { 360 } else { 40 }),
            proof: Arc::default(),
            grant_id: run.grant_id,
            attempt_id: run.attempt_id,
            continuation: false,
            automatic_supervisor: false,
            session: None,
            ready: false,
            verification_requested: false,
            verified: false,
            stop_reason: None,
            deadline: Instant::now() + Duration::from_secs(26),
        })
    }

    fn launch_native(
        &self,
        state: &Path,
        spec: &RuntimeOmpSpec,
        run: Run,
        engine: Engine,
        fake: Arc<FakeProvider>,
    ) -> Result<Invocation> {
        let root = tempfile::Builder::new()
            .prefix("omp-caor-")
            .tempdir_in(state)?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        let fixture = root.path().join("fixture");
        let work = root.path().join("work");
        fs::create_dir_all(&fixture)?;
        fs::create_dir_all(&work)?;
        let grant_sock = root.path().join("grant.sock");
        let broker = WorkerBroker::start(
            &grant_sock,
            engine,
            fake,
            run.token,
            run.attempt_id,
            work.clone(),
            None,
            vec![],
        )?;
        let ext_path = fixture.join("omp.ts");
        fs::write(&ext_path, include_str!("../../../../providers/omp.ts"))?;
        fs::write(
            fixture.join("bridge.json"),
            serde_json::to_vec(&json!({ "socket": grant_sock }))?,
        )?;
        let mut command = Command::new(&self.packages);
        command.args(["--mode", "rpc", "--no-session", "--no-extensions", "-e"]);
        command.arg(&ext_path);
        if let Some(model) = spec.model.as_deref().filter(|m| !m.is_empty()) {
            command.args(["--model", model]);
        }
        command.current_dir(&work);
        let mut process = OutputProcess::spawn(&mut command, Stdio::piped())?;
        let input = process.take_stdin();
        Ok(Invocation {
            process,
            input,
            _bridge: None,
            _worker_broker: Some(broker),
            _relay: None,
            _root: Some(root),
            driver_summary_path: None,
            cli_version: None,
            turn_timeout: Duration::from_secs(spec.session_timeout_secs),
            proof: Arc::default(),
            grant_id: run.grant_id,
            attempt_id: run.attempt_id,
            continuation: false,
            automatic_supervisor: false,
            session: None,
            ready: false,
            verification_requested: false,
            verified: false,
            stop_reason: None,
            deadline: Instant::now() + Duration::from_secs(26),
        })
    }

    fn launch_managed(
        &self,
        state: &Path,
        spec: &RuntimeOmpSpec,
        run: Run,
        engine: Engine,
        fake: Arc<FakeProvider>,
    ) -> Result<Invocation> {
        let root = tempfile::Builder::new()
            .prefix("omp-caor-")
            .tempdir_in(state)?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        for name in ["fixture", "work", "home", "home/run", "relay"] {
            fs::create_dir(root.path().join(name))?;
        }
        let role_actor = if run.attempt_id.is_some() {
            Actor::Worker
        } else {
            Actor::Supervisor
        };
        // Capture the expected evidence before ACK can consume the claim.
        let conn = engine.connect()?;
        let continuation = role_actor == Actor::Supervisor && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM supervisor_continuation WHERE run_id=?1 AND state='claimed')",
            [run.id],
            |row| row.get::<_,bool>(0),
        )?;
        let automatic_supervisor = role_actor == Actor::Supervisor
            && caor_engine::automation::supervisor_run_for_grant(&conn, Some(run.grant_id))?
                .is_some();
        let (
            scope_kind,
            worktree_path,
            allowed_scopes,
            task_prompt,
            automatic_worker,
            reviewer,
            allow_validation_exec,
            allow_judge_eval,
            composed_system_prompt,
        ) = if let Some(aid) = run.attempt_id {
            let assignment = caor_engine::engine::assignment(&conn, aid)?;
            let work_scope = caor_engine::git_operations::worker_worktree_scope(&conn, aid)?;
            let scopes = work_scope
                .unwrap_or_else(|| ".".into())
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            let automatic_worker = assignment.worker_role.is_some();
            if let Some(scope) = &assignment.worker_scope {
                ensure!(
                    (assignment.scope_kind == "worktree")
                        == matches!(scope, caor_engine::worker_roles::RoleScope::Worktree { .. }),
                    "attempt scope disagrees with the pinned task revision",
                );
            }
            let allow_validation_exec = matches!(
                assignment.worker_scope,
                Some(caor_engine::worker_roles::RoleScope::ReadOnlyValidation)
            ) || assignment.worker_role.as_ref().is_some_and(|r| {
                r.capabilities
                    .contains(&caor_engine::role_registry::RoleCapability::ValidationExec)
            });
            let allow_judge_eval = assignment.worker_role.as_ref().is_some_and(|r| {
                r.capabilities
                    .contains(&caor_engine::role_registry::RoleCapability::JudgmentTypesafe)
            });
            let (prompt, sys_override) = if let Some(role_snap) = &assignment.worker_role {
                let effective_scope = assignment
                    .worker_scope
                    .clone()
                    .unwrap_or(caor_engine::worker_roles::RoleScope::ReadOnly);
                let tool_names = super::mcp::worker_ops(
                    assignment.scope_kind == "worktree",
                    assignment.candidate.is_some(),
                    allow_validation_exec,
                    allow_judge_eval,
                )
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
                let registry = engine.role_registry()?;
                let ws_instructions = assignment.worktree_path.as_deref().and_then(|p| {
                    caor_engine::prompt_composer::load_workspace_instructions(Path::new(p))
                });
                let composed = caor_engine::prompt_composer::compose_worker_prompt(
                    &caor_engine::prompt_composer::PromptInput {
                        base_contract: registry.base_contract(),
                        role: role_snap,
                        workspace_instructions: ws_instructions.as_deref(),
                        task_id: assignment.task_id,
                        task_rev: assignment.task_rev,
                        attempt_id: aid,
                        brief: &assignment.brief,
                        criterion: &assignment.criterion,
                        scope: &effective_scope,
                        follow_up_context: None,
                        skills: &[],
                        allowed_tools: &tool_names,
                        has_candidate_review: assignment.candidate.is_some(),
                    },
                );
                (composed.task_prompt, Some(composed.system_prompt))
            } else {
                (
                    format!(
                        "Execute assigned task {} (rev {}, attempt {}). Brief: {}. Criterion: {}. Use your scoped tools to inspect inbox, read assignment, ack, perform work, and submit a final report.",
                        assignment.task_id,
                        assignment.task_rev,
                        aid,
                        assignment.brief,
                        assignment.criterion
                    ),
                    None,
                )
            };
            (
                assignment.scope_kind,
                assignment.worktree_path.map(PathBuf::from),
                scopes,
                prompt,
                automatic_worker,
                assignment.candidate.is_some(),
                allow_validation_exec,
                allow_judge_eval,
                sys_override,
            )
        } else {
            let prompt = if automatic_supervisor {
                "Call supervisor_briefing first. If a continuation claim is present, inspect the wake sources and current task state, then call supervisor_continuation_ack with the exact continuation_id and through_event_seq. Search worker_role_list with section roles and a query for the specialization you need. Use a shorter query or browse the catalog if there is no match. Read the approved Worker profiles and their scopes before planning. For candidate review, give a read-only task one candidate_verified dependency on the Writer. Call automation_plan with task-specific objectives, required outputs and acceptance criteria, even when using a preset. The engine schedules the tasks."
            } else {
                "Call supervisor_briefing first. If continuation_claim is present, inspect the historical wake sources against current task and feedback state, then call supervisor_continuation_ack with its exact continuation_id and through_event_seq. Address Operator feedback before proposing completion. Discover roles and delegate any necessary work."
            };
            (
                "read_only".into(),
                None,
                vec![],
                prompt.into(),
                false,
                false,
                false,
                false,
                None,
            )
        };
        let automatic = automatic_supervisor || automatic_worker;
        let (approved, budget_floor): (Option<u32>, Option<i64>) = conn.query_row(
            "SELECT min(json_extract(p.policy,'$.limits.max_provider_requests')),
                    max(r.provider_requests_used)
             FROM automation_run r JOIN automation_policy p
             ON p.generation=r.generation AND p.revision=r.policy_revision
             JOIN history h ON h.generation=r.generation AND h.mode='active'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            automatic == approved.is_some() && automatic == budget_floor.is_some(),
            "automatic assignment or Supervisor binding changed"
        );
        let total = approved
            .unwrap_or(spec.max_requests_total)
            .min(spec.max_requests_total);
        drop(conn);

        let writable_worktree = if scope_kind == "worktree" {
            let wt = worktree_path.context("worktree attempt missing worktree_path")?;
            let canon = wt.canonicalize().context("canonicalize attempt worktree")?;
            ensure!(canon.is_dir(), "worktree_path must be a directory");
            Some(canon)
        } else {
            None
        };

        let ops: Vec<String> = match role_actor {
            Actor::Worker => [
                "inbox.list",
                "assignment.get",
                "message.ack",
                "report.submit",
                "intervention.ask",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            Actor::Supervisor => super::supervisor_tools(automatic_supervisor)
                .map(|tool| tool.op.to_owned())
                .collect(),
            Actor::Operator => vec![],
        };
        use caor_engine::provider_catalog::OmpInvocationRole;
        let invocation_role = match role_actor {
            Actor::Supervisor if automatic_supervisor => OmpInvocationRole::AutomaticSupervisor,
            Actor::Supervisor => OmpInvocationRole::Supervisor,
            Actor::Worker if reviewer => OmpInvocationRole::AutomaticReviewer,
            Actor::Worker if automatic_worker && writable_worktree.is_some() => {
                OmpInvocationRole::AutomaticWriter
            }
            Actor::Worker => OmpInvocationRole::Worker,
            Actor::Operator => unreachable!("managed provider runs have an agent role"),
        };
        let mut plan = caor_engine::provider_catalog::omp_plan(invocation_role, &ops)
            .context("build OMP plan for managed role")?;
        if let Some(sys) = composed_system_prompt {
            plan["system_prompt"] = json!(sys);
            plan["prompt_revision"] = json!("worker-role-composed-v1");
        }
        if role_actor == Actor::Worker {
            let tools = plan["tools"]
                .as_array_mut()
                .context("omp_plan tools must be an array")?;
            if reviewer {
                tools.push(json!({"op":"candidate.inspect","name":"candidate_inspect"}));
            } else {
                tools.push(json!({"op": "repo.read", "name": "repo_read"}));
            }
            if writable_worktree.is_some() {
                tools.push(json!({"op": "worktree.write", "name": "worktree_write"}));
                tools.push(json!({"op": "worktree.test", "name": "worktree_test"}));
                tools.push(json!({"op": "git.candidate_commit", "name": "candidate_commit"}));
            } else if allow_validation_exec {
                tools.push(json!({"op": "worktree.test", "name": "worktree_test"}));
            }
            if allow_judge_eval {
                tools.push(json!({"op": "judge.evaluate", "name": "judge_evaluate"}));
            }
        }

        let fixture = root.path().join("fixture");
        fs::write(
            fixture.join("omp.ts"),
            include_str!("../../../../providers/omp.ts"),
        )?;
        fs::write(
            fixture.join("omp_offline_extension.ts"),
            include_str!("../../../../providers/omp_engine_extension.ts"),
        )?;
        let mut bridge_plan = plan.clone();
        bridge_plan["socket"] = json!("/worker.sock");
        fs::write(
            fixture.join("bridge.json"),
            serde_json::to_vec(&bridge_plan)?,
        )?;

        let upstream_model = if spec.model.as_deref().is_some_and(|m| !m.is_empty()) {
            Some(spec.upstream_model()?)
        } else {
            None
        };
        fs::write(
            fixture.join("plan.json"),
            serde_json::to_vec(&json!({
                "prompt": task_prompt,
                "managed_model": {
                    "id": upstream_model,
                    "context_window": spec.context_window,
                    "max_tokens": spec.max_output_tokens,
                },
            }))?,
        )?;

        let grant_sock = root.path().join("grant.sock");
        let work_mount_src = writable_worktree
            .clone()
            .unwrap_or_else(|| root.path().join("work"));
        let broker = WorkerBroker::start(
            &grant_sock,
            engine,
            fake,
            run.token,
            run.attempt_id,
            work_mount_src.clone(),
            writable_worktree.clone(),
            allowed_scopes.clone(),
        )?;

        let (relay_sock, relay_guard) = if let Some(ref custom_sock) = spec.mock_relay_socket
            && !automatic
        {
            ensure!(
                fs::symlink_metadata(custom_sock).is_ok_and(|m| m.file_type().is_socket()),
                "mock_relay_socket must be an existing Unix socket"
            );
            (custom_sock.clone(), None)
        } else {
            let sock = root.path().join("relay/m.sock");
            let relay_script = root.path().join("relay/omp_relay.ts");
            let relay_cfg = root.path().join("relay/relay-config.json");
            let audit_path = state.join(format!("omp-relay-audit-{}.json", run.id));
            let budget_path = state.join("omp-budget.json");
            let yaml_mod = self.packages.join("yaml/dist/index.js");
            fs::write(
                &relay_script,
                include_str!("../../../../providers/omp_relay.ts"),
            )?;
            fs::write(
                &relay_cfg,
                serde_json::to_vec(&json!({
                    "mode": spec.mode,
                    "route": spec.route,
                    "model": spec.model,
                    "upstream_model": upstream_model,
                    "socket_path": sock,
                    "audit_path": audit_path,
                    "budget_path": budget_path,
                    "max_requests_per_run": spec.max_requests_per_run,
                    "max_requests_total": total,
                    "automatic_budget_floor":budget_floor,
                    "mock_relay_socket":spec.mock_relay_socket,
                    "request_timeout_secs": spec.request_timeout_secs,
                    "max_output_tokens": spec.max_output_tokens,
                    "models_yml": spec.models_yml,
                    "expected_upstream_url": spec.expected_upstream_url,
                    "yaml_module": yaml_mod,
                }))?,
            )?;
            let mut relay_command = Command::new(&self.bun);
            relay_command.env_clear().arg(&relay_script).arg(&relay_cfg);
            // The trusted host relay must not outlive its launcher on
            // a daemon crash. Recheck the parent in the registration race.
            let parent = unsafe { libc::getpid() };
            unsafe {
                relay_command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
            let relay = OutputProcess::spawn(&mut relay_command, Stdio::null())
                .context("spawn OMP inference relay")?;
            let line = relay
                .messages
                .recv_timeout(Duration::from_secs(5))
                .context("OMP inference relay readiness timeout or disconnect")?;
            let ready_json: Value = serde_json::from_slice(&line)?;
            ensure!(
                ready_json["omp_relay_ready"] == true,
                "OMP inference relay failed to become ready"
            );
            (sock, Some(relay))
        };

        let mut command = self.sandbox();
        command
            .arg("--ro-bind")
            .arg(std::env::current_exe()?)
            .arg("/runtime/caor");
        for (mode, source, target) in [
            ("--ro-bind", fixture.as_path(), "/fixture"),
            ("--ro-bind", grant_sock.as_path(), "/worker.sock"),
            ("--ro-bind", relay_sock.as_path(), "/model.sock"),
            ("--bind", root.path().join("home").as_path(), "/home/worker"),
        ] {
            command.arg(mode).arg(source).arg(target);
        }
        for (mode, source, target) in build_work_mounts(
            work_mount_src.as_path(),
            writable_worktree.is_some(),
            &allowed_scopes,
        )? {
            command.arg(mode).arg(source).arg(target);
        }
        command
            .args([
                "--chdir",
                "/work",
                "--setenv",
                "HOME",
                "/home/worker",
                "--setenv",
                "XDG_RUNTIME_DIR",
                "/home/worker/run",
                "--setenv",
                "PATH",
                "/runtime:/usr/bin",
                "/runtime/caor",
                "managed-omp-driver",
            ])
            .arg(fs::read_link("/proc/self/ns/net")?);
        let mut process = OutputProcess::spawn(&mut command, Stdio::piped())?;
        let input = process.take_stdin();
        let summary_path = root.path().join("omp-summary.json");
        Ok(Invocation {
            process,
            input,
            _bridge: None,
            _worker_broker: Some(broker),
            _relay: relay_guard,
            _root: Some(root),
            driver_summary_path: Some(summary_path),
            cli_version: None,
            turn_timeout: Duration::from_secs(spec.session_timeout_secs),
            proof: Arc::default(),
            grant_id: run.grant_id,
            attempt_id: run.attempt_id,
            continuation,
            automatic_supervisor,
            session: None,
            ready: false,
            verification_requested: false,
            verified: false,
            stop_reason: None,
            deadline: Instant::now() + Duration::from_secs(26),
        })
    }
}
