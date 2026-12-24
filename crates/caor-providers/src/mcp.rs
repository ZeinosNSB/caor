use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

use super::{ANTIGRAVITY_REFERENCE_VERSION, CLAUDE_REFERENCE_VERSION, CODEX_REFERENCE_VERSION};
use caor_engine::protocol::{MAX_COMMAND, ProviderId, read_line};
use caor_engine::provider_catalog::OMP_REFERENCE_VERSION;
use caor_runtime::process::{probe_version, resolve_executable};

const BRIDGE: &str = "/probe/caor";
const CANARY: &str = "orchestration_canary";

fn spec(provider: ProviderId) -> Option<Value> {
    match provider {
        ProviderId::Codex => Some(json!({
            "argv":["-c",format!("mcp_servers.{CANARY}.command=\"{BRIDGE}\""),
                    "-c",format!("mcp_servers.{CANARY}.args=[\"mcp-canary\"]")],
            "config_scope":"invocation_local_overrides",
        })),
        ProviderId::Antigravity => Some(json!({
            "argv":[],
            "config_scope":"isolated_home",
            "file":".gemini/config/mcp_config.json",
            "content":{"mcpServers":{CANARY:{"command":BRIDGE,"args":["mcp-canary"]}}},
        })),
        ProviderId::Claude => Some(json!({
            "argv":["--strict-mcp-config","--mcp-config","/tmp/mcp_config.json"],
            "config_scope":"isolated_home",
            "file":"/tmp/mcp_config.json",
            "content":{"mcpServers":{CANARY:{"command":BRIDGE,"args":["mcp-canary"]}}},
        })),
        ProviderId::Omp => Some(json!({
            "argv":["--mode","acp","--no-session","--no-extensions"],
            "config_scope":"acp_session_new",
            "mcpServers":[{"name":CANARY,"command":BRIDGE,"args":["mcp-canary"],"env":[]}],
        })),
    }
}

pub fn preflight(provider: ProviderId, configured: Option<&Path>) -> Result<Value> {
    let (name, reference) = match provider {
        ProviderId::Codex => ("codex", CODEX_REFERENCE_VERSION),
        ProviderId::Antigravity => ("agy", ANTIGRAVITY_REFERENCE_VERSION),
        ProviderId::Claude => ("claude", CLAUDE_REFERENCE_VERSION),
        ProviderId::Omp => ("omp", OMP_REFERENCE_VERSION),
    };
    let invocation = spec(provider).expect("MCP provider has a preflight specification");
    let executable = resolve_executable(configured, name)?;
    let version = match probe_version(&executable, name) {
        Some(value) => json!({"state":"observed","value":value}),
        None => json!({"state":"unavailable","reason":"no_verified_version_reply"}),
    };
    Ok(
        json!({"provider":provider,"executable":executable,"version":version,
        "reference_version":reference,"launch_spec":invocation,
        "observed_handshake":"unverified","managed_admission":false}),
    )
}

// Standalone inert canary for future PTY/RPC harnesses. It has no socket,
// credential, file or tool-call capability beyond this stdio exchange.
pub fn canary(scoped: bool) -> Result<()> {
    if scoped {
        serve_scoped_ops(&["result.get"], Some("codex-mcp-read"))
    } else {
        serve_scoped_ops(&[], None)
    }
}

pub fn scoped(ops_csv: &str) -> Result<()> {
    let ops: Vec<&str> = ops_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if ops.is_empty() {
        bail!("expected at least one scoped operation");
    }
    for op in &ops {
        if tool_spec(op).is_none() {
            bail!("unsupported scoped MCP operation: {op}");
        }
    }
    serve_scoped_ops(&ops, None)
}

struct McpToolSpec {
    op: &'static str,
    name: &'static str,
    description: &'static str,
    read_only: bool,
    has_body: bool,
    schema: fn() -> Value,
}

fn int_schema() -> Value {
    json!({"type": "integer", "minimum": 1})
}

fn text_schema() -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": 2048})
}

