-- CAOR canonical SQLite schema (single-file, SCHEMA_VERSION = 1).
-- Consolidated from legacy schema.sql + migration_v2..v25.
-- Includes nullable liveness columns on attempt (started_at, last_progress_at, blocked_since, blocked_reason).

-- === Tables ===
CREATE TABLE agent_grant (
    id INTEGER PRIMARY KEY,
    objective_id INTEGER NOT NULL REFERENCES objective(id),
    role TEXT NOT NULL CHECK (role IN ('supervisor', 'worker')),
    attempt_id INTEGER REFERENCES attempt(id),
    task_rev INTEGER,
    token TEXT NOT NULL UNIQUE,
    revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)),
    CHECK ((role = 'supervisor' AND attempt_id IS NULL AND task_rev IS NULL)
        OR (role = 'worker' AND attempt_id IS NOT NULL AND task_rev IS NOT NULL))
);
CREATE TABLE agent_profile (
    id TEXT PRIMARY KEY,
    role TEXT NOT NULL CHECK (role IN ('supervisor', 'worker')),
    provider TEXT NOT NULL CHECK (provider IN ('fake', 'omp', 'codex', 'antigravity', 'claude')),
    model TEXT NOT NULL,
    reasoning_effort TEXT,
    capabilities TEXT NOT NULL,
    auth_mode TEXT NOT NULL CHECK (auth_mode IN ('none', 'native', 'isolated_relay')),
    work_scope TEXT NOT NULL DEFAULT 'read_only' CHECK (work_scope IN ('read_only', 'worktree')),
    max_concurrency INTEGER NOT NULL DEFAULT 1 CHECK (max_concurrency >= 1),
    lifecycle_mode TEXT NOT NULL DEFAULT 'fake' CHECK (lifecycle_mode IN ('fake', 'managed_offline', 'external_scoped')),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    admitted INTEGER NOT NULL DEFAULT 0 CHECK (admitted IN (0, 1)),
    admission_reason TEXT NOT NULL
, external_scoped_admitted INTEGER NOT NULL DEFAULT 0 CHECK (external_scoped_admitted IN (0, 1)));
CREATE TABLE "attempt" (
    id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES task(id),
    task_rev INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued','active','cancelling','reported','failed','cancelled')),
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    cancel_reason TEXT,
    scope_kind TEXT NOT NULL DEFAULT 'read_only' CHECK (scope_kind IN ('read_only', 'worktree')),
    worktree_path TEXT,
    started_at INTEGER,
    last_progress_at INTEGER,
    blocked_since INTEGER,
    blocked_reason TEXT
);
CREATE TABLE attempt_identity (
  attempt_id INTEGER PRIMARY KEY REFERENCES attempt(id),
  stable_id TEXT NOT NULL UNIQUE,
  origin_generation TEXT NOT NULL REFERENCES history(generation),
  UNIQUE(attempt_id,origin_generation)
);
CREATE TABLE automatic_verification (
    report_id INTEGER PRIMARY KEY REFERENCES report_candidate(report_id),
    profile TEXT NOT NULL CHECK(json_valid(profile)),
    disposition TEXT NOT NULL DEFAULT 'queued'
        CHECK(disposition IN ('queued','admitted','failed'))
);
CREATE TABLE automation_blocker (
    run_id INTEGER NOT NULL REFERENCES automation_run(id),
    entity INTEGER NOT NULL,
    attempt_id INTEGER REFERENCES attempt(id),
    code TEXT NOT NULL,
    message TEXT NOT NULL,
    PRIMARY KEY(run_id,entity)
);
CREATE TABLE automation_integration (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES automation_run(id),
    generation TEXT NOT NULL REFERENCES history(generation),
    base_oid TEXT NOT NULL CHECK(length(base_oid) IN (40,64)),
    input_digest TEXT NOT NULL,
    inputs_json TEXT NOT NULL CHECK(json_valid(inputs_json)),
    operation_id TEXT UNIQUE REFERENCES git_operation(operation_id),
    combined_oid TEXT CHECK(combined_oid IS NULL OR length(combined_oid) IN (40,64)),
    integration_ref TEXT,
    outcome TEXT NOT NULL CHECK(outcome IN ('pending','passed','failed','conflict','inconclusive')),
    error_reason TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    settled_at INTEGER,
    UNIQUE(run_id, input_digest)
);
CREATE TABLE automation_launch_intent (
    run_id INTEGER PRIMARY KEY REFERENCES automation_run(id),
    state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','bound'))
);
CREATE TABLE automation_policy (
    generation TEXT NOT NULL REFERENCES history(generation),
    revision INTEGER NOT NULL CHECK(revision>0),
    repo_id INTEGER NOT NULL REFERENCES git_repo(id),
    repo_identity TEXT NOT NULL CHECK(json_valid(repo_identity)),
    policy TEXT NOT NULL CHECK(json_valid(policy)),
    PRIMARY KEY(generation,revision)
);
CREATE TABLE automation_review_assignment (
    reviewer_attempt INTEGER PRIMARY KEY REFERENCES attempt(id),
    report_id INTEGER NOT NULL REFERENCES report_candidate(report_id),
    operation_id TEXT NOT NULL REFERENCES verification_seal(operation_id)
);
CREATE TABLE automation_review_verdict (
    report_id INTEGER PRIMARY KEY,
    reviewer_attempt INTEGER NOT NULL UNIQUE REFERENCES automation_review_assignment(reviewer_attempt),
    verdict TEXT NOT NULL CHECK(verdict IN ('pass','changes_requested','blocked')),
    FOREIGN KEY(report_id,reviewer_attempt) REFERENCES report(id,attempt_id)
);
CREATE TABLE automation_run (
    id INTEGER PRIMARY KEY,
    generation TEXT NOT NULL,
    objective_id INTEGER NOT NULL UNIQUE REFERENCES objective(id),
    policy_revision INTEGER NOT NULL,
    base_oid TEXT NOT NULL CHECK(length(base_oid) IN (40,64)),
    profile_snapshots TEXT NOT NULL CHECK(json_valid(profile_snapshots)),
    verifier_snapshot TEXT CHECK(verifier_snapshot IS NULL OR json_valid(verifier_snapshot)),
    runtime_snapshot TEXT NOT NULL CHECK(json_valid(runtime_snapshot)),
    supervisor_turns_used INTEGER NOT NULL DEFAULT 0 CHECK(supervisor_turns_used>=0),
    provider_requests_used INTEGER NOT NULL DEFAULT 0 CHECK(provider_requests_used>=0),
    FOREIGN KEY(generation,policy_revision) REFERENCES automation_policy(generation,revision)
);
CREATE TABLE automation_supervisor_run (
    automation_run_id INTEGER NOT NULL REFERENCES automation_run(id),
    provider_run_id INTEGER PRIMARY KEY REFERENCES provider_run(id)
);
CREATE TABLE "automation_task_lineage" (
    task_id INTEGER NOT NULL,
    task_rev INTEGER NOT NULL,
    run_id INTEGER NOT NULL REFERENCES automation_run(id),
    kind TEXT NOT NULL CHECK(kind IN ('rework','runtime_retry','integration_fix')),
    source_task_rev INTEGER CHECK(source_task_rev IS NULL OR source_task_rev>0),
    source_attempt_id INTEGER REFERENCES attempt(id),
    source_report_id INTEGER REFERENCES report(id),
    start_oid TEXT CHECK(start_oid IS NULL OR length(start_oid) IN (40,64)),
    objective_base_oid TEXT NOT NULL CHECK(length(objective_base_oid) IN (40,64)),
    integration_id INTEGER REFERENCES automation_integration(id),
    PRIMARY KEY(task_id,task_rev),
    FOREIGN KEY(task_id,task_rev) REFERENCES automation_task_revision(task_id,task_rev),
    CHECK((kind='integration_fix' AND integration_id IS NOT NULL)
       OR (kind<>'integration_fix' AND integration_id IS NULL))
);
CREATE TABLE automation_task_revision (
    task_id INTEGER NOT NULL REFERENCES task(id),
    task_rev INTEGER NOT NULL CHECK(task_rev>0),
    run_id INTEGER NOT NULL REFERENCES automation_run(id),
    brief TEXT NOT NULL,
    criterion TEXT NOT NULL,
    worker_role TEXT NOT NULL CHECK(json_valid(worker_role)),
    scope TEXT NOT NULL CHECK(json_valid(scope)),
    worker_profile TEXT NOT NULL CHECK(json_valid(worker_profile)),
    PRIMARY KEY(task_id,task_rev)
);
CREATE TABLE command_key (
  generation TEXT NOT NULL REFERENCES history(generation),
  principal TEXT NOT NULL,
  request_id TEXT NOT NULL,
  command TEXT NOT NULL,
  PRIMARY KEY(generation,principal,request_id)
) WITHOUT ROWID;
CREATE TABLE command_reply (
  generation TEXT NOT NULL,
  principal TEXT NOT NULL,
  request_id TEXT NOT NULL,
  reply TEXT NOT NULL, expires_after INTEGER,
  PRIMARY KEY(generation,principal,request_id),
  FOREIGN KEY(generation,principal,request_id) REFERENCES command_key(generation,principal,request_id)
) WITHOUT ROWID;
CREATE TABLE completion_decision (
    proposal_id INTEGER PRIMARY KEY REFERENCES completion_proposal(id),
    disposition TEXT NOT NULL CHECK(disposition IN ('changes_requested','approved')),
    reason TEXT,
    CHECK ((disposition='changes_requested' AND reason IS NOT NULL AND length(trim(reason))>0)
        OR (disposition='approved' AND reason IS NULL))
);
CREATE TABLE completion_delivery (
    proposal_id INTEGER NOT NULL REFERENCES completion_decision(proposal_id),
    report_id INTEGER NOT NULL,
    delivery_id INTEGER NOT NULL UNIQUE REFERENCES git_delivery(id),
    result_oid TEXT NOT NULL,
    PRIMARY KEY(proposal_id,report_id),
    FOREIGN KEY(proposal_id,report_id) REFERENCES completion_evidence(proposal_id,report_id)
);
CREATE TABLE completion_evidence (
    proposal_id INTEGER NOT NULL REFERENCES completion_proposal(id),
    report_id INTEGER NOT NULL REFERENCES report(id),
    PRIMARY KEY(proposal_id,report_id)
);
CREATE TABLE completion_proposal (
    id INTEGER PRIMARY KEY,
    objective_id INTEGER NOT NULL REFERENCES objective(id),
    summary TEXT NOT NULL
);
CREATE TABLE delegation (
    attempt_id INTEGER PRIMARY KEY REFERENCES attempt(id),
    supervisor_objective_id INTEGER NOT NULL REFERENCES objective(id),
    supervisor_grant_id INTEGER REFERENCES agent_grant(id),
    final_report_id INTEGER UNIQUE REFERENCES report(id)
);
CREATE TABLE delivery_verification (
    delivery_id INTEGER PRIMARY KEY NOT NULL REFERENCES git_delivery(id),
    operation_id TEXT NOT NULL UNIQUE REFERENCES verification_evidence(operation_id)
);
CREATE TABLE driver_receipt_retirement (
    operation_id TEXT PRIMARY KEY REFERENCES git_operation(operation_id),
    sha256 TEXT NOT NULL CHECK(length(sha256)=64),
    bytes INTEGER NOT NULL CHECK(bytes>0),
    directory_dev TEXT NOT NULL,
    directory_ino TEXT NOT NULL,
    file_dev TEXT NOT NULL,
    file_ino TEXT NOT NULL,
    phase TEXT NOT NULL CHECK(phase IN ('deleting','deleted')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) WITHOUT ROWID;
CREATE TABLE effect (
    attempt_id INTEGER PRIMARY KEY REFERENCES attempt(id),
    state TEXT NOT NULL CHECK (state IN ('pending','claimed','observed','uncertain','abandoned'))
, activation_backend TEXT NOT NULL DEFAULT 'fake'
    CHECK (activation_backend IN ('fake','native')), native_provider TEXT
    CHECK (native_provider IN ('omp','codex','antigravity','claude')));
CREATE TABLE event (
    seq INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    entity_id INTEGER NOT NULL
, generation TEXT REFERENCES history(generation), operation_id TEXT REFERENCES git_operation(operation_id));
CREATE TABLE git_delivery (
    id INTEGER PRIMARY KEY,
    worktree_id INTEGER NOT NULL REFERENCES git_worktree(id),
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    report_id INTEGER NOT NULL REFERENCES report(id),
    review_report_id INTEGER REFERENCES review(report_id),
    base_oid TEXT NOT NULL,
    candidate_oid TEXT NOT NULL,
    target_ref TEXT NOT NULL,
    expected_old_oid TEXT NOT NULL,
    result_oid TEXT,
    effect_state TEXT NOT NULL CHECK(effect_state IN ('previewed', 'pending', 'claimed', 'applied', 'rejected', 'uncertain', 'abandoned')),
    conflict_detected INTEGER NOT NULL DEFAULT 0,
    conflict_detail TEXT,
    evidence_digest TEXT NOT NULL,
    error_reason TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
, requires_combined_candidate INTEGER NOT NULL DEFAULT 0);
CREATE TABLE "git_operation" (
    operation_id TEXT PRIMARY KEY NOT NULL,
    repo_id INTEGER NOT NULL,
    worktree_id INTEGER NOT NULL,
    generation TEXT NOT NULL REFERENCES history(generation),
    principal TEXT NOT NULL,
    request_id TEXT NOT NULL,
    expected_epoch INTEGER NOT NULL CHECK(expected_epoch>0),
    kind TEXT NOT NULL CHECK(kind IN ('provision','verify','cleanup','ref_apply','author','combine','integrate')),
    plan TEXT NOT NULL CHECK(json_valid(plan)),
    phase TEXT NOT NULL CHECK(phase IN ('planned','claimed','applied','absent','unresolved','abandoned')),
    claim_instance TEXT,
    evidence TEXT,
    FOREIGN KEY(worktree_id,repo_id,generation) REFERENCES managed_worktree(worktree_id,repo_id,owner_generation),
    FOREIGN KEY(generation,principal,request_id) REFERENCES command_key(generation,principal,request_id),
    UNIQUE(generation,principal,request_id),
    UNIQUE(operation_id,repo_id),
    CHECK(phase<>'claimed' OR claim_instance IS NOT NULL),
    CHECK(phase NOT IN ('applied','absent','unresolved','abandoned') OR (evidence IS NOT NULL AND json_valid(evidence)))
);
CREATE TABLE git_repo (
    id INTEGER PRIMARY KEY,
    canonical_root TEXT NOT NULL UNIQUE,
    git_common_dir TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE TABLE git_repo_fence (
    repo_id INTEGER PRIMARY KEY REFERENCES git_repo(id),
    operation_id TEXT NOT NULL UNIQUE,
    FOREIGN KEY(operation_id,repo_id) REFERENCES git_operation(operation_id,repo_id)
);
CREATE TABLE git_worktree (
    id INTEGER PRIMARY KEY,
    repo_id INTEGER NOT NULL REFERENCES git_repo(id),
    attempt_id INTEGER REFERENCES attempt(id),
    worktree_path TEXT NOT NULL UNIQUE,
    branch TEXT NOT NULL,
    base_oid TEXT NOT NULL,
    candidate_oid TEXT,
    work_scope TEXT NOT NULL DEFAULT '.',
    state TEXT NOT NULL CHECK(state IN ('prepared', 'active', 'verified', 'retained', 'cleaned', 'uncertain')),
    retention_policy TEXT NOT NULL DEFAULT 'retain_on_issue' CHECK(retention_policy IN ('retain', 'retain_on_issue', 'cleanup_after_delivery')),
    verified_diff_stat TEXT,
    verified_test_exit INTEGER,
    verified_at INTEGER,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE TABLE grant_identity (
  grant_id INTEGER PRIMARY KEY REFERENCES agent_grant(id),
  origin_generation TEXT NOT NULL REFERENCES history(generation),
  attempt_id INTEGER,
  UNIQUE(grant_id,origin_generation),
  FOREIGN KEY(attempt_id,origin_generation) REFERENCES attempt_identity(attempt_id,origin_generation)
);
CREATE TABLE handoff_wait (
    id INTEGER PRIMARY KEY,
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    deadline_ms INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('waiting', 'satisfied', 'timed_out', 'cancelled')),
    reason TEXT
);
CREATE TABLE history (
  generation TEXT PRIMARY KEY NOT NULL,
  state_id TEXT NOT NULL,
  lineage_id TEXT NOT NULL,
  source_generation TEXT,
  recovery_id TEXT UNIQUE,
  mode TEXT NOT NULL CHECK(mode IN ('active','quarantined','historical')),
  legacy_writes INTEGER NOT NULL CHECK(legacy_writes IN (0,1)),
  CHECK (legacy_writes=0 OR mode='active')
);
CREATE TABLE inbox (
    id INTEGER PRIMARY KEY,
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    recipient TEXT NOT NULL CHECK (recipient IN ('supervisor','worker')),
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    ack INTEGER NOT NULL DEFAULT 0 CHECK (ack IN (0,1))
);
CREATE TABLE intervention (
    id INTEGER PRIMARY KEY,
    generation TEXT NOT NULL REFERENCES history(generation),
    objective_id INTEGER NOT NULL REFERENCES objective(id),
    grant_id INTEGER NOT NULL,
    run_id INTEGER REFERENCES provider_run(id),
    attempt_id INTEGER,
    task_id INTEGER,
    task_rev INTEGER,
    question TEXT,
    choices TEXT,
    expires_at INTEGER,
    choice_id TEXT,
    reason_code TEXT,
    FOREIGN KEY(grant_id,generation) REFERENCES grant_identity(grant_id,origin_generation),
    FOREIGN KEY(attempt_id,task_id,task_rev) REFERENCES attempt(id,task_id,task_rev),
    CHECK ((reason_code IS NULL AND question IS NOT NULL AND choices IS NOT NULL AND expires_at IS NOT NULL)
        OR (reason_code IS NOT NULL AND reason_code='native_approval_declined' AND run_id IS NOT NULL
            AND question IS NULL AND choices IS NULL AND expires_at IS NULL AND choice_id IS NULL))
);
CREATE TABLE journal_cursor (
  generation TEXT PRIMARY KEY REFERENCES history(generation),
  high_seq INTEGER NOT NULL CHECK(high_seq>=0),
  retained_after INTEGER NOT NULL CHECK(retained_after BETWEEN 0 AND high_seq)
);
CREATE TABLE judgment_audit (
    id INTEGER PRIMARY KEY,
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK(verdict IN ('approve','reject','request_changes','abstain')),
    confidence REAL,
    abstained INTEGER NOT NULL CHECK(abstained IN (0,1)),
    summary_json TEXT NOT NULL CHECK(json_valid(summary_json))
);
CREATE TABLE managed_worktree (
    worktree_id INTEGER PRIMARY KEY,
    repo_id INTEGER NOT NULL,
    resource_id TEXT NOT NULL UNIQUE,
    owner_generation TEXT NOT NULL REFERENCES history(generation),
    owner_attempt_id INTEGER,
    directory_identity TEXT,
    registration_identity TEXT,
    repo_identity TEXT,
    fencing_epoch INTEGER NOT NULL DEFAULT 0 CHECK(fencing_epoch>=0),
    phase TEXT NOT NULL CHECK(phase IN ('planned','usable','retired','quarantined')),
    FOREIGN KEY(worktree_id,repo_id) REFERENCES git_worktree(id,repo_id),
    FOREIGN KEY(owner_attempt_id,owner_generation) REFERENCES attempt_identity(attempt_id,origin_generation),
    UNIQUE(worktree_id,repo_id,owner_generation),
    CHECK(phase<>'usable' OR (directory_identity IS NOT NULL AND registration_identity IS NOT NULL AND repo_identity IS NOT NULL))
);
CREATE TABLE objective (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    goal TEXT NOT NULL,
    criterion TEXT NOT NULL
);
CREATE TABLE objective_profile (
    objective_id INTEGER PRIMARY KEY REFERENCES objective(id),
    supervisor_profile_id TEXT REFERENCES agent_profile(id),
    default_worker_profile_id TEXT REFERENCES agent_profile(id)
, writable_authorized INTEGER NOT NULL DEFAULT 0 CHECK (writable_authorized IN (0, 1)));
CREATE TABLE provider_run (
    id INTEGER PRIMARY KEY,
    grant_id INTEGER NOT NULL UNIQUE REFERENCES agent_grant(id),
    role TEXT NOT NULL CHECK (role IN ('supervisor','worker')),
    provider TEXT NOT NULL,
    profile_revision TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('requested','starting','ready','stopping','exited','failed','uncertain')),
    reason TEXT,
    exit_code INTEGER,
    scope_verified INTEGER NOT NULL DEFAULT 0 CHECK (scope_verified IN (0,1))
, reported_model TEXT);
CREATE TABLE provider_session (
    grant_id INTEGER PRIMARY KEY REFERENCES agent_grant(id),
    provider TEXT NOT NULL,
    profile_revision TEXT NOT NULL,
    cli_version TEXT NOT NULL,
    session_id TEXT NOT NULL,
    UNIQUE(provider,session_id)
);
CREATE TABLE race_decision (
    id INTEGER PRIMARY KEY,
    group_id INTEGER NOT NULL UNIQUE REFERENCES race_group(id),
    status TEXT NOT NULL CHECK(status IN (
        'winner_selected','abstained','provider_unavailable','provider_error'
    )),
    winning_task_id INTEGER REFERENCES task(id),
    winning_report_id INTEGER REFERENCES report(id),
    winning_commit_oid TEXT,
    verdict TEXT NOT NULL,
    confidence REAL NOT NULL,
    evidence_sufficient_prob REAL NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    recommendation TEXT NOT NULL,
    summary_json TEXT NOT NULL CHECK(json_valid(summary_json)),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK(status<>'winner_selected' OR winning_task_id IS NOT NULL)
);
CREATE TABLE race_group (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES automation_run(id),
    generation TEXT NOT NULL REFERENCES history(generation),
    name TEXT NOT NULL,
    scope_json TEXT NOT NULL CHECK(json_valid(scope_json)),
    criteria_json TEXT NOT NULL CHECK(json_valid(criteria_json)),
    state TEXT NOT NULL DEFAULT 'open'
        CHECK(state IN ('open','judged','needs_supervisor','cancelled')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE TABLE race_member (
    group_id INTEGER NOT NULL REFERENCES race_group(id),
    task_id INTEGER NOT NULL REFERENCES task(id),
    task_rev INTEGER NOT NULL CHECK(task_rev>0),
    label TEXT NOT NULL,
    PRIMARY KEY(group_id, task_id),
    UNIQUE(group_id, label)
);
CREATE TABLE receipt (
    actor TEXT NOT NULL,
    request_id TEXT NOT NULL,
    command TEXT NOT NULL,
    reply TEXT NOT NULL,
    PRIMARY KEY (actor,request_id)
);
CREATE TABLE recovery_bundle_source (
    generation TEXT PRIMARY KEY REFERENCES history(generation),
    manifest_sha256 TEXT NOT NULL CHECK(length(manifest_sha256)=64)
) WITHOUT ROWID;
CREATE TABLE recovery_hold (
  generation TEXT NOT NULL REFERENCES history(generation),
  kind TEXT NOT NULL CHECK(kind IN ('worktree','repository','attempt','provider_run')),
  subject_id INTEGER NOT NULL,
  reason TEXT NOT NULL,
  PRIMARY KEY(generation,kind,subject_id)
) WITHOUT ROWID;
CREATE TABLE recovery_review (
  generation TEXT PRIMARY KEY REFERENCES history(generation),
  acknowledged_by TEXT NOT NULL,
  reason TEXT NOT NULL,
  inventory TEXT NOT NULL,
  recorded_at INTEGER NOT NULL DEFAULT (unixepoch())
, storage_contract INTEGER NOT NULL DEFAULT 0);
CREATE TABLE report (
    id INTEGER PRIMARY KEY,
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    kind TEXT NOT NULL CHECK (kind IN ('progress','blocked','final')),
    summary TEXT NOT NULL
);
CREATE TABLE report_candidate (
    report_id INTEGER PRIMARY KEY NOT NULL,
    attempt_id INTEGER NOT NULL,
    generation TEXT NOT NULL,
    worktree_id INTEGER NOT NULL,
    commit_oid TEXT,
    FOREIGN KEY(report_id,attempt_id) REFERENCES report(id,attempt_id),
    FOREIGN KEY(attempt_id,generation) REFERENCES attempt_identity(attempt_id,origin_generation)
);
CREATE TABLE report_rejection (
    report_id INTEGER PRIMARY KEY REFERENCES report(id),
    reason TEXT NOT NULL
);
CREATE TABLE report_structured_output (
    report_id INTEGER PRIMARY KEY REFERENCES report(id),
    contract TEXT NOT NULL,
    status TEXT NOT NULL,
    payload TEXT NOT NULL CHECK(json_valid(payload))
);
CREATE TABLE review (
    report_id INTEGER PRIMARY KEY REFERENCES report(id)
);
CREATE TABLE review_verification (
    report_id INTEGER PRIMARY KEY NOT NULL REFERENCES review(report_id),
    attempt_id INTEGER NOT NULL,
    operation_id TEXT NOT NULL REFERENCES verification_evidence(operation_id),
    FOREIGN KEY(report_id,attempt_id) REFERENCES report(id,attempt_id),
    FOREIGN KEY(operation_id,attempt_id) REFERENCES verification_seal(operation_id,attempt_id)
);
CREATE TABLE run_identity (
  run_id INTEGER PRIMARY KEY REFERENCES provider_run(id),
  stable_id TEXT NOT NULL UNIQUE,
  origin_generation TEXT NOT NULL REFERENCES history(generation),
  grant_id INTEGER NOT NULL,
  FOREIGN KEY(grant_id,origin_generation) REFERENCES grant_identity(grant_id,origin_generation)
);
CREATE TABLE scheduler_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    worker_capacity INTEGER NOT NULL DEFAULT 1 CHECK (worker_capacity >= 1),
    paused INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    max_fan_out INTEGER NOT NULL DEFAULT 8 CHECK (max_fan_out >= 1)
);
CREATE TABLE storage_policy (
    id INTEGER PRIMARY KEY CHECK(id=1),
    command_key_budget INTEGER CHECK(command_key_budget>=1),
    free_space_floor INTEGER CHECK(free_space_floor>=1),
    command_key_bytes INTEGER NOT NULL CHECK(command_key_bytes>=0)
);
CREATE TABLE "supervisor_continuation" (
    id INTEGER PRIMARY KEY,
    generation TEXT NOT NULL REFERENCES history(generation),
    objective_id INTEGER NOT NULL DEFAULT 1 REFERENCES objective(id) CHECK(objective_id=1),
    event_seq INTEGER NOT NULL CHECK(event_seq>0),
    kind TEXT NOT NULL,
    disposition TEXT NOT NULL,
    report_id INTEGER,
    proposal_id INTEGER REFERENCES completion_proposal(id),
    attempt_id INTEGER,
    task_id INTEGER,
    task_rev INTEGER,
    candidate_oid TEXT,
    operation_id TEXT,
    verification_outcome TEXT,
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK(state IN ('pending','claimed','consumed','superseded','held')),
    claim_id INTEGER REFERENCES supervisor_continuation(id),
    run_id INTEGER REFERENCES provider_run(id),
    through_event_seq INTEGER,
    intervention_id INTEGER UNIQUE REFERENCES intervention(id),
    integration_id INTEGER REFERENCES automation_integration(id),
    CHECK ((state IN ('pending','superseded') AND claim_id IS NULL AND run_id IS NULL AND through_event_seq IS NULL)
        OR (state IN ('claimed','held','consumed') AND claim_id IS NOT NULL AND run_id IS NOT NULL
            AND through_event_seq IS NOT NULL AND through_event_seq>=event_seq)),
    UNIQUE(generation,event_seq),
    FOREIGN KEY(operation_id,attempt_id) REFERENCES verification_seal(operation_id,attempt_id),
    FOREIGN KEY(report_id,attempt_id) REFERENCES report(id,attempt_id),
    FOREIGN KEY(attempt_id,task_id,task_rev) REFERENCES attempt(id,task_id,task_rev),
    CHECK (
        (intervention_id IS NULL AND integration_id IS NULL AND report_id IS NOT NULL AND proposal_id IS NULL AND attempt_id IS NOT NULL
            AND task_id IS NOT NULL AND task_rev IS NOT NULL)
        OR (report_id IS NULL AND integration_id IS NULL AND ((proposal_id IS NOT NULL) <> (intervention_id IS NOT NULL)) AND attempt_id IS NULL
            AND task_id IS NULL AND task_rev IS NULL AND candidate_oid IS NULL)
        OR (kind='assignment.ended_without_report' AND report_id IS NULL AND proposal_id IS NULL
            AND intervention_id IS NULL AND integration_id IS NULL AND attempt_id IS NOT NULL AND task_id IS NOT NULL
            AND task_rev IS NOT NULL AND candidate_oid IS NULL AND operation_id IS NULL
            AND verification_outcome IS NULL)
        OR (kind='integration.settled' AND report_id IS NULL AND proposal_id IS NULL
            AND intervention_id IS NULL AND integration_id IS NOT NULL AND attempt_id IS NULL
            AND task_id IS NULL AND task_rev IS NULL AND operation_id IS NOT NULL
            AND verification_outcome IS NOT NULL)
    ),
    CHECK (
        (kind='git.operation_settled' AND disposition IN ('verified','failed','inconclusive')
            AND report_id IS NOT NULL AND operation_id IS NOT NULL
            AND verification_outcome IS NOT NULL AND candidate_oid IS NOT NULL)
        OR (kind='integration.settled' AND disposition IN ('passed','failed','conflict')
            AND integration_id IS NOT NULL AND operation_id IS NOT NULL
            AND verification_outcome IS NOT NULL)
        OR (kind='report.submitted' AND disposition='reported'
            AND report_id IS NOT NULL AND operation_id IS NULL AND verification_outcome IS NULL
            AND candidate_oid IS NULL)
        OR (kind='assignment.ended_without_report' AND disposition IN ('failed','cancelled')
            AND report_id IS NULL AND attempt_id IS NOT NULL AND task_id IS NOT NULL AND task_rev IS NOT NULL
            AND operation_id IS NULL AND verification_outcome IS NULL AND candidate_oid IS NULL)
        OR (kind='review.rejected' AND disposition='rejected'
            AND report_id IS NOT NULL AND operation_id IS NULL AND verification_outcome IS NULL)
        OR (kind='intervention.answered' AND disposition='answered'
            AND intervention_id IS NOT NULL AND operation_id IS NULL AND verification_outcome IS NULL)
        OR (kind='objective.changes_requested' AND disposition='changes_requested'
            AND proposal_id IS NOT NULL AND operation_id IS NULL AND verification_outcome IS NULL)
    )
);
CREATE TABLE "task" (
    id INTEGER PRIMARY KEY,
    objective_id INTEGER NOT NULL REFERENCES objective(id),
    revision INTEGER NOT NULL DEFAULT 1,
    brief TEXT NOT NULL,
    criterion TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('ready','queued','active','reported','accepted','failed','cancelled'))
, profile_id TEXT REFERENCES agent_profile(id));
CREATE TABLE "task_dependency" (
    task_id INTEGER NOT NULL REFERENCES task(id),
    depends_on_task_id INTEGER NOT NULL REFERENCES task(id),
    required_rev INTEGER NOT NULL DEFAULT 1,
    kind TEXT NOT NULL DEFAULT 'accepted' CHECK(kind IN ('accepted','reported','candidate_verified')),
    PRIMARY KEY(task_id,depends_on_task_id),
    CHECK(task_id<>depends_on_task_id)
);
CREATE TABLE task_follow_up (
    task_id INTEGER PRIMARY KEY REFERENCES task(id),
    source_report_id INTEGER NOT NULL UNIQUE REFERENCES report(id),
    reason TEXT NOT NULL
);
CREATE TABLE task_group (
    id INTEGER PRIMARY KEY,
    objective_id INTEGER NOT NULL REFERENCES objective(id),
    name TEXT NOT NULL,
    max_tasks INTEGER NOT NULL CHECK (max_tasks >= 1)
);
CREATE TABLE task_group_member (
    group_id INTEGER NOT NULL REFERENCES task_group(id),
    task_id INTEGER NOT NULL REFERENCES task(id),
    required INTEGER NOT NULL DEFAULT 1 CHECK (required IN (0, 1)),
    PRIMARY KEY (group_id, task_id)
);
CREATE TABLE verification_evidence (
    operation_id TEXT PRIMARY KEY NOT NULL REFERENCES verification_seal(operation_id),
    execution_instance TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome IN (
        'scope_only','passed','failed','signaled','timed_out','cancelled',
        'input_modified','evidence_incomplete','resource_limit_exceeded','infrastructure_failure'
    )),
    exit_code INTEGER,
    artifact_sha256 TEXT NOT NULL CHECK(length(artifact_sha256)=64),
    artifact_bytes INTEGER NOT NULL CHECK(artifact_bytes BETWEEN 1 AND 32768),
    content_type TEXT NOT NULL DEFAULT 'application/vnd.orchestration.verification+json'
        CHECK(content_type='application/vnd.orchestration.verification+json'),
    retention TEXT NOT NULL DEFAULT 'retained' CHECK(retention='retained'),
    CHECK (outcome<>'passed' OR (exit_code IS NOT NULL AND exit_code=0))
);
CREATE TABLE verification_seal (
    operation_id TEXT PRIMARY KEY NOT NULL,
    worktree_id INTEGER NOT NULL,
    generation TEXT NOT NULL,
    resource_epoch INTEGER NOT NULL,
    attempt_id INTEGER,
    task_id INTEGER,
    task_rev INTEGER,
    base_oid TEXT NOT NULL,
    commit_oid TEXT NOT NULL,
    tree_oid TEXT NOT NULL,
    profile TEXT NOT NULL CHECK(json_valid(profile)),
    FOREIGN KEY(operation_id,worktree_id,generation,resource_epoch)
        REFERENCES git_operation(operation_id,worktree_id,generation,expected_epoch),
    FOREIGN KEY(attempt_id,generation) REFERENCES attempt_identity(attempt_id,origin_generation),
    FOREIGN KEY(attempt_id,task_id,task_rev) REFERENCES attempt(id,task_id,task_rev),
    CHECK((attempt_id IS NULL AND task_id IS NULL AND task_rev IS NULL)
       OR (attempt_id IS NOT NULL AND task_id IS NOT NULL AND task_rev IS NOT NULL))
);
CREATE TABLE worker_role_revision (
    generation TEXT NOT NULL REFERENCES history(generation),
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision>0),
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    instructions TEXT NOT NULL,
    scope TEXT NOT NULL CHECK(json_valid(scope)),
    worker_profile_ids TEXT NOT NULL CHECK(json_type(worker_profile_ids)='array'),
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1)), output_contract TEXT NOT NULL DEFAULT 'general', capabilities TEXT NOT NULL DEFAULT '[]' CHECK(json_type(capabilities)='array'),
    PRIMARY KEY(generation,id,revision)
);
CREATE TABLE worker_role_seed (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    instructions TEXT NOT NULL,
    scope TEXT NOT NULL CHECK(json_valid(scope))
);

