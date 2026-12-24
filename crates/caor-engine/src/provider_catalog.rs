use serde::Serialize;
use serde_json::{Value, json};

use crate::protocol::{Actor, ProviderId};

pub const CODEX_TRUSTED_PROFILE: &str = "codex-app-server-trusted-native-v1";
pub const CLAUDE_TRUSTED_PROFILE: &str = "claude-code-trusted-native-v1";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Capability {
    VerifiedOffline,
    VerifiedFixture,
    Unverified,
    Unsupported,
    Unavailable,
}

#[derive(Serialize)]
struct Manifest {
    id: ProviderId,
    profile_revision: &'static str,
    executable: &'static str,
    tool_transport: &'static str,
    scoped_tool_dispatch: Capability,
    same_process_continuation: Capability,
    restart_resume: Capability,
    unattended_wake: Capability,
    authenticated_launch: Capability,
}

const REGISTRY: [Manifest; 4] = [
    Manifest {
        id: ProviderId::Omp,
        profile_revision: OMP_PROFILE,
        executable: "omp",
        tool_transport: "invocation_extension",
        scoped_tool_dispatch: Capability::VerifiedOffline,
        same_process_continuation: Capability::VerifiedFixture,
        restart_resume: Capability::Unsupported,
        unattended_wake: Capability::Unverified,
        authenticated_launch: Capability::Unavailable,
    },
    Manifest {
        id: ProviderId::Codex,
        profile_revision: "codex-mcp-preflight-v1",
        executable: "codex",
        tool_transport: "mcp_stdio",
        scoped_tool_dispatch: Capability::VerifiedOffline,
        same_process_continuation: Capability::Unverified,
        restart_resume: Capability::Unverified,
        unattended_wake: Capability::Unverified,
        authenticated_launch: Capability::Unavailable,
    },
    Manifest {
        id: ProviderId::Antigravity,
        profile_revision: "antigravity-mcp-preflight-v1",
        executable: "agy",
        tool_transport: "mcp_stdio",
        scoped_tool_dispatch: Capability::Unverified,
        same_process_continuation: Capability::Unverified,
        restart_resume: Capability::Unverified,
        unattended_wake: Capability::Unverified,
        authenticated_launch: Capability::Unavailable,
    },
    Manifest {
        id: ProviderId::Claude,
        profile_revision: "claude-mcp-preflight-v1",
        executable: "claude",
        tool_transport: "mcp_stdio",
        scoped_tool_dispatch: Capability::Unverified,
        same_process_continuation: Capability::Unverified,
        restart_resume: Capability::Unverified,
        unattended_wake: Capability::Unverified,
        authenticated_launch: Capability::Unavailable,
    },
];

pub const OMP_PROFILE: &str = "omp-19.8.0-rpc-v1";
// Historical evidence and compatibility fields for archived clients.
pub const OMP_REFERENCE_VERSION: &str = "omp/19.8.0";
pub const CODEX_REFERENCE_VERSION: &str = "codex-cli 0.175.0";
pub const ANTIGRAVITY_REFERENCE_VERSION: &str = "1.5.25";
pub const CLAUDE_REFERENCE_VERSION: &str = "claude-code 2.x";
pub const LAUNCH_ARGS: &[&str] = &["--mode", "rpc", "--no-session", "--no-extensions"];
const EXTENSION: &str = "providers/omp.ts";
pub const SUPERVISOR_PROMPT: &str = "You are the read-only Supervisor. When the tools are available, read the objective and success criterion, discover suitable roles, and create only the tasks needed to gather evidence. Delegate with the exact task revision. Use your inbox and structured results to inspect reports. An assignment receipt or acknowledgement confirms delivery state only. If a final report misses the criterion, request one targeted follow-up linked to that report. After the required reports arrive, propose a synthesis that cites their IDs and identifies any remaining uncertainty. Operator review is a separate decision. Use only the tools supplied for this invocation.";
pub const WORKER_PROMPT: &str = "You are a read-only Worker. Read your scoped inbox and retrieve the assignment for its attempt. Acknowledge the assignment message explicitly. Work within the brief and criterion. Submit a structured report for the exact task, revision and attempt. Use progress for partial findings, blocked when you need intervention, and final only when you have a result to deliver. Preserve the evidence and mention gaps. Use only the tools supplied for this invocation.";

#[derive(Serialize)]
pub struct Tool {
    pub op: &'static str,
    pub name: &'static str,
}

const fn tool(op: &'static str, name: &'static str) -> Tool {
    Tool { op, name }
}