fn schema_empty() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

fn schema_attempt() -> Value {
    json!({
        "type": "object",
        "properties": {"attempt_id": int_schema()},
        "required": ["attempt_id"],
        "additionalProperties": false
    })
}

fn schema_message_ack() -> Value {
    json!({
        "type": "object",
        "properties": {"message_id": int_schema()},
        "required": ["message_id"],
        "additionalProperties": false
    })
}

fn schema_repo_read() -> Value {
    json!({
        "type": "object",
        "properties": {"path": text_schema()},
        "required": ["path"],
        "additionalProperties": false
    })
}

fn schema_worktree_write() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": text_schema(),
            "content": {"type": "string", "maxLength": 65536}
        },
        "required": ["path", "content"],
        "additionalProperties": false
    })
}

fn schema_worktree_test() -> Value {
    json!({
        "type": "object",
        "properties": {
            "test_argv": {
                "type": "array",
                "minItems": 1,
                "maxItems": 32,
                "items": {"type": "string", "minLength": 1, "maxLength": 256}
            }
        },
        "required": ["test_argv"],
        "additionalProperties": false
    })
}

fn schema_candidate_inspect() -> Value {
    json!({
        "type": "object",
        "properties": {
            "attempt_id": int_schema(),
            "path": text_schema(),
            "cursor": {"type": "string", "minLength": 1, "maxLength": 512}
        },
        "required": ["attempt_id"],
        "additionalProperties": false
    })
}

fn schema_candidate_commit() -> Value {
    json!({
        "type": "object",
        "properties": {
            "worktree_path": text_schema(),
            "message": text_schema(),
            "attempt_id": int_schema()
        },
        "required": ["worktree_path", "message", "attempt_id"],
        "additionalProperties": false
    })
}

fn schema_report_submit() -> Value {
    json!({
        "type": "object",
        "properties": {
            "attempt_id": int_schema(),
            "task_id": int_schema(),
            "task_rev": int_schema(),
            "kind": {"type": "string", "enum": ["progress", "blocked", "final"]},
            "summary": text_schema(),
            "output": {"type": "object"}
        },
        "required": ["attempt_id", "task_id", "task_rev", "kind", "summary"],
        "additionalProperties": false
    })
}

fn schema_judge_evaluate() -> Value {
    json!({
        "type": "object",
        "properties": {
            "mode": {"type": "string", "enum": ["evaluate_evidence", "compare_candidates", "resolve_conflict"]},
            "state": {"type": "string", "minLength": 1, "maxLength": 32768},
            "criteria": {
                "type": "array",
                "maxItems": 8,
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "pattern": "^[A-Za-z0-9._-]{1,64}$"},
                        "instructions": text_schema(),
                        "rubric": {"type": "array", "minItems": 2, "maxItems": 10, "items": text_schema()}
                    },
                    "required": ["id", "instructions", "rubric"],
                    "additionalProperties": false
                }
            },
            "candidates": {
                "type": "array",
                "maxItems": 8,
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "pattern": "^[A-Za-z0-9._-]{1,64}$"},
                        "description": text_schema()
                    },
                    "required": ["id", "description"],
                    "additionalProperties": false
                }
            },
            "abstain_threshold": {"type": "number", "minimum": 0.0, "maximum": 1.0}
        },
        "required": ["mode", "state"],
        "additionalProperties": false
    })
}

fn schema_task_create() -> Value {
    json!({
        "type": "object",
        "properties": {"brief": text_schema(), "criterion": text_schema()},
        "required": ["brief", "criterion"],
        "additionalProperties": false
    })
}

fn schema_task_assign() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": int_schema(),
            "task_rev": int_schema(),
            "role": {"type": "string", "enum": ["reader"]},
            "provider": {"type": "string", "enum": [ProviderId::Omp, ProviderId::Codex, ProviderId::Antigravity]},
            "profile_id": {"type": "string", "minLength": 1, "maxLength": 64},
            "work_scope": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["read_only", "worktree"]},
                    "path": {"type": "string", "minLength": 1, "maxLength": 512}
                },
                "required": ["kind"],
                "additionalProperties": false
            }
        },
        "required": ["task_id", "task_rev", "role"],
        "additionalProperties": false
    })
}