-- === Indexes ===
CREATE INDEX attempt_by_task ON attempt(task_id,id DESC);
CREATE INDEX automation_integration_by_run_outcome
    ON automation_integration(run_id, outcome);
CREATE INDEX automation_supervisor_run_by_run ON automation_supervisor_run(automation_run_id);
CREATE INDEX automation_task_revision_by_run ON automation_task_revision(run_id,task_id,task_rev);
CREATE INDEX event_by_generation ON event(generation,seq);
CREATE UNIQUE INDEX git_operation_verification_owner
    ON git_operation(operation_id,worktree_id,generation,expected_epoch);
CREATE INDEX idx_git_delivery_attempt ON git_delivery(attempt_id, report_id);
CREATE INDEX idx_git_delivery_worktree ON git_delivery(worktree_id, effect_state);
CREATE INDEX idx_git_worktree_attempt ON git_worktree(attempt_id);
CREATE INDEX idx_git_worktree_repo_state ON git_worktree(repo_id, state);
CREATE INDEX inbox_unacknowledged ON inbox(id) WHERE ack=0;
CREATE INDEX judgment_audit_by_attempt ON judgment_audit(attempt_id,id);
CREATE UNIQUE INDEX one_active_wait_per_attempt ON handoff_wait(attempt_id)
    WHERE state = 'waiting';
