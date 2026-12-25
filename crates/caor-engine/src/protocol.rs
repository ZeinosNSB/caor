use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use caor_protocol::observability::{
    ActivityOp, ActivitySource, ActivityStatus, ActivityTier, FindingAuthorKind, FindingSeverity,
    FindingStatus,
};
pub use caor_protocol::{
    Actor, MAX_COMMAND, MAX_FRAME, ProviderId, ReportKind, failure, read_line,
};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub v: u32,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<crate::history::HistoryId>,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    #[default]
    Wait,
    Accepted,
}

// This extension is accepted on Operator IPC only, outside the canonical
// command payload. Existing scoped ingress continues to parse Request.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorRequest {
    #[serde(default, skip_serializing_if = "CompletionMode::is_wait")]
    pub completion: CompletionMode,
    pub v: u32,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<crate::history::HistoryId>,
    #[serde(flatten)]
    pub command: Command,
}

impl OperatorRequest {
    pub fn accepted(request: Request) -> Self {
        Self {
            completion: CompletionMode::Accepted,
            v: request.v,
            request_id: request.request_id,
            history: request.history,
            command: request.command,
        }
    }

    pub fn request(self) -> Request {
        Request {
            v: self.v,
            request_id: self.request_id,
            history: self.history,
            command: self.command,
        }
    }
}