fn schema_inbox_list() -> Value {
    json!({
        "type": "object",
        "properties": {
            "after_seq": {"type": "integer", "minimum": 0},
            "limit": {"type": "integer", "minimum": 1, "maximum": 40}
        },
        "required": ["after_seq", "limit"],
        "additionalProperties": false
    })
}

fn schema_task_follow_up() -> Value {
    json!({
        "type": "object",
        "properties": {
            "source_attempt_id": int_schema(),
            "source_report_id": int_schema(),
            "brief": text_schema(),
            "criterion": text_schema(),
            "reason": text_schema()
        },
        "required": ["source_attempt_id", "source_report_id", "brief", "criterion", "reason"],
        "additionalProperties": false
    })
}

fn schema_propose_completion() -> Value {
    json!({
        "type": "object",
        "properties": {
            "summary": text_schema(),
            "report_ids": {"type": "array", "items": int_schema(), "minItems": 1, "maxItems": 20}
        },
        "required": ["summary", "report_ids"],
        "additionalProperties": false
    })
}

fn schema_task_revise() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": int_schema(),
            "expected_rev": int_schema(),
            "brief": text_schema(),
            "criterion": text_schema()
        },
        "required": ["task_id", "expected_rev", "brief", "criterion"],
        "additionalProperties": false
    })
}

fn schema_task_depend() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": int_schema(),
            "depends_on_task_id": int_schema(),
            "required_rev": int_schema(),
            "kind": {"type": "string", "enum": ["accepted", "reported"]}
        },
        "required": ["task_id", "depends_on_task_id"],
        "additionalProperties": false
    })
}

fn schema_fan_out() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": text_schema(),
            "tasks": {
                "type": "array",
                "minItems": 1,
                "maxItems": 64,
                "items": {
                    "type": "object",
                    "properties": {
                        "brief": text_schema(),
                        "criterion": text_schema(),
                        "required": {"type": "boolean"},
                        "profile_id": {"type": "string", "minLength": 1, "maxLength": 64}
                    },
                    "required": ["brief", "criterion"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["name", "tasks"],
        "additionalProperties": false
    })
}

fn schema_group() -> Value {
    json!({
        "type": "object",
        "properties": {"group_id": int_schema()},
        "required": ["group_id"],
        "additionalProperties": false
    })
}

fn schema_begin_handoff() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": int_schema(),
            "task_rev": int_schema(),
            "role": {"type": "string", "enum": ["reader"]},
            "provider": {"type": "string", "enum": [ProviderId::Omp, ProviderId::Codex, ProviderId::Antigravity]},
            "timeout_ms": {"type": "integer", "minimum": 0}
        },
        "required": ["task_id", "task_rev", "role", "timeout_ms"],
        "additionalProperties": false
    })
}

fn schema_poll_handoff() -> Value {
    json!({
        "type": "object",
        "properties": {"wait_id": int_schema()},
        "required": ["wait_id"],
        "additionalProperties": false
    })
}

fn schema_intervention_ask() -> Value {
    json!({"type":"object","properties":{
        "attempt_id":int_schema(),"question":text_schema(),
        "choices":{"type":"array","minItems":2,"maxItems":8,"items":{
            "type":"object","properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9._-]{1,64}$"},"text":text_schema()},
            "required":["id","text"],"additionalProperties":false}}
    },"required":["question","choices"],"additionalProperties":false})
}