CREATE UNIQUE INDEX one_completed_objective ON completion_decision(disposition)
    WHERE disposition='approved';
CREATE UNIQUE INDEX one_final ON report (attempt_id) WHERE kind='final';
CREATE UNIQUE INDEX one_live_attempt_per_task ON attempt(task_id)
    WHERE state IN ('queued','active','cancelling');
CREATE UNIQUE INDEX one_live_supervisor_provider ON provider_run (role)
    WHERE role = 'supervisor' AND state IN ('requested','starting','ready','stopping','uncertain');
CREATE UNIQUE INDEX one_live_worktree ON attempt(worktree_path)
    WHERE state IN ('queued','active','cancelling') AND worktree_path IS NOT NULL;
CREATE UNIQUE INDEX one_review_source ON task_dependency(task_id) WHERE kind='candidate_verified';
CREATE UNIQUE INDEX one_supervisor_grant ON agent_grant(objective_id)
    WHERE role = 'supervisor' AND revoked = 0;
CREATE UNIQUE INDEX one_visible_history ON history((1)) WHERE mode<>'historical';
CREATE UNIQUE INDEX one_worker_grant ON agent_grant(attempt_id)
    WHERE role = 'worker' AND revoked = 0;
CREATE INDEX race_group_by_run_state ON race_group(run_id, state);
CREATE INDEX race_member_by_task ON race_member(task_id);
CREATE INDEX recipient_inbox ON inbox (recipient,id);
CREATE INDEX reply_expiration ON command_reply(expires_after) WHERE expires_after IS NOT NULL;
CREATE UNIQUE INDEX report_verification_owner ON report(id,attempt_id);
CREATE UNIQUE INDEX seal_verification_owner ON verification_seal(operation_id,attempt_id);
CREATE INDEX supervisor_continuation_pending ON supervisor_continuation(generation,id)
    WHERE state='pending';