impl CompletionMode {
    fn is_wait(&self) -> bool {
        *self == Self::Wait
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedRequest {
    pub grant: String,
    pub request: Request,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCursor {
    pub history: crate::history::HistoryId,
    pub category: String,
    pub id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionDelivery {
    pub report_id: i64,
    pub delivery_id: i64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", content = "body", deny_unknown_fields)]
pub enum Command {
    #[serde(rename = "control.describe")]
    Describe,
    #[serde(rename = "storage.status")]
    StorageStatus,
    #[serde(rename = "recovery.attempt_get")]
    RecoveryAttemptGet { attempt_id: i64 },
    #[serde(rename = "command.receipt_get")]
    ReceiptGet {
        request_id: String,
        generation: Option<String>,
    },

    #[serde(rename = "objective.open")]
    Open { goal: String, criterion: String },
    #[serde(rename = "automation.policy.set")]
    AutomationPolicySet {
        policy: crate::automation::AutomationPolicy,
    },
    #[serde(rename = "automation.run")]
    AutomationRun {
        goal: String,
        expected_policy_revision: i64,
    },
    #[serde(rename = "automation.plan")]
    AutomationPlan {
        tasks: Vec<crate::worker_roles::PlanTask>,
    },
    #[serde(rename = "worker_role.upsert")]
    WorkerRoleUpsert(crate::worker_roles::RoleUpsert),
    #[serde(rename = "typesafe.config.set")]
    TypeSafeConfigSet(crate::judgment::TypeSafeConfigUpdate),
    #[serde(rename = "judge.evaluate")]
    JudgeEvaluate(crate::judgment::JudgmentRequest),
    #[serde(rename = "worker_role.list")]
    WorkerRoleList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<crate::worker_roles::CatalogSection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
    },
    #[serde(rename = "objective.get")]
    Objective,
    #[serde(rename = "objective.propose_completion")]
    ProposeCompletion {
        summary: String,
        report_ids: Vec<i64>,
    },
    #[serde(rename = "objective.approve_completion")]
    ApproveCompletion {
        proposal_id: i64,
        deliveries: Vec<CompletionDelivery>,
    },
    #[serde(rename = "objective.request_changes")]
    RequestCompletionChanges { proposal_id: i64, reason: String },
    #[serde(rename = "role.discover")]
    Roles,
    #[serde(rename = "provider.discover")]
    Providers,
    #[serde(rename = "provider.plan_omp")]
    PlanOmp {
        grant_id: i64,
        cli_version: String,
        operations: Vec<String>,
    },
    #[serde(rename = "provider.plan")]
    PlanProvider {
        provider: ProviderId,
        grant_id: i64,
        cli_version: String,
        operations: Vec<String>,
    },
    #[serde(rename = "provider.start_offline")]
    StartProvider { provider: ProviderId, grant_id: i64 },
    #[serde(rename = "provider.start_trusted_native")]
    StartTrustedNative { provider: ProviderId, grant_id: i64 },
    #[serde(rename = "provider.launch_worker")]
    LaunchWorker {
        provider: ProviderId,
        mode: String,
        attempt_id: i64,
        task_rev: i64,
        resource_id: Option<String>,
    },
    #[serde(rename = "provider.run.get")]
    ProviderRun { run_id: i64 },
    #[serde(rename = "provider.stop_offline")]
    StopProvider { run_id: i64 },
    #[serde(rename = "task.create")]
    CreateTask {
        brief: String,
        criterion: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
    },
    #[serde(rename = "operator.task.create")]
    OperatorCreateTask {
        brief: String,
        criterion: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
    },
    #[serde(rename = "task.follow_up")]
    FollowUp {
        source_attempt_id: i64,
        source_report_id: i64,
        brief: String,
        criterion: String,
        reason: String,
    },
    #[serde(rename = "task.revise")]
    ReviseTask {
        task_id: i64,
        expected_rev: i64,
        brief: String,
        criterion: String,
    },
    #[serde(rename = "task.depend")]
    AddDependency {
        task_id: i64,
        depends_on_task_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_rev: Option<i64>,
        #[serde(default)]
        kind: DependencyKind,
    },
    #[serde(rename = "task.fan_out")]
    FanOut {
        name: String,
        tasks: Vec<FanOutTask>,
    },
    #[serde(rename = "group.status")]
    GroupStatus { group_id: i64 },
    #[serde(rename = "race.create")]
    RaceCreate(crate::race::RaceCreateSpec),
    #[serde(rename = "race.status")]
    RaceStatus { group_id: i64 },
    #[serde(rename = "race.resolve")]
    RaceResolve(crate::race::RaceResolveSpec),
    #[serde(rename = "task.assign")]
    Assign {
        task_id: i64,
        task_rev: i64,
        role: WorkerRole,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_scope: Option<WorkScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
    },
    #[serde(rename = "handoff.begin")]
    BeginHandoff {
        task_id: i64,
        task_rev: i64,
        role: WorkerRole,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_scope: Option<WorkScope>,
        timeout_ms: u64,
    },
    #[serde(rename = "handoff.poll")]
    PollHandoff { wait_id: i64 },
    #[serde(rename = "attempt.cancel")]
    CancelAttempt {
        attempt_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_state: Option<String>,
        reason: String,
    },
    #[serde(rename = "scheduler.configure")]
    ConfigureScheduler {
        worker_capacity: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_fan_out: Option<i64>,
    },
    #[serde(rename = "scheduler.pause")]
    PauseScheduler {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "scheduler.resume")]
    ResumeScheduler,
    #[serde(rename = "scheduler.status")]
    SchedulerStatus,
    #[serde(rename = "scheduler.explain")]
    SchedulerExplain {
        task_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
    },
    #[serde(rename = "intervention.ask")]
    InterventionAsk {
        attempt_id: Option<i64>,
        question: String,
        choices: Vec<InterventionChoice>,
    },
    #[serde(rename = "intervention.answer")]
    InterventionAnswer {
        intervention_id: i64,
        choice_id: String,
    },
    #[serde(rename = "intervention.list")]
    InterventionList {
        after_id: Option<i64>,
        limit: Option<i64>,
    },
    #[serde(rename = "supervisor.briefing")]
    SupervisorBriefing,
    #[serde(rename = "supervisor.continue")]
    SupervisorContinue {
        continuation_id: i64,
        provider: ProviderId,
    },
    #[serde(rename = "supervisor.continuation_ack")]
    SupervisorContinuationAck {
        continuation_id: i64,
        through_event_seq: i64,
    },
    #[serde(rename = "supervisor.continuation_list")]
    SupervisorContinuationList {
        #[serde(default)]
        after_id: Option<i64>,
        #[serde(default)]
        limit: Option<i64>,
    },
    #[serde(rename = "profile.list")]
    ProfileList,
    #[serde(rename = "profile.upsert")]
    ProfileUpsert(ProfileUpsert),
    #[serde(rename = "objective.profiles")]
    ObjectiveProfiles {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_worker_profile_id: Option<String>,
        #[serde(default)]
        allow_external_scoped: bool,
        #[serde(default)]
        authorize_writable_workers: bool,
    },
    #[serde(rename = "supervisor.attach_external")]
    AttachExternalSupervisor {
        profile_id: String,
        cli_version: String,
        session_id: String,
        #[serde(default)]
        replace: bool,
    },
    #[serde(rename = "supervisor.detach_external")]
    DetachExternalSupervisor,
    #[serde(rename = "git.worktree_prepare")]
    GitWorktreePrepare {
        repo_path: String,
        worktree_path: String,
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_rev: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retention_policy: Option<String>,
    },
    #[serde(rename = "git.worktree_verify")]
    GitWorktreeVerify {
        worktree_path: String,
        base_oid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_argv: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_candidate_oid: Option<String>,
    },
    #[serde(rename = "git.candidate_commit")]
    GitCandidateCommit {
        worktree_path: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author_email: Option<String>,
    },
    #[serde(rename = "git.worktree_cleanup")]
    GitWorktreeCleanup {
        repo_path: String,
        worktree_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    #[serde(rename = "operation.status")]
    OperationStatus { operation_id: String },
    #[serde(rename = "git.operation_get")]
    GitOperationInspect { operation_id: String },
    #[serde(rename = "git.operation_reconcile")]
    GitOperationReconcile { operation_id: String },
    #[serde(rename = "git.operation_abandon")]
    GitOperationAbandon {
        operation_id: String,
        reason: String,
    },
    #[serde(rename = "git.delivery_preview")]
    GitDeliveryPreview {
        attempt_id: i64,
        report_id: i64,
        target_ref: String,
        base_oid: String,
        candidate_oid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_old_oid: Option<String>,
    },
    #[serde(rename = "git.delivery_combine")]
    GitDeliveryCombine {
        delivery_id: i64,
        combine_worktree_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_argv: Option<Vec<String>>,
    },
    #[serde(rename = "git.delivery_apply")]
    GitDeliveryApply { delivery_id: i64 },
    #[serde(rename = "git.delivery_reconcile")]
    GitDeliveryReconcile { delivery_id: i64, action: String },
    #[serde(rename = "git.delivery_status")]
    GitDeliveryStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
    },
    #[serde(rename = "assignment.get")]
    Assignment { attempt_id: i64 },
    #[serde(rename = "inbox.list")]
    Inbox {
        #[serde(default)]
        after_seq: i64,
        #[serde(default = "page_size")]
        limit: u8,
    },
    #[serde(rename = "message.ack")]
    Ack { message_id: i64 },
    #[serde(rename = "message.send")]
    Message { attempt_id: i64, text: String },
    #[serde(rename = "candidate.inspect")]
    CandidateInspect {
        attempt_id: i64,
        path: Option<String>,
        cursor: Option<String>,
    },
    #[serde(rename = "report.submit")]
    Report {
        attempt_id: i64,
        task_id: i64,
        task_rev: i64,
        kind: ReportKind,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_verdict: Option<ReviewVerdict>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
    },
    #[serde(rename = "result.get")]
    InspectResult { attempt_id: i64 },
    #[serde(rename = "delegation.get")]
    Delegation { attempt_id: i64 },
    #[serde(rename = "review.accept")]
    Accept {
        attempt_id: i64,
        report_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        candidate_oid: Option<String>,
    },
    #[serde(rename = "review.reject")]
    RejectReview {
        task_id: i64,
        task_rev: i64,
        attempt_id: i64,
        report_id: i64,
        reason: String,
    },
    #[serde(rename = "review.queue")]
    ReviewQueue {
        cursor: Option<ReviewCursor>,
        #[serde(default = "page_size")]
        limit: u8,
    },
    #[serde(rename = "snapshot.get")]
    Snapshot,
    #[serde(rename = "events.since")]
    Events {
        #[serde(default)]
        after_seq: i64,
        #[serde(default = "page_size")]
        limit: u8,
    },
    #[serde(rename = "reconcile.observe_fake")]
    ReconcileObservation { attempt_id: i64 },
    #[serde(rename = "reconcile.abandon_fake")]
    Abandon { attempt_id: i64 },
    #[serde(rename = "grant.issue")]
    IssueGrant { scope: GrantScope },
    #[serde(rename = "grant.revoke")]
    RevokeGrant { grant_id: i64 },
    #[serde(rename = "session.observe")]
    ObserveSession {
        grant_id: i64,
        cli_version: String,
        session_id: String,
    },
    #[serde(rename = "activity.list")]
    ActivityList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<ActivityTier>,
        #[serde(default = "activity_page_size")]
        limit: u16,
    },
    #[serde(rename = "finding.create")]
    FindingCreate {
        task_id: i64,
        attempt_id: i64,
        task_rev: i64,
        candidate_oid: String,
        file_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line_start: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line_end: Option<i64>,
        severity: FindingSeverity,
        description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommendation: Option<String>,
    },
    #[serde(rename = "finding.list")]
    FindingList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<FindingStatus>,
    },
    #[serde(rename = "finding.resolve")]
    FindingResolve {
        finding_id: i64,
        status: FindingStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution_note: Option<String>,
    },
    #[serde(rename = "finding.send_to_agent")]
    FindingSendToAgent {
        attempt_id: i64,
        finding_ids: Vec<i64>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "role", deny_unknown_fields, rename_all = "snake_case")]
pub enum GrantScope {
    Supervisor,
    Worker { attempt_id: i64, task_rev: i64 },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InterventionChoice {
    pub id: String,
    pub text: String,
}

impl Command {
    pub fn is_operator_decision(&self) -> bool {
        matches!(
            self,
            Self::SupervisorContinue { .. }
                | Self::AutomationPolicySet { .. }
                | Self::AutomationRun { .. }
                | Self::WorkerRoleUpsert(_)
                | Self::InterventionAnswer { .. }
                | Self::RejectReview { .. }
                | Self::ApproveCompletion { .. }
                | Self::RequestCompletionChanges { .. }
        )
    }