const SCOPED_TOOLS: &[McpToolSpec] = &[
    McpToolSpec {
        op: "intervention.ask",
        name: "intervention_ask",
        description: "Ask the Operator for a choice. Workers must supply their attempt_id. Supervisors omit it. This cannot grant permissions.",
        read_only: false,
        has_body: true,
        schema: schema_intervention_ask,
    },
    McpToolSpec {
        op: "objective.get",
        name: "objective_get",
        description: "Read the current objective and success criterion",
        read_only: true,
        has_body: false,
        schema: schema_empty,
    },
    McpToolSpec {
        op: "role.discover",
        name: "role_discover",
        description: "List roles and their capabilities",
        read_only: true,
        has_body: false,
        schema: schema_empty,
    },
    McpToolSpec {
        op: "task.create",
        name: "task_create",
        description: "Create a read-only task for the current objective",
        read_only: false,
        has_body: true,
        schema: schema_task_create,
    },
    McpToolSpec {
        op: "task.assign",
        name: "task_assign",
        description: "Assign the exact task revision asynchronously",
        read_only: false,
        has_body: true,
        schema: schema_task_assign,
    },
    McpToolSpec {
        op: "inbox.list",
        name: "inbox_list",
        description: "Read your scoped inbox. Supply a cursor and page size",
        read_only: true,
        has_body: true,
        schema: schema_inbox_list,
    },
    McpToolSpec {
        op: "result.get",
        name: "result_get",
        description: "Read the exact attempt through the scoped broker",
        read_only: true,
        has_body: true,
        schema: schema_attempt,
    },
    McpToolSpec {
        op: "delegation.get",
        name: "delegation_get",
        description: "Inspect the delegation relationship and final report reference",
        read_only: true,
        has_body: true,
        schema: schema_attempt,
    },
    McpToolSpec {
        op: "task.follow_up",
        name: "task_follow_up",
        description: "Request one correction to the exact original final report",
        read_only: false,
        has_body: true,
        schema: schema_task_follow_up,
    },
    McpToolSpec {
        op: "objective.propose_completion",
        name: "objective_propose_completion",
        description: "Propose a synthesis for operator review with final report references",
        read_only: false,
        has_body: true,
        schema: schema_propose_completion,
    },
    McpToolSpec {
        op: "task.revise",
        name: "task_revise",
        description: "Revise a task brief and criterion, bumping its revision",
        read_only: false,
        has_body: true,
        schema: schema_task_revise,
    },
    McpToolSpec {
        op: "task.depend",
        name: "task_depend",
        description: "Add a prerequisite dependency edge between two ready tasks",
        read_only: false,
        has_body: true,
        schema: schema_task_depend,
    },
    McpToolSpec {
        op: "task.fan_out",
        name: "task_fan_out",
        description: "Create a bounded fan-out group of required and optional tasks",
        read_only: false,
        has_body: true,
        schema: schema_fan_out,
    },
    McpToolSpec {
        op: "group.status",
        name: "group_status",
        description: "Inspect fan-in aggregation status and report references for a group",
        read_only: true,
        has_body: true,
        schema: schema_group,
    },
    McpToolSpec {
        op: "race.create",
        name: "race_create",
        description: "Create a Best-of-N race group of 2-4 competing candidates on the same worktree scope",
        read_only: false,
        has_body: true,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "name": text_schema(),
                    "scope": {
                        "type": "object",
                        "properties": {
                            "kind": {"type": "string", "enum": ["worktree"]},
                            "paths": {"type": "array", "minItems": 1, "maxItems": 64, "items": text_schema()}
                        },
                        "required": ["kind", "paths"],
                        "additionalProperties": false
                    },
                    "criteria": {"type": "array", "maxItems": 8},
                    "candidates": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": 4,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {"type": "string", "pattern": "^[A-Za-z0-9._-]{1,64}$"},
                                "brief": text_schema(),
                                "criterion": text_schema(),
                                "worker_role": {"type": "string", "minLength": 1, "maxLength": 64},
                                "worker_profile_id": {"type": "string", "minLength": 1, "maxLength": 64}
                            },
                            "required": ["label", "brief", "criterion", "worker_profile_id"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["name", "scope", "candidates"],
                "additionalProperties": false
            })
        },
    },
    McpToolSpec {
        op: "race.status",
        name: "race_status",
        description: "Inspect a Best-of-N race group, its members, and TypeSafe judge decision",
        read_only: true,
        has_body: true,
        schema: schema_group,
    },
    McpToolSpec {
        op: "race.resolve",
        name: "race_resolve",
        description: "Resolve a needs_supervisor race by selecting a verified winner or retrying the Judge",
        read_only: false,
        has_body: true,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "group_id": int_schema(),
                    "winning_task_id": int_schema(),
                    "retry_judge": {"type": "boolean"},
                    "reason": text_schema()
                },
                "required": ["group_id"],
                "additionalProperties": false
            })
        },
    },
    McpToolSpec {
        op: "handoff.begin",
        name: "handoff_begin",
        description: "Atomically admit a worker assignment and bounded handoff wait",
        read_only: false,
        has_body: true,
        schema: schema_begin_handoff,
    },
    McpToolSpec {
        op: "handoff.poll",
        name: "handoff_poll",
        description: "Poll a bounded handoff wait and inspect deadline/outcome state",
        read_only: true,
        has_body: true,
        schema: schema_poll_handoff,
    },
    McpToolSpec {
        op: "scheduler.status",
        name: "scheduler_status",
        description: "Inspect current worker capacity, occupied slots, and pause state",
        read_only: true,
        has_body: false,
        schema: schema_empty,
    },
    McpToolSpec {
        op: "supervisor.continuation_ack",
        name: "supervisor_continuation_ack",
        description: "Acknowledge the exact continuation claim from the bound Supervisor briefing",
        read_only: false,
        has_body: true,
        schema: || {
            json!({"type":"object","properties":{"continuation_id":int_schema(),"through_event_seq":int_schema()},
            "required":["continuation_id","through_event_seq"],"additionalProperties":false})
        },
    },
    McpToolSpec {
        op: "supervisor.briefing",
        name: "supervisor_briefing",
        description: "Recover bounded durable objective, task, wait, report, and cursor state",
        read_only: true,
        has_body: false,
        schema: schema_empty,
    },
    McpToolSpec {
        op: "git.delivery_status",
        name: "git_delivery_status",
        description: "Inspect Git worktree and candidate delivery state",
        read_only: true,
        has_body: true,
        schema: schema_attempt,
    },
    McpToolSpec {
        op: "judge.evaluate",
        name: "judge_evaluate",
        description: "Evaluate evidence, compare candidates, or resolve conflicts via TypeSafe judgment",
        read_only: true,
        has_body: true,
        schema: schema_judge_evaluate,
    },
    McpToolSpec {
        op: "assignment.get",
        name: "assignment_get",
        description: "Read the assigned task brief, criterion, and scope for your attempt",
        read_only: true,
        has_body: true,
        schema: schema_attempt,
    },
    McpToolSpec {
        op: "message.ack",
        name: "message_ack",
        description: "Explicitly acknowledge an assignment inbox message",
        read_only: false,
        has_body: true,
        schema: schema_message_ack,
    },
    McpToolSpec {
        op: "report.submit",
        name: "report_submit",
        description: "Submit a structured progress, blocked, or final report for your attempt",
        read_only: false,
        has_body: true,
        schema: schema_report_submit,
    },
    McpToolSpec {
        op: "repo.read",
        name: "repo_read",
        description: "Read a file inside your assigned repository or worktree",
        read_only: true,
        has_body: true,
        schema: schema_repo_read,
    },
    McpToolSpec {
        op: "worktree.write",
        name: "worktree_write",
        description: "Write a file inside your assigned writable worktree scope",
        read_only: false,
        has_body: true,
        schema: schema_worktree_write,
    },
    McpToolSpec {
        op: "worktree.test",
        name: "worktree_test",
        description: "Run unit tests inside your assigned worktree",
        read_only: true,
        has_body: true,
        schema: schema_worktree_test,
    },
    McpToolSpec {
        op: "candidate.inspect",
        name: "candidate_inspect",
        description: "Inspect a pinned candidate diff or file for review without modifying files",
        read_only: true,
        has_body: true,
        schema: schema_candidate_inspect,
    },
    McpToolSpec {
        op: "git.candidate_commit",
        name: "git_candidate_commit",
        description: "Commit scoped changes inside your assigned worktree as a candidate OID",
        read_only: false,
        has_body: true,
        schema: schema_candidate_commit,
    },
];