CREATE INDEX supervisor_continuation_run ON supervisor_continuation(run_id) WHERE state='claimed';
CREATE UNIQUE INDEX verification_attempt_revision ON attempt(id,task_id,task_rev);
CREATE UNIQUE INDEX worktree_repo_owner ON git_worktree(id,repo_id);

-- === Views ===
CREATE VIEW automatic_unstarted_grant AS
SELECT g.id AS grant_id FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
JOIN automation_run ar ON ar.objective_id=g.objective_id
JOIN history h ON h.generation=ar.generation AND h.mode='active' AND h.recovery_id IS NULL
JOIN run_identity i ON i.run_id=r.id AND i.origin_generation=h.generation
WHERE r.state='requested' AND r.provider IN ('omp','codex','antigravity','claude') AND g.revoked=0 AND
 (EXISTS(SELECT 1 FROM automation_supervisor_run s WHERE s.provider_run_id=r.id AND s.automation_run_id=ar.id)
 OR EXISTS(SELECT 1 FROM attempt a JOIN automation_task_revision t ON t.task_id=a.task_id AND t.task_rev=a.task_rev
 JOIN effect e ON e.attempt_id=a.id AND e.state='pending'
 WHERE a.id=g.attempt_id AND t.run_id=ar.id AND a.state='queued' AND a.cancel_requested=0));