    pub fn allowed_after_completion(&self) -> bool {
        self.is_read()
            || matches!(
                self,
                Self::StopProvider { .. }
                    | Self::RevokeGrant { .. }
                    | Self::DetachExternalSupervisor
                    | Self::CancelAttempt { .. }
                    | Self::GitOperationReconcile { .. }
                    | Self::GitOperationAbandon { .. }
                    | Self::GitDeliveryReconcile { .. }
                    | Self::ReconcileObservation { .. }
                    | Self::Abandon { .. }
                    | Self::GitWorktreeCleanup { .. }
                    | Self::WorkerRoleUpsert(_)
                    | Self::FindingResolve { .. }
            )
    }

    pub fn is_read(&self) -> bool {
        matches!(
            self,
            Self::Objective
                | Self::Describe
                | Self::StorageStatus
                | Self::ReceiptGet { .. }
                | Self::RecoveryAttemptGet { .. }
                | Self::Roles
                | Self::WorkerRoleList { .. }
                | Self::Providers
                | Self::PlanOmp { .. }
                | Self::PlanProvider { .. }
                | Self::ProviderRun { .. }
                | Self::Assignment { .. }
                | Self::CandidateInspect { .. }
                | Self::Inbox { .. }
                | Self::InspectResult { .. }
                | Self::Delegation { .. }
                | Self::ReviewQueue { .. }
                | Self::Snapshot
                | Self::Events { .. }
                | Self::GroupStatus { .. }
                | Self::RaceStatus { .. }
                | Self::PollHandoff { .. }
                | Self::SchedulerStatus
                | Self::SchedulerExplain { .. }
                | Self::InterventionList { .. }
                | Self::SupervisorBriefing
                | Self::SupervisorContinuationList { .. }
                | Self::ProfileList
                | Self::GitDeliveryStatus { .. }
                | Self::OperationStatus { .. }
                | Self::GitOperationInspect { .. }
                | Self::ActivityList { .. }
                | Self::FindingList { .. }
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUpsert {
    pub id: String,
    pub role: String,
    pub provider: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub capabilities: Vec<String>,
    pub auth_mode: String,
    #[serde(default = "default_read_only")]
    pub work_scope: String,
    #[serde(default = "default_one")]
    pub max_concurrency: i64,
    #[serde(default = "default_fake")]
    pub lifecycle_mode: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_override: Option<bool>,
}

fn default_read_only() -> String {
    "read_only".into()
}

fn default_one() -> i64 {
    1
}

fn default_fake() -> String {
    "fake".into()
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", deny_unknown_fields, rename_all = "snake_case")]
pub enum WorkScope {
    ReadOnly,
    Worktree { path: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyKind {
    #[default]
    Accepted,
    Reported,
    #[serde(skip_deserializing)]
    CandidateVerified,
}

impl DependencyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Reported => "reported",
            Self::CandidateVerified => "candidate_verified",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FanOutTask {
    pub brief: String,
    pub criterion: String,
    #[serde(default = "default_true")]
    pub required: bool,
}

fn page_size() -> u8 {
    20
}

fn activity_page_size() -> u16 {
    100
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRole {
    Reader,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Pass,
    ChangesRequested,
    Blocked,
}