fn tool_spec(op: &str) -> Option<&'static McpToolSpec> {
    SCOPED_TOOLS.iter().find(|spec| spec.op == op)
}

pub(super) fn worker_capability_flags(
    worker_scope: Option<&caor_engine::worker_roles::RoleScope>,
    worker_role: Option<&caor_engine::worker_roles::RoleSnapshot>,
) -> (bool, bool) {
    let allow_validation_exec = matches!(
        worker_scope,
        Some(caor_engine::worker_roles::RoleScope::ReadOnlyValidation)
    ) || worker_role.is_some_and(|r| {
        r.capabilities
            .contains(&caor_engine::role_registry::RoleCapability::ValidationExec)
    });
    let allow_judge_eval = worker_role.is_some_and(|r| {
        r.capabilities
            .contains(&caor_engine::role_registry::RoleCapability::JudgmentTypesafe)
    });
    (allow_validation_exec, allow_judge_eval)
}

pub(super) fn worker_ops(
    writable_worktree: bool,
    has_candidate_review: bool,
    allow_validation_exec: bool,
    allow_judge_eval: bool,
) -> Vec<&'static str> {
    let mut ops = vec![
        "inbox.list",
        "assignment.get",
        "message.ack",
        "report.submit",
        "intervention.ask",
    ];
    if has_candidate_review {
        ops.push("candidate.inspect");
    } else {
        ops.push("repo.read");
    }
    if writable_worktree {
        ops.extend(["worktree.write", "worktree.test", "git.candidate_commit"]);
    } else if allow_validation_exec {
        ops.push("worktree.test");
    }
    if allow_judge_eval {
        ops.push("judge.evaluate");
    }
    ops
}