CREATE VIEW automation_verified_candidate AS
SELECT d.task_id AS reviewer_task,rt.revision AS reviewer_rev,
       a.task_id,a.task_rev,a.id AS attempt_id,c.report_id,c.commit_oid AS candidate_oid,
       s.operation_id,s.generation,s.base_oid,p.revision AS policy_revision,ar.scope
FROM task_dependency d
JOIN task rt ON rt.id=d.task_id
JOIN automation_task_revision rr ON rr.task_id=rt.id AND rr.task_rev=rt.revision
  AND json_extract(rr.scope,'$.kind')='read_only'
JOIN automation_run u ON u.id=rr.run_id AND u.objective_id=rt.objective_id
JOIN history h ON h.generation=u.generation AND h.mode='active' AND h.recovery_id IS NULL
JOIN automation_policy p ON p.generation=u.generation AND p.revision=u.policy_revision
JOIN task t ON t.id=d.depends_on_task_id AND t.revision=d.required_rev
  AND t.objective_id=u.objective_id AND t.state IN ('reported','accepted')
JOIN automation_task_revision ar ON ar.task_id=t.id AND ar.task_rev=t.revision AND ar.run_id=u.id
  AND json_extract(ar.scope,'$.kind')='worktree'
JOIN attempt a ON a.task_id=t.id AND a.task_rev=t.revision AND a.scope_kind='worktree'
  AND a.state='reported' AND a.cancel_requested=0