const SUPERVISOR_TOOLS: &[Tool] = &[
    tool("intervention.ask", "intervention_ask"),
    tool("supervisor.briefing", "supervisor_briefing"),
    tool("supervisor.continuation_ack", "supervisor_continuation_ack"),
    tool("task.assign", "e1_task_assign"),
    tool("inbox.list", "e1_supervisor_inbox"),
    tool("result.get", "e1_result_read"),
    tool("objective.get", "objective_get"),
    tool("role.discover", "role_discover"),
    tool("task.create", "task_create"),
    tool("delegation.get", "delegation_get"),
    tool("task.follow_up", "task_follow_up"),
    tool(
        "objective.propose_completion",
        "objective_propose_completion",
    ),
];
const AUTOMATIC_PLAN_TOOLS: &[Tool] = &[
    tool("worker_role.list", "worker_role_list"),
    tool("automation.plan", "automation_plan"),
    tool("race.create", "race_create"),
    tool("race.status", "race_status"),
    tool("race.resolve", "race_resolve"),
];

pub fn supervisor_tools(automatic: bool) -> impl Iterator<Item = &'static Tool> {
    SUPERVISOR_TOOLS
        .iter()
        .filter(move |tool| {
            !automatic
                || !matches!(
                    tool.op,
                    "role.discover" | "task.create" | "task.assign" | "task.follow_up"
                )
        })
        .chain(AUTOMATIC_PLAN_TOOLS.iter().filter(move |_| automatic))
}

pub const WORKER_TOOLS: &[Tool] = &[
    tool("intervention.ask", "intervention_ask"),
    tool("inbox.list", "e1_worker_inbox"),
    tool("assignment.get", "e1_assignment_read"),
    tool("message.ack", "e1_assignment_ack"),
    tool("report.submit", "e1_report_submit"),
];

pub fn offline_runner(actor: Actor) -> Value {
    let id = if actor == Actor::Supervisor {
        "omp-supervisor-offline-v1"
    } else {
        "omp-reader-offline-v1"
    };
    json!({"id":id,"provider":ProviderId::Omp,"interaction":"rpc","profile_revision":OMP_PROFILE,
        "authenticated_launch":Capability::Unavailable})
}

pub use caor_runtime::process::valid_cli_version;

pub enum OmpInvocationRole {
    Supervisor,
    AutomaticSupervisor,
    Worker,
    AutomaticWriter,
    AutomaticReviewer,
}

pub fn omp_plan(role: OmpInvocationRole, operations: &[String]) -> Option<Value> {
    let (mut available, prompt_revision, system_prompt): (Vec<&Tool>, _, _) = match role {
        OmpInvocationRole::AutomaticSupervisor => (
            supervisor_tools(true).collect(),
            "automatic-supervisor-v1",
            "You are the read-only Supervisor. Read the durable objective and approved Worker role catalog. Submit a bounded plan through automation_plan. Every task must include its own concrete objective, outputs, and acceptance criterion, even with a preset. Use the pinned profile and scope offered by the catalog. The engine schedules Workers. Address Operator feedback and propose a synthesis for Operator review when the required reports arrive.",
        ),
        OmpInvocationRole::Supervisor => (
            supervisor_tools(false).collect(),
            "supervisor-v1",
            SUPERVISOR_PROMPT,
        ),
        OmpInvocationRole::Worker => (WORKER_TOOLS.iter().collect(), "worker-v1", WORKER_PROMPT),
        OmpInvocationRole::AutomaticReviewer => (
            WORKER_TOOLS.iter().collect(),
            "automatic-reviewer-v1",
            "You are a read-only candidate reviewer. Read and acknowledge the pinned assignment. Follow its role instructions, brief, and criterion. Inspect the verified diff with candidate_inspect using your reviewer attempt_id. Follow next_cursor with the same path. Report gaps when truncated. Submit a final report with findings and review_verdict pass, changes_requested, or blocked. Operator approval is separate.",
        ),
        OmpInvocationRole::AutomaticWriter => (
            WORKER_TOOLS.iter().collect(),
            "automatic-writer-v1",
            "You are a writable Worker. Read the scoped inbox and pinned assignment, then acknowledge delivery. Follow its role instructions, brief, and acceptance criterion. Use the supplied worktree tools within the assigned paths. Seal a candidate with the supplied candidate tool before submitting the final report for the exact task, revision, and attempt. Report blockers when you need intervention.",
        ),
    };
    available.retain(|tool| operations.iter().any(|op| op == tool.op));
    if available.is_empty() || available.len() != operations.len() {
        return None;
    }
    Some(json!({"profile_revision":OMP_PROFILE,
        "launch_args":LAUNCH_ARGS,"extension":EXTENSION,"tools":available,
        "prompt_revision":prompt_revision,"system_prompt":system_prompt,"managed_admission":false}))
}