pub(super) fn scoped_tool_names(ops: &str) -> impl Iterator<Item = &'static str> + '_ {
    ops.split(',').filter_map(tool_spec).map(|spec| spec.name)
}

pub(super) fn scoped_tool_registered(ops: &str, name: &str) -> bool {
    scoped_tool_names(ops).any(|registered| registered == name)
}

fn tool_list_value(ops: &[&str]) -> Value {
    let tools: Vec<Value> = ops
        .iter()
        .filter_map(|op| tool_spec(op))
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": (spec.schema)(),
                "annotations": {"readOnlyHint": spec.read_only},
            })
        })
        .collect();
    json!({"tools": tools})
}

fn call_scoped_socket(socket: &std::path::Path, line: &[u8]) -> Result<Value> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    struct DeadlineReader<'a> {
        stream: &'a UnixStream,
        deadline: Instant,
    }

    impl Read for DeadlineReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "scoped broker reply deadline exceeded",
                ));
            }
            self.stream.set_read_timeout(Some(remaining))?;
            self.stream.read(buf)
        }
    }

    let mut stream = UnixStream::connect(socket)?;
    caor_runtime::sys::check_peer_same_uid(&stream)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(line)?;
    stream.write_all(b"\n")?;
    let mut reader = io::BufReader::new(DeadlineReader {
        stream: &stream,
        deadline: Instant::now() + Duration::from_secs(5),
    });
    let reply = read_line(&mut reader, caor_protocol::MAX_FRAME)?;
    Ok(serde_json::from_slice(&reply)?)
}

fn build_engine_call(spec: &McpToolSpec, request_id: &str, args: &Value) -> Option<Value> {
    if spec.has_body {
        if !args.is_object() {
            return None;
        }
        Some(json!({"v": 1, "request_id": request_id, "op": spec.op, "body": args}))
    } else {
        let empty = args.is_null() || args.as_object().is_some_and(|obj| obj.is_empty());
        if !empty {
            return None;
        }
        Some(json!({"v": 1, "request_id": request_id, "op": spec.op}))
    }
}