JOIN delegation l ON l.attempt_id=a.id
JOIN report r ON r.id=l.final_report_id AND r.attempt_id=a.id AND r.kind='final'
JOIN report_candidate c ON c.report_id=r.id AND c.attempt_id=a.id AND c.generation=u.generation
JOIN automatic_verification v ON v.report_id=c.report_id
  AND json_extract(v.profile,'$.argv')=json_extract(u.verifier_snapshot,'$.test_argv')
  AND json_extract(v.profile,'$.timeout_ms')=json_extract(u.verifier_snapshot,'$.timeout_ms')
JOIN git_worktree w ON w.id=c.worktree_id AND w.attempt_id=a.id AND w.repo_id=p.repo_id
  AND w.candidate_oid=c.commit_oid AND w.base_oid=u.base_oid AND w.state IN ('verified','retained')
JOIN managed_worktree m ON m.worktree_id=w.id AND m.phase='usable'
  AND m.owner_generation=u.generation AND m.owner_attempt_id=a.id
JOIN verification_seal s ON s.operation_id=(
    SELECT vs.operation_id FROM verification_seal vs JOIN git_operation o USING(operation_id)
    WHERE vs.task_id=t.id AND vs.task_rev=t.revision AND vs.attempt_id=a.id
      AND vs.worktree_id=w.id AND vs.generation=u.generation AND vs.base_oid=u.base_oid
      AND vs.commit_oid=c.commit_oid AND vs.profile=v.profile AND o.kind='verify'
    ORDER BY vs.resource_epoch DESC,o.rowid DESC LIMIT 1)
JOIN git_operation op ON op.operation_id=s.operation_id AND op.phase='applied'
JOIN verification_evidence e ON e.operation_id=s.operation_id AND e.outcome='passed'
JOIN agent_grant g ON g.attempt_id=a.id AND g.task_rev=t.revision AND g.revoked=1
JOIN provider_run pr ON pr.grant_id=g.id AND pr.provider IN ('omp','codex','antigravity','claude') AND pr.role='worker'
  AND pr.state='exited' AND pr.reason='process_exited' AND pr.scope_verified=1 AND pr.exit_code=0
JOIN run_identity i ON i.run_id=pr.id AND i.origin_generation=u.generation
WHERE d.kind='candidate_verified'
  AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id)
  AND NOT EXISTS(SELECT 1 FROM attempt newer WHERE newer.task_id=t.id AND newer.id>a.id);
CREATE VIEW intervention_owner AS
SELECT g.id AS grant_id,h.generation,g.objective_id,r.id AS run_id,g.attempt_id,a.task_id,g.task_rev
FROM agent_grant g JOIN grant_identity gi ON gi.grant_id=g.id AND gi.attempt_id IS g.attempt_id
JOIN history h ON h.generation=gi.origin_generation AND h.mode='active' AND h.recovery_id IS NULL
LEFT JOIN attempt a ON a.id=g.attempt_id
LEFT JOIN attempt_identity ai ON ai.attempt_id=a.id
LEFT JOIN task t ON t.id=a.task_id
LEFT JOIN provider_run r ON r.grant_id=g.id
LEFT JOIN run_identity ri ON ri.run_id=r.id
LEFT JOIN provider_session s ON s.grant_id=g.id
WHERE g.revoked=0 AND NOT EXISTS(SELECT 1 FROM completion_decision WHERE disposition='approved')
AND (g.role='supervisor' OR (a.state='active' AND a.cancel_requested=0 AND a.task_rev=g.task_rev
    AND t.revision=g.task_rev AND t.objective_id=g.objective_id AND ai.origin_generation=h.generation))
AND (r.id IS NULL OR (r.state='ready' AND r.role=g.role AND ri.grant_id=g.id
    AND ri.origin_generation=h.generation AND s.provider=r.provider AND s.profile_revision=r.profile_revision));
CREATE VIEW intervention_status AS
SELECT i.*, CASE WHEN i.reason_code IS NOT NULL THEN 'blocked'
    WHEN i.choice_id IS NOT NULL THEN 'answered'
    WHEN i.expires_at<=unixepoch() THEN 'expired'
    WHEN o.grant_id IS NULL THEN 'stale'
    ELSE 'pending' END AS status
FROM intervention i LEFT JOIN intervention_owner o ON o.grant_id=i.grant_id AND o.generation=i.generation
    AND o.objective_id=i.objective_id AND o.run_id IS i.run_id AND o.attempt_id IS i.attempt_id
    AND o.task_id IS i.task_id AND o.task_rev IS i.task_rev;
CREATE VIEW managed_writer_ready AS
SELECT w.id,w.repo_id,w.attempt_id,w.worktree_path,w.work_scope,
       m.resource_id,m.registration_identity,m.repo_identity
FROM git_worktree w JOIN managed_worktree m ON m.worktree_id=w.id
JOIN history h ON h.generation=m.owner_generation AND h.mode='active'
WHERE w.attempt_id=m.owner_attempt_id AND m.phase='usable'
  AND NOT EXISTS(SELECT 1 FROM git_repo_fence f
      JOIN git_operation o ON o.operation_id=f.operation_id
      WHERE f.repo_id=w.repo_id AND
         (o.worktree_id=w.id OR o.phase IN ('unresolved','abandoned')));

-- === Triggers ===
CREATE TRIGGER attempt_record_immutable BEFORE UPDATE OF id,task_id,task_rev ON attempt
BEGIN SELECT RAISE(ABORT,'attempt assignment identity is immutable'); END;
CREATE TRIGGER attempt_stable_immutable BEFORE UPDATE ON attempt_identity
BEGIN SELECT RAISE(ABORT,'attempt stable identity is immutable'); END;
CREATE TRIGGER automation_clear_task_blocker AFTER UPDATE OF state,revision ON task
WHEN NEW.state NOT IN ('ready','queued') OR NEW.revision<>OLD.revision
BEGIN DELETE FROM automation_blocker WHERE entity=NEW.id; END;
CREATE TRIGGER automation_policy_immutable
BEFORE UPDATE ON automation_policy
BEGIN SELECT RAISE(ABORT,'automation policy revision is immutable'); END;
CREATE TRIGGER automation_review_assignment_immutable BEFORE UPDATE ON automation_review_assignment
BEGIN SELECT RAISE(ABORT,'candidate binding is immutable'); END;
CREATE TRIGGER automation_review_verdict_immutable BEFORE UPDATE ON automation_review_verdict
BEGIN SELECT RAISE(ABORT,'review verdict is immutable'); END;
CREATE TRIGGER automation_run_context_immutable
BEFORE UPDATE OF id,generation,objective_id,policy_revision,base_oid,
    profile_snapshots,verifier_snapshot,runtime_snapshot ON automation_run