// These are evidence records for named profiles, never launch
// authorization or an attestation of the configured executable.
fn admission_profiles() -> Value {
    json!({
        "schema": 1,
        "scope": "recorded_evidence_only",
        "production_approval": "separate_operator_gate",
        "profiles": [
            admission("omp", OMP_REFERENCE_VERSION, "supervisor", "offline_rpc", "no_credentials", "sandbox_read_only", "net_namespace", "offline", "offline_pass"),
            admission("omp", OMP_REFERENCE_VERSION, "supervisor", "authenticated", "trusted_host_relay", "sandbox_no_worktree", "net_namespace_unix_relay", "bounded_relay_requests", "live_qualification_required"),
            admission("omp", OMP_REFERENCE_VERSION, "worker", "managed_offline", "mock_relay", "worker_broker", "net_namespace_unix_relay", "bounded_relay_requests", "offline_pass"),
            admission("omp", OMP_REFERENCE_VERSION, "worker", "authenticated", "trusted_host_relay", "worker_broker", "net_namespace_unix_relay", "bounded_relay_requests", "live_qualification_required"),
            admission("codex", CODEX_REFERENCE_VERSION, "supervisor", "external_scoped", "operator_native", "operator_controlled", "operator_controlled", "operator_controlled", "reduced_trust_only"),
            admission("codex", CODEX_REFERENCE_VERSION, "supervisor", "trusted_native", "operator_selected_native_profile", "native_read_only_and_sparse_host_mounts", "shared_host_network", "turn_and_timeout", "live_qualification_required"),
            admission("codex", CODEX_REFERENCE_VERSION, "worker", "trusted_native", "operator_selected_native_profile", "scoped_worker_broker", "shared_host_network", "turn_and_timeout", "live_qualification_required"),
            admission("antigravity", ANTIGRAVITY_REFERENCE_VERSION, "supervisor", "managed_native_readonly", "credential_in_provider_namespace", "sandbox_no_worktree", "shared_host_network", "turn_and_timeout", "live_qualification_required"),
            admission("antigravity", ANTIGRAVITY_REFERENCE_VERSION, "worker", "managed_native_readonly", "credential_in_provider_namespace", "scoped_mcp_read_only_or_worker_broker", "shared_host_network", "turn_and_timeout", "reduced_trust_only"),
            admission("claude", CLAUDE_REFERENCE_VERSION, "supervisor", "trusted_native", "operator_selected_native_profile", "native_read_only_and_sparse_host_mounts", "shared_host_network", "turn_and_timeout", "live_qualification_required"),
            admission("claude", CLAUDE_REFERENCE_VERSION, "worker", "trusted_native", "operator_selected_native_profile", "scoped_worker_broker", "shared_host_network", "turn_and_timeout", "live_qualification_required")
        ],
        "unlisted_combinations": "unqualified",
        "whole_tree_limits": "unavailable_in_engine",
        "provider_reattach_after_restart": "unsupported"
    })
}

#[allow(clippy::too_many_arguments)]
fn admission(
    provider: &str,
    evidence_version: &str,
    role: &str,
    mode: &str,
    credential: &str,
    filesystem: &str,
    network: &str,
    budget: &str,
    qualification: &str,
) -> Value {
    json!({
        "provider":provider, "evidence_version":evidence_version, "role":role,
        "mode":mode, "credential_model":credential, "filesystem_policy":filesystem,
        "network_policy":network, "budget_policy":budget, "qualification":qualification,
        "matches_current_executable": "unattested"
    })
}

pub fn discover() -> Value {
    json!({"manifest_schema":1,"manifests":REGISTRY,"admission":admission_profiles(),"providers":[{
        "id":"omp",
        "profile_revision":OMP_PROFILE,
        "expected_cli_version":OMP_REFERENCE_VERSION,
        "launch_args":LAUNCH_ARGS,
        "extension":EXTENSION,
        "roles":{"supervisor":SUPERVISOR_TOOLS,"worker":WORKER_TOOLS},
        "capabilities":{
            "scoped_tool_dispatch":"offline_integrated",
            "same_process_continuation":"e1_omp_19_8_0",
            "restart_resume":"unverified","unattended_wake":"unverified",
            "managed_admission":false
        }
    }, {
        "id":"codex","capabilities":{"managed_admission":false,"external_scoped_admission":true,"mcp_handshake":"verified_offline","native_adapter":"verified_offline","trusted_native":"explicit_opt_in_live_qualification_required"},"retired_profiles":["managed_native_readonly"]
    },{
        "id":"antigravity","capabilities":{"managed_admission":false,"external_scoped_admission":false,"mcp_handshake":"verified_offline","acp_adapter":"verified_offline"},"blocked_on":"native authentication (session/new -32000) and scoped tool dispatch"
    },{
        "id":"claude","capabilities":{"managed_admission":false,"external_scoped_admission":false,"mcp_handshake":"unverified","native_adapter":"verified_offline","trusted_native":"explicit_opt_in_live_qualification_required"},"blocked_on":"live qualification against installed Claude Code CLI"
    }]})
}