fn serve_scoped_ops(ops: &[&str], fixed_request_id: Option<&str>) -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut initialized = false;
    let mut counter: u64 = 0;
    // Cache read-only grant and socket path once for the lifetime of this MCP server.
    let sock_env = std::env::var("CAOR_AGENT_SOCK").ok();
    let grant_env = match std::env::var_os("CAOR_GRANT_FILE") {
        Some(path) => {
            let mut token = String::new();
            use std::io::Read;
            std::fs::File::open(path)?
                .take(257)
                .read_to_string(&mut token)?;
            ensure!(
                !token.is_empty() && token.len() <= 256,
                "invalid scoped grant file"
            );
            Some(token)
        }
        None => std::env::var("CAOR_GRANT").ok(),
    };
    while let Ok(frame) = read_line(&mut input, MAX_COMMAND) {
        let request: Value = serde_json::from_slice(&frame)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let result = match (request["method"].as_str(), initialized) {
            (Some("initialize"), false) => {
                let version = request["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or("2024-11-05");
                initialized = true;
                Some(
                    json!({"protocolVersion":version,"capabilities":{"tools":{}},
                    "serverInfo":{"name":CANARY,"version":"1"}}),
                )
            }
            (Some("tools/list"), true) => Some(tool_list_value(ops)),
            (Some("tools/call"), true) => {
                let name = request["params"]["name"].as_str().unwrap_or_default();
                if let Some(spec) = ops
                    .iter()
                    .filter_map(|op| tool_spec(op))
                    .find(|spec| spec.name == name)
                {
                    counter += 1;
                    let req_id = fixed_request_id
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("mcp-{counter}-{}", spec.name));
                    let args = &request["params"]["arguments"];
                    let reply = match build_engine_call(spec, &req_id, args) {
                        Some(call) => {
                            let (sock_path, wire_payload) = match (&sock_env, &grant_env) {
                                (Some(sock), Some(grant)) => (
                                    std::path::PathBuf::from(sock),
                                    json!({"grant": grant, "request": call}),
                                ),
                                _ => (std::path::PathBuf::from("/probe/scoped.sock"), call),
                            };
                            call_scoped_socket(&sock_path, &serde_json::to_vec(&wire_payload)?)
                                .unwrap_or_else(|error| {
                                    tracing::warn!(
                                        socket = %sock_path.display(),
                                        %error,
                                        "scoped broker socket call failed"
                                    );
                                    json!({"ok":false,"error":{"code":"BROKER_UNAVAILABLE"}})
                                })
                        }
                        None => json!({"ok":false,"error":{"code":"INVALID_REQUEST"}}),
                    };
                    Some(
                        json!({"isError":reply["ok"] != true,"content":[{"type":"text","text":reply.to_string()}]}),
                    )
                } else {
                    None
                }
            }
            (Some("ping"), _) => Some(json!({})),
            _ => None,
        };
        let reply = match result {
            Some(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
            None => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method unavailable"}})
            }
        };
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparatory_specs_contain_only_invocation_local_canary_configuration() {
        let codex = spec(ProviderId::Codex).unwrap();
        assert_eq!(codex["argv"][0], "-c");
        assert!(codex["argv"][1].as_str().unwrap().contains(BRIDGE));
        let agy = spec(ProviderId::Antigravity).unwrap();
        assert_eq!(agy["file"], ".gemini/config/mcp_config.json");
        assert_eq!(agy["content"]["mcpServers"][CANARY]["command"], BRIDGE);
        assert_eq!(agy["argv"], json!([]));
        let claude = spec(ProviderId::Claude).unwrap();
        assert_eq!(claude["argv"][0], "--strict-mcp-config");
        assert_eq!(claude["content"]["mcpServers"][CANARY]["command"], BRIDGE);
        let omp = spec(ProviderId::Omp).unwrap();
        assert_eq!(omp["config_scope"], "acp_session_new");
        assert_eq!(omp["mcpServers"][0]["command"], BRIDGE);
    }

    #[test]
    fn scoped_mcp_tool_list_and_call_payload_match_allowed_operations() {
        let list = tool_list_value(&["task.assign", "inbox.list", "result.get", "role.discover"]);
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0]["name"], "task_assign");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], false);
        let providers = json!(["omp", "codex", "antigravity"]);
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["provider"]["enum"],
            providers
        );
        assert_eq!(
            schema_begin_handoff()["properties"]["provider"]["enum"],
            providers
        );
        assert_eq!(tools[2]["name"], "result_get");
        assert_eq!(tools[2]["annotations"]["readOnlyHint"], true);

        let no_body =
            build_engine_call(tool_spec("role.discover").unwrap(), "r1", &json!({})).unwrap();
        assert_eq!(
            no_body,
            json!({"v": 1, "request_id": "r1", "op": "role.discover"})
        );
        assert!(
            build_engine_call(
                tool_spec("role.discover").unwrap(),
                "r1",
                &json!({"extra": 1})
            )
            .is_none()
        );

        let with_body = build_engine_call(
            tool_spec("task.assign").unwrap(),
            "r2",
            &json!({"task_id": 1, "task_rev": 1, "role": "reader"}),
        )
        .unwrap();
        assert_eq!(
            with_body,
            json!({"v": 1, "request_id": "r2", "op": "task.assign", "body": {"task_id": 1, "task_rev": 1, "role": "reader"}})
        );
    }

    #[test]
    fn worker_ops_grant_validation_and_judge_tools_without_widening_writes() {
        let base = worker_ops(false, false, false, false);
        assert_eq!(
            base,
            vec![
                "inbox.list",
                "assignment.get",
                "message.ack",
                "report.submit",
                "intervention.ask",
                "repo.read",
            ]
        );
        assert!(!base.contains(&"candidate.inspect"));
        assert!(!base.contains(&"worktree.write"));
        assert!(!base.contains(&"worktree.test"));
        assert!(!base.contains(&"judge.evaluate"));

        let reviewer = worker_ops(false, true, false, false);
        assert!(reviewer.contains(&"candidate.inspect"));
        assert!(!reviewer.contains(&"repo.read"));
        assert!(!reviewer.contains(&"worktree.write"));

        let verifier = worker_ops(false, false, true, false);
        assert!(verifier.contains(&"repo.read"));
        assert!(verifier.contains(&"worktree.test"));
        assert!(!verifier.contains(&"candidate.inspect"));
        assert!(!verifier.contains(&"worktree.write"));
        assert!(!verifier.contains(&"git.candidate_commit"));
        assert!(!verifier.contains(&"judge.evaluate"));

        let judge = worker_ops(false, false, false, true);
        assert!(judge.contains(&"repo.read"));
        assert!(judge.contains(&"judge.evaluate"));
        assert!(!judge.contains(&"worktree.write"));
        assert!(!judge.contains(&"worktree.test"));

        let worktree = worker_ops(true, false, false, false);
        assert!(worktree.contains(&"repo.read"));
        assert!(worktree.contains(&"worktree.write"));
        assert!(worktree.contains(&"worktree.test"));
        assert!(worktree.contains(&"git.candidate_commit"));
        assert!(!worktree.contains(&"candidate.inspect"));
        assert!(!worktree.contains(&"judge.evaluate"));

        let worktree_judge = worker_ops(true, false, true, true);
        assert_eq!(
            worktree_judge
                .iter()
                .filter(|op| **op == "worktree.test")
                .count(),
            1
        );
        assert!(worktree_judge.contains(&"judge.evaluate"));

        for ops in [base, reviewer, verifier, judge, worktree, worktree_judge] {
            for op in ops {
                assert!(
                    tool_spec(op).is_some(),
                    "worker_ops returned unregistered MCP op: {op}"
                );
            }
        }
    }
}