BEGIN SELECT RAISE(ABORT,'automation Run context is immutable'); END;
CREATE TRIGGER automation_supervisor_run_immutable BEFORE UPDATE ON automation_supervisor_run
BEGIN SELECT RAISE(ABORT,'automatic Supervisor run binding is immutable'); END;
CREATE TRIGGER automation_supervisor_run_owner BEFORE INSERT ON automation_supervisor_run
WHEN NOT EXISTS (
    SELECT 1 FROM automation_run ar
    JOIN provider_run pr ON pr.id=NEW.provider_run_id AND pr.provider IN ('omp','codex','antigravity','claude') AND pr.role='supervisor'
    JOIN run_identity ri ON ri.run_id=pr.id AND ri.origin_generation=ar.generation
    JOIN agent_grant g ON g.id=pr.grant_id AND g.objective_id=ar.objective_id
    JOIN history h ON h.generation=ar.generation AND h.mode='active'
    WHERE ar.id=NEW.automation_run_id AND g.role='supervisor' AND g.revoked=0
      AND pr.state IN ('requested','starting','ready')
)
BEGIN SELECT RAISE(ABORT,'automatic Supervisor must belong to the current Run and history'); END;
CREATE TRIGGER automation_task_lineage_immutable BEFORE UPDATE ON automation_task_lineage
BEGIN SELECT RAISE(ABORT,'automatic task lineage is immutable'); END;
CREATE TRIGGER automation_task_revision_immutable BEFORE UPDATE ON automation_task_revision
BEGIN SELECT RAISE(ABORT,'automatic task revision snapshot is immutable'); END;
CREATE TRIGGER command_key_immutable BEFORE UPDATE ON command_key
BEGIN SELECT RAISE(ABORT,'command identity is immutable'); END;
CREATE TRIGGER command_key_no_delete BEFORE DELETE ON command_key
BEGIN SELECT RAISE(ABORT,'command identity is retained'); END;
CREATE TRIGGER delivery_verification_immutable BEFORE UPDATE ON delivery_verification
BEGIN SELECT RAISE(ABORT,'delivery evidence binding is immutable'); END;
CREATE TRIGGER delivery_verification_owner BEFORE INSERT ON delivery_verification
WHEN NOT EXISTS (
    SELECT 1 FROM git_delivery d JOIN verification_seal s ON s.operation_id=NEW.operation_id
    JOIN git_operation o USING(operation_id) JOIN verification_evidence e USING(operation_id)
    WHERE d.id=NEW.delivery_id AND d.worktree_id=s.worktree_id AND d.attempt_id=s.attempt_id
       AND d.candidate_oid=s.commit_oid AND o.kind='combine' AND o.phase IN ('claimed','unresolved')
       AND json_extract(o.plan,'$.action.combine.delivery')=d.id
       AND e.outcome IN ('passed','scope_only')
)
BEGIN SELECT RAISE(ABORT,'combined evidence does not bind to its reviewed delivery'); END;
CREATE TRIGGER effect_native_provider_immutable
BEFORE UPDATE OF native_provider ON effect
WHEN NEW.native_provider IS NOT OLD.native_provider
BEGIN
    SELECT RAISE(ABORT, 'assignment provider is immutable');
END;
CREATE TRIGGER event_current_cursor BEFORE INSERT ON event
WHEN NOT EXISTS (
  SELECT 1 FROM journal_cursor c JOIN history h USING (generation)
  WHERE c.generation=NEW.generation AND h.mode<>'historical' AND c.high_seq=NEW.seq
)
BEGIN SELECT RAISE(ABORT,'event must use current allocated cursor'); END;
CREATE TRIGGER git_fence_immutable BEFORE UPDATE ON git_repo_fence
BEGIN SELECT RAISE(ABORT,'Git fence owner is immutable'); END;
CREATE TRIGGER git_fence_release BEFORE DELETE ON git_repo_fence
WHEN NOT EXISTS(SELECT 1 FROM git_operation WHERE operation_id=OLD.operation_id AND phase IN ('applied','absent'))
BEGIN SELECT RAISE(ABORT,'unknown outcomes retain repository fence'); END;
CREATE TRIGGER git_operation_immutable BEFORE UPDATE OF repo_id,worktree_id,generation,principal,request_id,expected_epoch,kind,plan ON git_operation
BEGIN SELECT RAISE(ABORT,'Git operation identity is immutable'); END;
CREATE TRIGGER git_operation_transition BEFORE UPDATE OF phase ON git_operation
WHEN NOT (
    (OLD.phase='planned' AND NEW.phase IN ('claimed','abandoned')) OR
    (OLD.phase='claimed' AND NEW.phase IN ('applied','absent','unresolved')) OR
    (OLD.phase='unresolved' AND NEW.phase IN ('applied','absent','abandoned'))
)
BEGIN SELECT RAISE(ABORT,'invalid Git operation transition'); END;
CREATE TRIGGER grant_history_immutable BEFORE UPDATE ON grant_identity
BEGIN SELECT RAISE(ABORT,'grant history is immutable'); END;
CREATE TRIGGER grant_no_revival BEFORE UPDATE OF revoked ON agent_grant
WHEN OLD.revoked=1 AND NEW.revoked=0
BEGIN SELECT RAISE(ABORT,'a revoked grant cannot be revived'); END;
CREATE TRIGGER grant_scope_immutable BEFORE UPDATE OF attempt_id,task_rev,objective_id,role,token ON agent_grant
BEGIN SELECT RAISE(ABORT,'grant scope is immutable'); END;
CREATE TRIGGER identity_attempt AFTER INSERT ON attempt
BEGIN
  INSERT INTO attempt_identity SELECT NEW.id,lower(hex(randomblob(16))),generation
  FROM history WHERE mode<>'historical';
END;
CREATE TRIGGER identity_grant AFTER INSERT ON agent_grant
BEGIN
  INSERT INTO grant_identity SELECT NEW.id,generation,NEW.attempt_id
  FROM history WHERE mode<>'historical';
END;
CREATE TRIGGER identity_run AFTER INSERT ON provider_run
BEGIN
  INSERT INTO run_identity SELECT NEW.id,lower(hex(randomblob(16))),generation,NEW.grant_id
  FROM history WHERE mode<>'historical';
END;
CREATE TRIGGER journal_no_rollback BEFORE UPDATE ON journal_cursor
WHEN NEW.high_seq<OLD.high_seq OR NEW.retained_after<OLD.retained_after
BEGIN SELECT RAISE(ABORT,'journal cursor cannot regress'); END;
CREATE TRIGGER judgment_audit_immutable
BEFORE UPDATE ON judgment_audit
BEGIN SELECT RAISE(ABORT,'judgment audit record is immutable'); END;
CREATE TRIGGER keep_live_git_reply BEFORE DELETE ON command_reply
WHEN EXISTS (
    SELECT 1 FROM git_operation o WHERE (o.generation,o.principal,o.request_id)=
        (OLD.generation,OLD.principal,OLD.request_id)
    AND (o.phase IN ('planned','claimed','unresolved') OR EXISTS
        (SELECT 1 FROM git_repo_fence f WHERE f.operation_id=o.operation_id))
)
BEGIN SELECT RAISE(ABORT,'operation requires its command reply'); END;
CREATE TRIGGER provider_profile_immutable
BEFORE UPDATE OF profile_revision ON provider_run
WHEN NEW.profile_revision IS NOT OLD.profile_revision
BEGIN
    SELECT RAISE(ABORT, 'provider run profile is immutable');
END;
CREATE TRIGGER report_acceptance_excludes_rejection BEFORE INSERT ON review
WHEN EXISTS (SELECT 1 FROM report_rejection WHERE report_id=NEW.report_id)
BEGIN SELECT RAISE(ABORT,'report already rejected'); END;
CREATE TRIGGER report_candidate_immutable BEFORE UPDATE ON report_candidate
BEGIN SELECT RAISE(ABORT,'report candidate is immutable'); END;
CREATE TRIGGER report_candidate_owner BEFORE INSERT ON report_candidate
WHEN NOT EXISTS (
    SELECT 1 FROM managed_worktree m JOIN git_worktree w ON w.id=m.worktree_id
    JOIN history h ON h.generation=m.owner_generation AND h.mode='active'
    WHERE m.worktree_id=NEW.worktree_id AND m.owner_attempt_id=NEW.attempt_id
       AND w.candidate_oid IS NEW.commit_oid AND m.owner_generation=NEW.generation
)
BEGIN SELECT RAISE(ABORT,'invalid report candidate ownership'); END;
CREATE TRIGGER report_rejection_excludes_acceptance BEFORE INSERT ON report_rejection
WHEN EXISTS (SELECT 1 FROM review WHERE report_id=NEW.report_id)
BEGIN SELECT RAISE(ABORT,'report already accepted'); END;
CREATE TRIGGER report_structured_output_immutable
BEFORE UPDATE ON report_structured_output
BEGIN SELECT RAISE(ABORT,'report structured output is immutable'); END;
CREATE TRIGGER resource_epoch_monotonic BEFORE UPDATE OF fencing_epoch ON managed_worktree
WHEN NEW.fencing_epoch < OLD.fencing_epoch
BEGIN SELECT RAISE(ABORT,'resource fencing epoch cannot regress'); END;
CREATE TRIGGER resource_identity_immutable BEFORE UPDATE OF worktree_id,repo_id,resource_id,owner_generation,owner_attempt_id ON managed_worktree
BEGIN SELECT RAISE(ABORT,'resource ownership is immutable'); END;
CREATE TRIGGER review_verification_immutable BEFORE UPDATE ON review_verification
BEGIN SELECT RAISE(ABORT,'review evidence binding is immutable'); END;
CREATE TRIGGER run_identity_immutable BEFORE UPDATE ON run_identity
BEGIN SELECT RAISE(ABORT,'run identity is immutable'); END;
CREATE TRIGGER run_owner_immutable BEFORE UPDATE OF grant_id,provider,role ON provider_run
BEGIN SELECT RAISE(ABORT,'run owner is immutable'); END;
CREATE TRIGGER storage_account_command_key AFTER INSERT ON command_key
BEGIN
    UPDATE storage_policy SET command_key_bytes=command_key_bytes+
        length(CAST(NEW.command AS BLOB))+length(NEW.generation)+length(NEW.principal)+length(NEW.request_id)
    WHERE id=1;
END;
CREATE TRIGGER storage_review_contract BEFORE INSERT ON recovery_review
WHEN NEW.storage_contract<>1
BEGIN SELECT RAISE(ABORT,'incompatible recovery review contract'); END;
CREATE TRIGGER supervisor_continuation_source_immutable
BEFORE UPDATE OF id,generation,objective_id,event_seq,kind,disposition,report_id,proposal_id,attempt_id,
    task_id,task_rev,candidate_oid,operation_id,verification_outcome,intervention_id,integration_id ON supervisor_continuation
BEGIN SELECT RAISE(ABORT,'supervisor continuation source is immutable'); END;
CREATE TRIGGER verification_evidence_claim BEFORE INSERT ON verification_evidence
WHEN NOT EXISTS (
    SELECT 1 FROM git_operation o JOIN history h ON h.generation=o.generation
    WHERE o.operation_id=NEW.operation_id AND o.claim_instance=NEW.execution_instance
      AND o.phase IN ('claimed','unresolved') AND h.mode='active'
)
BEGIN SELECT RAISE(ABORT,'verification evidence does not match current claim'); END;
CREATE TRIGGER verification_evidence_immutable BEFORE UPDATE ON verification_evidence
BEGIN SELECT RAISE(ABORT,'verification evidence is immutable'); END;
CREATE TRIGGER verification_seal_immutable BEFORE UPDATE ON verification_seal
BEGIN SELECT RAISE(ABORT,'verification seal is immutable'); END;
CREATE TRIGGER verification_seal_owner BEFORE INSERT ON verification_seal
WHEN NOT EXISTS (
    SELECT 1 FROM managed_worktree m JOIN git_operation o USING(worktree_id)
    WHERE o.operation_id=NEW.operation_id
       AND ((o.kind='verify' AND o.phase='planned') OR (o.kind IN ('combine','integrate') AND o.phase='claimed'))
       AND m.owner_generation=NEW.generation AND m.fencing_epoch=NEW.resource_epoch
       AND m.owner_attempt_id IS NEW.attempt_id
)
BEGIN SELECT RAISE(ABORT,'invalid verification resource owner'); END;
CREATE TRIGGER worker_role_revision_immutable BEFORE UPDATE ON worker_role_revision
BEGIN SELECT RAISE(ABORT,'worker role preset revision is immutable'); END;

-- === Seed data ===
INSERT INTO scheduler_config (id, worker_capacity, paused, max_fan_out) VALUES (1, 1, 0, 8);
INSERT INTO agent_profile(id,role,provider,model,reasoning_effort,capabilities,auth_mode,work_scope,max_concurrency,lifecycle_mode,enabled,admitted,external_scoped_admitted,admission_reason) VALUES
('supervisor-fake','supervisor','fake','fake-supervisor-v1',NULL,'read,delegate','none','read_only',1,'fake',1,1,0,'Offline deterministic fake supervisor'),
('worker-fake-reader','worker','fake','fake-reader-v1',NULL,'read,report','none','read_only',4,'fake',1,1,0,'Offline deterministic fake reader worker'),
('worker-fake-writer','worker','fake','fake-writer-v1',NULL,'read,write,test,report','none','worktree',4,'fake',1,1,0,'Offline deterministic fake worktree writer'),
('supervisor-codex-strong','supervisor','codex','gpt-6.2-sol','xhigh','read,delegate,fan_out,synthesize','native','read_only',1,'external_scoped',1,0,1,'Codex managed_admission disabled pending V12 credential isolation'),
('worker-omp-reader','worker','omp','default',NULL,'read,report','isolated_relay','read_only',2,'managed_offline',1,1,0,'Engine-owned isolated OMP reader verified in P1/P2'),
('worker-omp-writer','worker','omp','default',NULL,'read,write,test,report','isolated_relay','worktree',2,'managed_offline',1,0,0,'OMP worktree writer gated on isolated writable verification'),
('worker-agy-reader','worker','antigravity','default',NULL,'read,report','native','read_only',1,'external_scoped',1,0,0,'Antigravity session/new requires auth and scoped dispatch proof'),
('supervisor-claude-strong','supervisor','claude','default',NULL,'read,delegate,fan_out,synthesize','native','read_only',1,'external_scoped',1,0,0,'Claude Code live qualification required'),
('worker-claude-reader','worker','claude','default',NULL,'read,report','native','read_only',1,'external_scoped',1,0,0,'Claude Code live qualification required');
INSERT INTO history VALUES (lower(hex(randomblob(16))), lower(hex(randomblob(16))),
  lower(hex(randomblob(16))), NULL, NULL, 'active', 1);
INSERT INTO journal_cursor SELECT generation, 0, 0 FROM history;
INSERT INTO storage_policy VALUES (1, NULL, NULL, 0);
INSERT INTO worker_role_seed VALUES
('implementer','Implementer','Implement scoped changes.','Inspect the existing implementation, make the smallest changes within the assigned scope, and report the result and evidence.','{"kind":"worktree","paths":["."]}'),
('frontend','Frontend','Implement changes to user interfaces.','Follow the existing UI conventions, check relevant interactions and accessibility, and report the result and evidence.','{"kind":"worktree","paths":["."]}'),
('backend','Backend','Implement service and data changes.','Follow existing service and data contracts, consider error handling and consistency, and report the result and evidence.','{"kind":"worktree","paths":["."]}'),
('reviewer','Reviewer','Review a specific change and report findings.','Inspect the assigned change. Report actionable findings with evidence, including file and line references when available.','{"kind":"read_only"}'),
('qa','QA','Inspect verification evidence and report gaps.','Compare existing verification evidence with the acceptance criterion. Report uncovered cases and the evidence supporting each finding.','{"kind":"read_only"}'),
('documentation','Documentation','Prepare and verify documentation changes.','Check documented behavior against the source, follow existing documentation conventions, and report the changes and any remaining gaps.','{"kind":"worktree","paths":["."]}');
