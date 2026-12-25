use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::history::{self, History, HistoryId};
use crate::operator_lifecycle::{self, reject_report, report_disposition};
use crate::protocol::{
    Actor, Command, GrantScope, ProviderId, ReportKind, Request, ReviewCursor, ScopedRequest,
    failure,
};
use crate::relay_budget::RelayBudgetStatus;
use crate::scheduler::{self, ADMISSION_BLOCKER_LIMIT, AdmissionBlocker, AdmissionId};

mod pool;

pub use pool::{ConnectionPool, PooledConnection, database_file_identity};

mod dispatch;
mod fake_provider;
mod query;

pub use dispatch::dispatch_error;
use dispatch::{dispatch, validate_judge_attempt};
use fake_provider::reconcile_evidence;
pub use fake_provider::{ActivationEvidence, ActivationProvider, FakeProvider};
pub use query::objective;
use query::{add_operator_details, objective_progress, review_queue, snapshot, validate_page};

pub const SCHEMA_VERSION: u32 = 2;

#[derive(Clone)]
pub struct Engine {
    db: PathBuf,
    pool: ConnectionPool,
    offline_provider: bool,
    read_only_omp_rehearsal: bool,
    trusted_codex: bool,
    worker_launch_modes: Vec<(ProviderId, String)>,
    pub omp_relay_budget: Option<(u64, u64)>,
    pub automation_runtime: Option<crate::automation::Runtime>,
    pub automation_codex_runtime: Option<crate::automation::CodexRuntime>,
    pub automation_antigravity_runtime: Option<crate::automation::AntigravityRuntime>,
    pub automation_claude_runtime: Option<crate::automation::ClaudeRuntime>,
    pub automatic_verification: Option<crate::verification::automatic::Config>,
    pub judgment_provider: Option<std::sync::Arc<dyn crate::judgment::JudgmentProvider>>,
    pub roles_dir: Option<PathBuf>,
    restore_quarantined: bool,
    db_file: (u64, u64),
    instance_id: String,
    bound_history: Option<HistoryId>,
}

struct AdmissionEvidence {
    common: Vec<AdmissionBlocker>,
    launch_hold: Option<AdmissionBlocker>,
    omp_budget: Option<RelayBudgetStatus>,
}

#[derive(Serialize)]
struct AdmissionExplanation {
    task_rev: i64,
    stage: &'static str,
    ready: bool,
    blocker_count: usize,
    blockers: Vec<AdmissionBlocker>,
    diagnostics: Vec<AdmissionBlocker>,
}

#[derive(Serialize)]
struct SchedulerExplanation<'a> {
    history: &'a HistoryId,
    task_id: i64,
    attempt_id: Option<i64>,
    #[serde(flatten)]
    admission: AdmissionExplanation,
}

pub use caor_protocol::Rejected;

pub fn reject<T>(code: &'static str, reason: &'static str) -> Result<T> {
    caor_protocol::reject(code, reason).map_err(Into::into)
}

pub fn require(condition: bool, code: &'static str, why: &'static str) -> Result<()> {
    caor_protocol::require(condition, code, why).map_err(Into::into)
}

pub fn validate_text(text: &str) -> Result<()> {
    caor_protocol::validate_text(text).map_err(Into::into)
}

#[derive(Serialize)]
struct RoleProfile {
    id: &'static str,
    capabilities: &'static [&'static str],
    runner: RunnerProfile,
}

#[derive(Serialize)]
struct RunnerProfile {
    id: &'static str,
    provider: &'static str,
    interaction: &'static str,
}

const SUPERVISOR: RoleProfile = RoleProfile {
    id: "supervisor",
    capabilities: &["read", "delegate"],
    runner: RunnerProfile {
        id: "fake-supervisor-v1",
        provider: "fake",
        interaction: "pull",
    },
};

const WORKER: RoleProfile = RoleProfile {
    id: "reader",
    capabilities: &["read", "report"],
    runner: RunnerProfile {
        id: "fake-reader-v1",
        provider: "fake",
        interaction: "pull",
    },
};

#[derive(Serialize)]
pub struct Assignment {
    attempt_id: i64,
    stable_attempt_id: String,
    origin_generation: String,
    pub task_id: i64,
    pub task_rev: i64,
    state: String,
    pub brief: String,
    pub criterion: String,
    role: &'static str,
    runner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_provider: Option<String>,
    pub scope_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    follow_up: Option<FollowUpSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_role: Option<crate::worker_roles::RoleSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_scope: Option<crate::worker_roles::RoleScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<crate::verification::ReviewCandidate>,
}

#[derive(Serialize)]
struct FollowUpSource {
    source_report_id: i64,
    reason: String,
}

#[derive(Clone, Copy)]
enum Authority<'a> {
    Trusted(Actor),
    Grant(&'a str),
}

struct Principal {
    actor: Actor,
    namespace: String,
    attempt: Option<i64>,
    grant_id: Option<i64>,
}

impl Principal {
    fn resolve(db: &Connection, authority: Authority<'_>) -> Result<Self> {
        let Authority::Grant(token) = authority else {
            let Authority::Trusted(actor) = authority else {
                unreachable!()
            };
            return Ok(Self {
                actor,
                namespace: actor.name().into(),
                attempt: None,
                grant_id: None,
            });
        };
        require(
            token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "GRANT_DENIED",
            "grant is invalid or revoked",
        )?;
        let grant = db
            .query_row(
                "SELECT g.id,g.role,g.attempt_id FROM agent_grant g
             LEFT JOIN attempt a ON a.id=g.attempt_id
             LEFT JOIN task t ON t.id=a.task_id
             JOIN grant_identity gi ON gi.grant_id=g.id
             JOIN history h ON h.generation=gi.origin_generation AND h.mode='active'
             WHERE g.token=?1 AND g.revoked=0 AND (g.role='supervisor' OR
                 (a.state IN ('queued','active','reported') AND a.task_rev=g.task_rev
                  AND t.revision=g.task_rev AND t.objective_id=g.objective_id))",
                [token],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, role, attempt)) = grant else {
            return reject("GRANT_DENIED", "grant is invalid or revoked");
        };
        let actor = if role == "supervisor" {
            Actor::Supervisor
        } else {
            Actor::Worker
        };
        Ok(Self {
            actor,
            namespace: format!("grant:{id}"),
            attempt,
            grant_id: Some(id),
        })
    }

    fn require_native_mutation_ready(&self, db: &Connection) -> Result<()> {
        let unready: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM provider_run r
             WHERE r.grant_id=?1 AND NOT (r.state='ready' AND EXISTS(
               SELECT 1 FROM provider_session s WHERE s.grant_id=r.grant_id
                 AND s.provider=r.provider AND s.profile_revision=r.profile_revision)))",
            [self.grant_id],
            |row| row.get(0),
        )?;
        require(
            !unready,
            "PROVIDER_NOT_READY",
            "native mutation requires the bound ready session",
        )
    }

    fn check_scope(&self, db: &Connection, command: &Command) -> Result<()> {
        if command.is_operator_decision() {
            require(
                self.actor == Actor::Operator,
                "DENIED",
                if matches!(
                    command,
                    Command::AutomationPolicySet { .. }
                        | Command::AutomationRun { .. }
                        | Command::WorkerRoleUpsert(_)
                ) {
                    "automation mutations require Operator"
                } else {
                    "review and completion decisions require Operator"
                },
            )?;
        }
        if self.grant_id.is_some() && !command.is_read() {
            self.require_native_mutation_ready(db)?;
        }
        if matches!(command, Command::AutomationPlan { .. }) {
            require(
                self.actor == Actor::Supervisor,
                "DENIED",
                "automation plans require Supervisor",
            )?;
            require(
                crate::automation::supervisor_run_for_grant(db, self.grant_id)?.is_some(),
                "AUTO_SUPERVISOR_REQUIRED",
                "automation plans require a bound automatic Supervisor",
            )?;
            require(
                !external_mutation_held(db)?,
                "RECOVERY_HOLD",
                "automatic planning is held for restored history",
            )?;
        }
        let Some(attempt) = self.attempt else {
            return Ok(());
        };
        let allowed = match command {
            Command::Assignment { attempt_id } | Command::CandidateInspect{attempt_id,..} | Command::InspectResult { attempt_id } | Command::Delegation { attempt_id }
            | Command::Message { attempt_id, .. } | Command::Report { attempt_id, .. } => *attempt_id == attempt,
            Command::InterventionAsk {attempt_id,..} | Command::GitCandidateCommit { attempt_id, .. } => *attempt_id == Some(attempt),
            Command::JudgeEvaluate(_) => {
                let role_json: Option<String> = db
                    .query_row(
                        "SELECT ar.worker_role FROM attempt a
                         JOIN automation_task_revision ar ON ar.task_id=a.task_id AND ar.task_rev=a.task_rev
                         WHERE a.id=?1",
                        [attempt],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                let Some(snapshot) = crate::worker_roles::decode_role(role_json)? else {
                    return reject("DENIED", "judge.evaluate requires a pinned judge role");
                };
                snapshot
                    .capabilities
                    .contains(&crate::role_registry::RoleCapability::JudgmentTypesafe)
            }
            Command::Ack { message_id } => db.query_row(
                "SELECT EXISTS(SELECT 1 FROM inbox WHERE id=?1 AND attempt_id=?2 AND recipient='worker')",
                params![message_id, attempt], |r| r.get(0))?,
            Command::Roles | Command::Inbox { .. } | Command::Describe | Command::ReceiptGet { .. } => true,
            _ => return reject("DENIED", "operation is outside the worker grant"),
        };
        require(allowed, "NOT_FOUND", "item is outside this attempt grant")
    }
}

impl Engine {
    pub fn initialize(root: &Path) -> Result<Self> {
        let db = root.join("engine.sqlite3");
        let quarantined = root.join("restore-quarantine").try_exists()?;
        if !quarantined && !db.try_exists()? {
            File::options().write(true).create_new(true).open(&db)?;
        }
        let engine = Self {
            db_file: database_file_identity(&db)?,
            db,
            pool: std::sync::Arc::default(),
            offline_provider: false,
            read_only_omp_rehearsal: false,
            trusted_codex: false,
            worker_launch_modes: Vec::new(),
            omp_relay_budget: None,
            automation_runtime: None,
            automation_codex_runtime: None,
            automation_antigravity_runtime: None,
            automation_claude_runtime: None,
            automatic_verification: None,
            judgment_provider: None,
            roles_dir: None,
            restore_quarantined: quarantined,
            instance_id: history::opaque_id()?,
            bound_history: None,
        };
        let mut conn = engine.connect()?;
        if quarantined {
            return Ok(Self {
                pool: std::sync::Arc::default(),
                bound_history: Some(History::load(&conn)?.id),
                ..engine
            });
        }
        let before: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let bound = root.join("history-anchor.json").try_exists()?;
        anyhow::ensure!(
            bound || before == 0,
            "unbound database already carries a history; use restore to import it explicitly"
        );
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::migrate(&mut conn)?;
        let history = History::load(&conn)?;
        if !bound {
            crate::recovery::write_anchor(root, history.id.clone())?;
        }
        Ok(Self {
            pool: std::sync::Arc::default(),
            restore_quarantined: history.mode == "quarantined",
            bound_history: Some(history.id),
            ..engine
        })
    }

    pub fn migrate(conn: &mut Connection) -> Result<()> {
        conn.pragma_update(None, "foreign_keys", false)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?;
        let initialized = match version {
            0 => {
                tx.execute_batch(include_str!("../migrations/schema.sql"))?;
                tx.execute_batch(include_str!("../migrations/v2_observability.sql"))?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                true
            }
            1 => {
                tx.execute_batch(include_str!("../migrations/v2_observability.sql"))?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                true
            }
            SCHEMA_VERSION => false,
            other => bail!("unsupported SQLite schema version {other} (expected {SCHEMA_VERSION})"),
        };
        let fk_violations: Option<String> = tx
            .query_row("PRAGMA foreign_key_check", [], |r| r.get::<_, String>(0))
            .optional()?;
        if let Some(table) = fk_violations {
            bail!("foreign key check failed on table {table} during migration");
        }
        if cfg!(debug_assertions)
            && initialized
            && std::env::var("CAOR_TEST_MIGRATION_FAILURE").as_deref() == Ok("before_commit")
        {
            bail!("injected schema migration interruption before_commit");
        }
        tx.commit()?;
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok(())
    }

    pub fn state_root(&self) -> &Path {
        self.db.parent().expect("database state directory")
    }

    /// Best-effort recording of a bounded Tier 1/2 agent activity row.
    pub fn record_activity(
        &self,
        input: &crate::activity::RecordActivityInput<'_>,
    ) -> Result<Option<i64>> {
        let db = self.connect()?;
        crate::activity::record(&db, input)
    }

    pub fn history_id(&self) -> Result<HistoryId> {
        let db = self.connect()?;
        Ok(History::load(&db)?.id)
    }

    pub fn restore_quarantined(&self) -> bool {
        self.restore_quarantined
    }

    pub fn set_read_only_omp_rehearsal(&mut self, enabled: bool) {
        self.read_only_omp_rehearsal = enabled;
    }

    pub fn read_only_omp_rehearsal(&self) -> bool {
        self.read_only_omp_rehearsal
    }

    pub fn enable_offline_provider(&mut self) {
        self.offline_provider = true;
    }

    pub fn enable_trusted_codex(&mut self) {
        self.trusted_codex = true;
    }

    pub fn set_judgment_provider(
        &mut self,
        provider: std::sync::Arc<dyn crate::judgment::JudgmentProvider>,
    ) {
        self.judgment_provider = Some(provider);
    }

    pub fn set_roles_dir(&mut self, dir: PathBuf) {
        self.roles_dir = Some(dir);
    }

    pub fn role_registry(&self) -> Result<crate::role_registry::RoleRegistry> {
        crate::role_registry::RoleRegistry::load_with_dir(self.roles_dir.as_deref())
    }

    pub fn enable_worker_launch(&mut self, provider: ProviderId, mode: &str) {
        self.worker_launch_modes.push((provider, mode.into()));
    }

    pub fn connect(&self) -> Result<PooledConnection> {
        pool::checkout(
            &self.pool,
            &self.db,
            self.db_file,
            self.restore_quarantined,
            self.bound_history.as_ref(),
        )
    }

    pub fn worker_broker_grant_active(&self, token: &str, bound_attempt: Option<i64>) -> bool {
        self.connect()
            .and_then(|db| Principal::resolve(&db, Authority::Grant(token)))
            .is_ok_and(|principal| {
                principal.attempt == bound_attempt
                    && principal.actor
                        == if bound_attempt.is_some() {
                            Actor::Worker
                        } else {
                            Actor::Supervisor
                        }
            })
    }

    pub fn automatic_supervisor_history(&self, token: &str) -> Result<Option<HistoryId>> {
        let db = self.connect()?;
        let principal = Principal::resolve(&db, Authority::Grant(token))?;
        crate::automation::supervisor_run_for_grant(&db, principal.grant_id)?
            .map(|_| Ok(History::load(&db)?.id))
            .transpose()
    }

    pub fn write_worker_file<T>(
        &self,
        token: &str,
        worktree: &Path,
        write: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let principal = Principal::resolve(&tx, Authority::Grant(token))?;
        principal.require_native_mutation_ready(&tx)?;
        let attempt = principal
            .attempt
            .context("write requires a Worker attempt")?;
        let owned: String = tx
            .query_row(
                "SELECT w.worktree_path FROM managed_writer_ready w WHERE w.attempt_id=?1 AND w.worktree_path=?2",
                params![attempt,worktree.to_str().context("invalid worktree path")?],
                |r| r.get(0),
            )
            .optional()?
            .context("worktree writer fenced or no longer authorized")?;
        require(
            Path::new(&owned) == worktree,
            "DENIED",
            "worker owns another worktree",
        )?;
        // Holding the writer transaction orders this short filesystem mutation
        // against T1. SQLite cannot undo a filesystem write if the process dies.
        let result = write()?;
        tx.commit()?;
        Ok(result)
    }

    pub fn stage_git_delivery_effect(
        &self,
        delivery_id: i64,
        effect_state: &str,
        error_reason: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let worktree_id: i64 = tx.query_row(
            "SELECT worktree_id FROM git_delivery WHERE id=?1",
            [delivery_id],
            |r| r.get(0),
        )?;
        crate::git_delivery::guard_repo_for_worktree(&tx, worktree_id)?;
        tx.execute(
            "UPDATE git_delivery SET effect_state=?2, error_reason=?3, updated_at=unixepoch() WHERE id=?1",
            params![delivery_id, effect_state, error_reason],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn handle(&self, actor: Actor, request: Request, provider: &FakeProvider) -> Result<Value> {
        self.handle_from(Authority::Trusted(actor), request, provider, false)
    }

    pub fn handle_scoped(&self, call: ScopedRequest, provider: &FakeProvider) -> Result<Value> {
        self.handle_from(Authority::Grant(&call.grant), call.request, provider, false)
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn accept_operator(&self, request: Request, provider: &FakeProvider) -> Result<Value> {
        self.handle_from(Authority::Trusted(Actor::Operator), request, provider, true)
    }

    fn handle_from(
        &self,
        authority: Authority<'_>,
        request: Request,
        provider: &FakeProvider,
        accept_async: bool,
    ) -> Result<Value> {
        let id = &request.request_id;
        if request.v != 1
            || id.is_empty()
            || id.len() > 80
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Ok(failure(
                None,
                "INVALID_REQUEST",
                "expected protocol v1 and a valid request ID",
            ));
        }

        let command = &request.command;
        // Phase 1 & 2 for JudgeEvaluate: validate preconditions in a short read
        // transaction and invoke the external HTTP/LLM judge with no SQLite lock held.
        let precomputed_judgment = if let Command::JudgeEvaluate(req) = command {
            let conn = self.connect()?;
            let rtx = conn.unchecked_transaction()?;
            let principal = match Principal::resolve(&rtx, authority).and_then(|p| {
                p.check_scope(&rtx, command)?;
                Ok(p)
            }) {
                Ok(p) => p,
                Err(error) => return dispatch_error(id, error),
            };
            let current = History::load(&rtx)?;
            if self.restore_quarantined {
                return Ok(failure(
                    Some(id),
                    "RESTORE_QUARANTINED",
                    "recovery review is required",
                ));
            }
            if let Err(error) = current.validate(request.history.as_ref(), false) {
                return dispatch_error(id, error);
            }
            if !command.allowed_after_completion()
                && operator_lifecycle::objective_is_completed(&rtx)?
            {
                return Ok(failure(
                    Some(id),
                    "OBJECTIVE_COMPLETED",
                    "objective is already completed",
                ));
            }
            let encoded = serde_json::to_string(command)?;
            match history::lookup(
                &rtx,
                &current.id.generation,
                &principal.namespace,
                id,
                Some(&encoded),
            ) {
                Ok(Some(reply)) => return Ok(reply),
                Ok(None) => {}
                Err(error) => return dispatch_error(id, error),
            }
            if let Err(error) = validate_judge_attempt(&rtx, &principal) {
                return dispatch_error(id, error);
            }
            let dynamic_provider = crate::judgment::resolve_provider(self);
            let Some(provider) = dynamic_provider.as_ref() else {
                return dispatch_error(
                    id,
                    Rejected(
                        "JUDGMENT_UNCONFIGURED",
                        "TypeSafe judgment provider is not configured on this engine",
                    )
                    .into(),
                );
            };
            drop(rtx);
            drop(conn);
            match provider.evaluate(req) {
                Ok(result) => Some(result),
                Err(error) => return dispatch_error(id, error.into()),
            }
        } else {
            None
        };

        let mut conn = self.connect()?;
        let behavior = if command.is_read() {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        };
        let tx = conn.transaction_with_behavior(behavior)?;
        let principal = match Principal::resolve(&tx, authority).and_then(|principal| {
            principal.check_scope(&tx, command)?;
            Ok(principal)
        }) {
            Ok(principal) => principal,
            Err(error) => return dispatch_error(id, error),
        };
        let current = History::load(&tx)?;
        if self.restore_quarantined && !command.is_read() {
            return Ok(failure(
                Some(id),
                "RESTORE_QUARANTINED",
                "recovery review is required",
            ));
        }
        if request.history.is_none() {
            let message = match command {
                Command::AutomationPlan { .. } => Some("automation plans require current history"),
                _ if command.is_operator_decision() => {
                    Some("Operator decision requires current history")
                }
                _ => None,
            };
            if let Some(message) = message {
                return Ok(failure(Some(id), "HISTORY_REQUIRED", message));
            }
        }
        if let Err(error) = current.validate(request.history.as_ref(), command.is_read()) {
            return dispatch_error(id, error);
        }
        if accept_async && request.history.is_none() {
            return Ok(failure(
                Some(id),
                "HISTORY_REQUIRED",
                "async completion requires current history",
            ));
        }
        let generation = &current.id.generation;
        let encoded = if command.is_read() {
            String::new()
        } else {
            serde_json::to_string(command)?
        };
        if !command.is_read() {
            match history::lookup(&tx, generation, &principal.namespace, id, Some(&encoded)) {
                Ok(Some(reply)) => {
                    if accept_async
                        && reply["result"]["phase"] == "planned"
                        && reply["disposition"] != "accepted"
                    {
                        let mut response = failure(
                            Some(id),
                            "COMPLETION_MISMATCH",
                            "legacy pending operation requires inspection or same-ID legacy replay",
                        );
                        response["operation_id"] = reply["result"]["operation_id"].clone();
                        return Ok(response);
                    }
                    if !accept_async
                        && reply["disposition"] != "accepted"
                        && crate::git_operations::is_driver(command)
                        && reply["result"]["phase"] == "planned"
                        && let Some(operation) =
                            reply["result"]["operation_id"].as_str().map(str::to_owned)
                    {
                        tx.commit()?;
                        return crate::git_operations::drive(
                            self,
                            &operation,
                            &self.instance_id,
                            reply,
                        );
                    }
                    return Ok(reply);
                }
                Ok(None) => (),
                Err(error) => return dispatch_error(id, error),
            }
        }

        if !command.allowed_after_completion() && operator_lifecycle::objective_is_completed(&tx)? {
            return Ok(failure(
                Some(id),
                "OBJECTIVE_COMPLETED",
                "objective is already completed",
            ));
        }

        // Existing receipts and recovery controls are still available when
        // admission reaches the permanent command-key budget.
        if !command.is_read()
            && !matches!(
                command,
                Command::CancelAttempt { .. }
                    | Command::StopProvider { .. }
                    | Command::RevokeGrant { .. }
                    | Command::GitOperationReconcile { .. }
                    | Command::GitOperationAbandon { .. }
                    | Command::GitDeliveryReconcile { .. }
                    | Command::ReconcileObservation { .. }
                    | Command::Abandon { .. }
                    | Command::PauseScheduler { .. }
                    | Command::DetachExternalSupervisor
            )
            && let Err(error) = crate::maintenance::check_command_budget(
                &tx,
                self.state_root(),
                generation.len() + principal.namespace.len() + id.len() + encoded.len(),
            )
        {
            return dispatch_error(id, error);
        }

        if crate::git_operations::is_driver(command) {
            if matches!(
                command,
                Command::GitWorktreePrepare {
                    attempt_id: Some(_),
                    ..
                }
            ) && tx.query_row("SELECT EXISTS(SELECT 1 FROM automation_run)", [], |r| {
                r.get::<_, bool>(0)
            })? {
                return dispatch_error(
                    id,
                    Rejected(
                        "AUTO_PLAN_REQUIRED",
                        "automatic worktrees are provisioned by the scheduler",
                    )
                    .into(),
                );
            }
            if accept_async && let Err(error) = crate::git_operations::check_async_capacity(&tx) {
                return dispatch_error(id, error);
            }
            let operation = history::opaque_id()?;
            let mut accepted = json!({"v":1,"ok":true,"request_id":id,
                "result":{"phase":"planned","operation_id":operation}});
            if request.history.is_some() {
                accepted["history"] = json!(current.id);
            }
            if accept_async {
                accepted["disposition"] = json!("accepted");
            }
            history::record(
                &tx,
                generation,
                &principal.namespace,
                id,
                &encoded,
                &accepted,
            )?;
            if let Err(error) = crate::git_operations::admit(
                &tx,
                &operation,
                crate::git_operations::Admission {
                    actor: principal.actor,
                    principal: &principal.namespace,
                    request: id,
                    history: &current,
                    root: self.state_root(),
                    command,
                },
            ) {
                return dispatch_error(id, error);
            }
            crate::git_operations::failpoint("before_intent_commit")?;
            tx.commit()?;
            if accept_async {
                crate::git_operations::failpoint("async_acceptance_reply")?;
                return Ok(accepted);
            }
            return crate::git_operations::drive(self, &operation, &self.instance_id, accepted);
        }

        if matches!(
            command,
            Command::StartTrustedNative { .. } | Command::LaunchWorker { .. }
        ) && request.history.is_none()
        {
            return dispatch_error(
                id,
                Rejected(
                    "HISTORY_MISMATCH",
                    "explicit provider launch requires current history",
                )
                .into(),
            );
        }
        let result = match command {
            Command::Describe => {
                let mut capabilities = vec!["history", "receipt_lookup"];
                if current.mode == "active"
                    && !self.restore_quarantined
                    && (principal.grant_id.is_some() || principal.actor == Actor::Operator)
                    && !external_mutation_held(&tx)?
                {
                    capabilities.push("intervention_v1");
                }
                if principal.actor == Actor::Operator {
                    capabilities.extend([
                        "review_queue_v1",
                        "event_cursor",
                        "git_operation_inspection",
                        "sealed_verification_v1",
                        "operation_status",
                        "storage_status_v1",
                        "scheduler_explain_v1",
                        "recovery_attempt_get_v1",
                        "supervisor_continuation_list_v1",
                        "intervention_list_v1",
                    ]);
                    if current.mode == "active" && !self.restore_quarantined {
                        capabilities
                            .extend(["git_operation_reconciliation", "review_rejection_v1"]);
                        if !self.worker_launch_modes.is_empty() {
                            capabilities.push("operator_worker_launch_v1");
                        }
                        if ["omp", "codex", "antigravity", "claude"]
                            .iter()
                            .any(|p| self.provider_runtime_blocker(p, None).is_none())
                            && !external_mutation_held(&tx)?
                        {
                            capabilities.push("supervisor_continue_v1");
                        }
                        if self.trusted_codex {
                            capabilities.push("codex_trusted_native_v1");
                        }
                    }
                }
                Ok(json!({
                    "version":1,"history":current.id,"engine_instance":self.instance_id,
                    "legacy_writes":current.legacy_writes && !self.restore_quarantined,
                    "mode":if self.restore_quarantined {"quarantined"} else {&current.mode},
                    "capabilities":capabilities,
                    "principal":principal.namespace,"max_frame":crate::protocol::MAX_FRAME,
                    "max_command":crate::protocol::MAX_COMMAND,
                }))
            }
            Command::ReceiptGet {
                request_id,
                generation,
            } => {
                let selected = generation.as_ref().unwrap_or(&current.id.generation);
                if selected != &current.id.generation && principal.actor != Actor::Operator {
                    reject("DENIED", "historical receipt lookup requires Operator")
                } else {
                    history::lookup(&tx, selected, &principal.namespace, request_id, None).and_then(
                        |r| {
                            r.ok_or_else(|| {
                                Rejected("NOT_FOUND", "command receipt not found").into()
                            })
                        },
                    )
                }
            }
            Command::GitOperationReconcile { operation_id } => {
                if principal.actor == Actor::Operator {
                    crate::git_operations::reconcile(self.state_root(), &tx, operation_id)
                } else {
                    reject("DENIED", "Git operation reconciliation requires Operator")
                }
            }
            Command::StorageStatus => {
                if principal.actor == Actor::Operator {
                    crate::maintenance::status(&tx, self.state_root())
                } else {
                    reject("DENIED", "storage status requires Operator")
                }
            }
            Command::Events { after_seq, limit } => {
                if principal.actor != Actor::Operator {
                    reject("DENIED", "event replay requires Operator")
                } else if request.history.is_none() && !current.legacy_writes {
                    reject("HISTORY_MISMATCH", "event cursor requires current history")
                } else {
                    history::events(&tx, &current, *after_seq, *limit)
                }
            }
            Command::JudgeEvaluate(_) => {
                let Some(result) = precomputed_judgment else {
                    return dispatch_error(
                        id,
                        Rejected("UNAVAILABLE", "judge evaluation was not precomputed").into(),
                    );
                };
                validate_judge_attempt(&tx, &principal).and_then(|attempt_id| {
                    let summary_json = serde_json::to_string(&result)?;
                    tx.execute(
                        "INSERT INTO judgment_audit(attempt_id,provider,model,verdict,confidence,abstained,summary_json)
                         VALUES (?1,?2,?3,?4,?5,?6,?7)",
                        params![
                            attempt_id,
                            result.provider,
                            result.model,
                            result.verdict.as_str(),
                            result.confidence,
                            i64::from(result.abstained),
                            summary_json,
                        ],
                    )?;
                    event(&tx, "judgment.evaluated", tx.last_insert_rowid())?;
                    Ok(serde_json::to_value(&result)?)
                })
            }
            _ => dispatch(&tx, &principal, command, provider, self),
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if matches!(command, Command::AutomationPlan { .. })
                    && let Some(item) =
                        error.downcast_ref::<crate::worker_roles::PlanItemRejection>()
                    && matches!(
                        item.reason.0,
                        "REWORK_LIMIT"
                            | "RETRY_LIMIT"
                            | "VERIFICATION_INCONCLUSIVE"
                            | "EXECUTION_UNCERTAIN"
                            | "RECOVERY_HOLD"
                            | "PROFILE_NOT_APPROVED"
                            | "SCOPE_VIOLATION"
                            | "PROFILE_SCOPE_CONFLICT"
                    )
                    && let Some(run_id) =
                        crate::automation::supervisor_run_for_grant(&tx, principal.grant_id)?
                {
                    crate::automation::record_plan_blocker(
                        &tx,
                        run_id,
                        item.task_id,
                        item.reason.0,
                        item.reason.1,
                    )?;
                    tx.commit()?;
                }
                return dispatch_error(id, error);
            }
        };
        let mut reply = json!({"v":1,"ok":true,"request_id":id,"result":result});
        // Preserve the wire response and replay for qualified unbound v1 clients.
        if request.history.is_some() {
            reply["history"] = json!(current.id);
        }
        if !command.is_read() {
            history::record(&tx, generation, &principal.namespace, id, &encoded, &reply)?;
        }
        tx.commit()?;
        if matches!(command, Command::ApproveCompletion { .. }) && reply["ok"] == true {
            crate::git_operations::prune_approved_integration_refs(&conn);
        }
        Ok(reply)
    }

    pub fn provider_runtime_blocker(
        &self,
        provider: &str,
        mode: Option<&str>,
    ) -> Option<AdmissionBlocker> {
        (!self.worker_launch_modes.iter().any(|(configured, active)| {
            configured.name() == provider && mode.is_none_or(|mode| active == mode)
        }))
        .then(|| {
            AdmissionBlocker::new(
                "PROVIDER_DISABLED",
                "the reviewed provider execution mode is unavailable",
            )
            .related(AdmissionId::Named(provider.into()))
        })
    }

    pub fn omp_budget_status(&self) -> Option<RelayBudgetStatus> {
        self.omp_relay_budget.and_then(|(total, per_run)| {
            crate::relay_budget::relay_budget_status(self.state_root(), total, per_run)
        })
    }

    fn omp_budget_exhausted_blocker(&self, provider: &str) -> Option<AdmissionBlocker> {
        (provider == "omp"
            && matches!(self.omp_budget_status(), Some(RelayBudgetStatus::Exhausted)))
        .then(|| {
            AdmissionBlocker::new(
                "PROVIDER_BUDGET_EXHAUSTED",
                "the configured OMP request budget is exhausted",
            )
            .related(AdmissionId::Named(provider.to_owned()))
        })
    }

    fn admission_evidence(
        &self,
        db: &Connection,
        history: &History,
        launch: bool,
    ) -> Result<AdmissionEvidence> {
        let mut common = Vec::new();
        if self.restore_quarantined || history.mode != "active" {
            common.push(AdmissionBlocker::new(
                "RESTORE_QUARANTINED",
                "recovery review is required",
            ));
        }
        if operator_lifecycle::objective_is_completed(db)? {
            common.push(
                AdmissionBlocker::new("OBJECTIVE_COMPLETED", "objective is already completed")
                    .related(AdmissionId::Record(1)),
            );
        }
        // Every new command key needs at least one byte. Admission checks
        // the exact key and current free space.
        common.extend(AdmissionBlocker::from_gate(
            crate::maintenance::check_command_budget(db, self.state_root(), 1),
        )?);

        let launch_hold =
            (launch && history.mode == "active" && external_mutation_held(db)?).then(|| {
                AdmissionBlocker::new(
                    "RECOVERY_HOLD",
                    "external mutations remain fenced for restored history",
                )
            });
        let omp_budget = if launch {
            self.omp_budget_status()
        } else {
            None
        };
        Ok(AdmissionEvidence {
            common,
            launch_hold,
            omp_budget,
        })
    }

    fn explain_admission(
        &self,
        db: &Connection,
        evidence: &AdmissionEvidence,
        task_id: i64,
        attempt_id: Option<i64>,
    ) -> Result<AdmissionExplanation> {
        let task: Option<(i64, Option<String>)> = db.query_row(
            "SELECT t.revision,coalesce(t.profile_id,p.default_worker_profile_id)
             FROM task t LEFT JOIN objective_profile p ON p.objective_id=t.objective_id WHERE t.id=?1",
            [task_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        let Some((task_rev, profile)) = task else {
            return reject("NOT_FOUND", "unknown task");
        };
        let mut blockers = evidence.common.clone();
        let mut diagnostics = Vec::new();
        let (stage, blocker_count) = if let Some(id) = attempt_id {
            let effect: Option<(Option<String>, Option<String>, Option<String>)> = db
                .query_row(
                    "SELECT e.activation_backend,e.native_provider,
                        (SELECT w.resource_id FROM managed_writer_ready w
                         WHERE w.attempt_id=a.id AND w.worktree_path=a.worktree_path)
                 FROM attempt a LEFT JOIN effect e ON e.attempt_id=a.id
                 WHERE a.id=?1 AND a.task_id=?2",
                    params![id, task_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((backend, provider, resource)) = effect else {
                return reject("NOT_FOUND", "attempt does not belong to task");
            };
            blockers.extend(evidence.launch_hold.clone());
            if let Some(provider) = provider {
                blockers.extend(self.provider_runtime_blocker(&provider, None));
                if provider == "omp" {
                    match evidence.omp_budget {
                        Some(RelayBudgetStatus::Exhausted) => blockers.push(
                            AdmissionBlocker::new(
                                "PROVIDER_BUDGET_EXHAUSTED",
                                "the configured OMP request budget is exhausted",
                            )
                            .related(AdmissionId::Named(provider)),
                        ),
                        Some(RelayBudgetStatus::Unobserved) => diagnostics.push(
                            AdmissionBlocker::new(
                                "PROVIDER_BUDGET_UNAVAILABLE",
                                "the configured OMP budget could not be observed",
                            )
                            .related(AdmissionId::Named(provider)),
                        ),
                        None => (),
                    }
                }
            } else if backend.as_deref() == Some("native") {
                blockers.push(
                    AdmissionBlocker::new("PROVIDER_UNKNOWN", "no native provider was recorded")
                        .related(AdmissionId::Record(id)),
                );
            }
            blockers.extend(crate::provider_run_store::worker_launch_blockers(
                db,
                id,
                task_rev,
                resource.as_deref(),
            )?);
            blockers.extend(
                AdmissionBlocker::from_gate(ensure_current_attempt(db, id))?
                    .map(|blocker| blocker.related(AdmissionId::Record(id))),
            );
            let grant: Option<i64> = db.query_row(
                "SELECT id FROM agent_grant WHERE role='worker' AND attempt_id=?1 AND revoked=0",
                [id], |r| r.get(0),
            ).optional()?;
            if let Some(grant) = grant {
                blockers.push(
                    AdmissionBlocker::new(
                        "CONFLICT",
                        "revoke the existing grant before issuing another",
                    )
                    .related(AdmissionId::Record(grant)),
                );
            }
            ("launch", blockers.len())
        } else {
            let (assignment_blockers, total) =
                scheduler::assignment_blockers(db, task_id, task_rev)?;
            let blocker_count = blockers.len() + total;
            blockers.extend(assignment_blockers);
            diagnostics.push(AdmissionBlocker::new(
                "ASSIGNMENT_INPUTS_UNKNOWN",
                "specific provider and worktree are chosen at assignment",
            ));
            ("assignment", blocker_count)
        };
        // An explicit assignment input may select or omit the saved profile.
        if let Some(profile) = profile {
            diagnostics.extend(scheduler::profile_blocker(db, &profile)?);
        }
        blockers.truncate(ADMISSION_BLOCKER_LIMIT);
        Ok(AdmissionExplanation {
            task_rev,
            stage,
            ready: blocker_count == 0,
            blocker_count,
            blockers,
            diagnostics,
        })
    }

    pub fn projection(&self) -> Result<Value> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let mut value = snapshot(&tx)?;
        value["objective_progress"] = objective_progress(&tx)?;
        value["review_queue"] = review_queue(&tx, None, 20)?;
        value["interventions"] = crate::intervention::projection(&tx)?;
        let history = History::load(&tx)?;
        add_operator_details(&tx, &mut value)?;
        value["automation"] = crate::automation::projection(self, &tx, &history)?;
        value["scheduler"]["explain_v1"] = json!(true);
        let tasks = value["tasks"]
            .as_array_mut()
            .expect("snapshot contains task array");
        if !tasks.is_empty() {
            let has_queued = tasks.iter().any(|task| task["state"] == "queued");
            let evidence = self.admission_evidence(&tx, &history, has_queued)?;
            for task in tasks {
                let attempt_id = match task["state"].as_str() {
                    Some("ready") => None,
                    Some("queued") => task["attempt_id"].as_i64(),
                    _ => continue,
                };
                let task_id = task["task_id"].as_i64().expect("snapshot contains task ID");
                task["details"]["admission"] = serde_json::to_value(
                    self.explain_admission(&tx, &evidence, task_id, attempt_id)?,
                )?;
            }
        }
        let after = history.retained_after.max(history.high_seq - 60);
        let mut activity = history::events(&tx, &history, after, 60)?;
        let items = activity["items"].as_array_mut().expect("event page items");
        items.reverse();
        value["activity"] = std::mem::take(items).into();
        value["engine_instance"] = json!(self.instance_id);
        tx.commit()?;
        Ok(value)
    }

    // A new daemon has no attestation of the previous invocation's process.
    pub fn revoke_interrupted_grants(&self) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare_cached("SELECT id FROM agent_grant WHERE revoked=0 AND id NOT IN (SELECT grant_id FROM automatic_unstarted_grant) ORDER BY id")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for id in ids {
            event(&tx, "grant.revoked", id)?;
        }
        tx.execute("UPDATE agent_grant SET revoked=1 WHERE revoked=0 AND id NOT IN (SELECT grant_id FROM automatic_unstarted_grant)", [])?;
        tx.commit()?;
        Ok(())
    }

    // The service holds the instance lock before calling recovery. Claimed effects
    // therefore belong to an earlier instance that can no longer invoke the adapter.
    pub fn recover(&self, provider: &impl ActivationProvider) -> Result<()> {
        let conn = self.connect()?;
        let id = conn
            .query_row(
                "SELECT attempt_id FROM effect WHERE state='claimed' AND activation_backend='fake'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            self.settle(id, provider.observe(id))?;
        }
        Ok(())
    }

    pub fn drive_one(&self, provider: &impl ActivationProvider) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = tx
            .query_row(
                "SELECT attempt_id FROM effect WHERE state='pending' AND activation_backend='fake'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else { return Ok(false) };
        tx.execute(
            "UPDATE effect SET state='claimed' WHERE attempt_id=?1",
            [id],
        )?;
        event(&tx, "effect.claimed", id)?;
        tx.commit()?;
        // A failed activation response can follow a committed external effect.
        // Inspect its receipt even when the adapter reported an error.
        if let Err(error) = provider.activate(id) {
            tracing::error!(attempt_id = id, error = %format!("{error:#}"), "activation returned an error");
        }
        self.settle(id, provider.observe(id))?;
        Ok(true)
    }

    fn settle(&self, id: i64, evidence: Result<ActivationEvidence>) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let observed = matches!(evidence, Ok(ActivationEvidence::Present));
        let state = if observed { "observed" } else { "uncertain" };
        let updated = tx.execute(
            "UPDATE effect SET state=?2 WHERE attempt_id=?1 AND state='claimed'",
            params![id, state],
        )?;
        if updated != 1 {
            bail!("effect claim changed before settlement")
        }
        if observed {
            record_activation(&tx, id)?;
        } else {
            event(&tx, "effect.uncertain", id)?;
            if let Err(error) = evidence {
                tracing::warn!(attempt_id = id, error = %format!("{error:#}"), "activation observation unavailable");
                event(&tx, "effect.observation_unavailable", id)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

pub fn assignment(db: &Connection, id: i64) -> Result<Assignment> {
    let (mut assignment, role, scope): (Assignment, Option<String>, Option<String>) = db.query_row(
        "SELECT a.task_id,a.task_rev,a.state,coalesce(ar.brief,t.brief),coalesce(ar.criterion,t.criterion),
         f.source_report_id,f.reason,
         (SELECT r.profile_revision FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
          WHERE g.attempt_id=a.id ORDER BY r.id DESC LIMIT 1),
         a.scope_kind,a.worktree_path,i.stable_id,i.origin_generation,e.native_provider,ar.worker_role,ar.scope
         FROM attempt a JOIN task t ON t.id=a.task_id JOIN attempt_identity i ON i.attempt_id=a.id
         LEFT JOIN effect e ON e.attempt_id=a.id
         LEFT JOIN automation_task_revision ar ON ar.task_id=a.task_id AND ar.task_rev=a.task_rev
         LEFT JOIN task_follow_up f ON f.task_id=t.id WHERE a.id=?1",
        [id],
        |r| {
            let follow_up = if let Some(source_report_id) = r.get(5)? {
                Some(FollowUpSource {
                    source_report_id,
                    reason: r.get(6)?,
                })
            } else {
                None
            };
            Ok((Assignment {
                attempt_id: id,
                stable_attempt_id: r.get(10)?,
                origin_generation: r.get(11)?,
                task_id: r.get(0)?,
                task_rev: r.get(1)?,
                state: r.get(2)?,
                brief: r.get(3)?,
                criterion: r.get(4)?,
                role: WORKER.id,
                runner: r
                    .get::<_, Option<String>>(7)?
                    .unwrap_or_else(|| WORKER.runner.id.into()),
                native_provider: r.get(12)?,
                scope_kind: r.get(8)?,
                worktree_path: r.get(9)?,
                follow_up,
                worker_role: None,
                worker_scope: None,
                candidate:None,
            }, r.get(13)?, r.get(14)?))
        },
    )
    .optional()?
    .ok_or(Rejected("NOT_FOUND", "unknown attempt"))?;
    assignment.worker_role = crate::worker_roles::decode_role(role)?;
    assignment.worker_scope = scope
        .map(|encoded| serde_json::from_str(&encoded))
        .transpose()?;
    if assignment.worker_role.is_some() {
        assignment.candidate = crate::verification::review_candidate(db, id)?;
    }
    Ok(assignment)
}

fn visible_assignment(db: &Connection, actor: Actor, id: i64) -> Result<Assignment> {
    let assignment = assignment(db, id)?;
    require(
        actor != Actor::Worker || matches!(assignment.state.as_str(), "active" | "reported"),
        "NOT_FOUND",
        "attempt is not available to this worker",
    )?;
    Ok(assignment)
}

pub fn record_activation(db: &Connection, id: i64) -> Result<()> {
    db.execute("UPDATE attempt SET state='active' WHERE id=?1", [id])?;
    crate::liveness::mark_started(db, id, crate::liveness::now_secs())?;
    db.execute(
        "UPDATE task SET state='active' WHERE id=(SELECT task_id FROM attempt WHERE id=?1)",
        [id],
    )?;
    mail(
        db,
        id,
        Actor::Worker,
        "assignment",
        json!({"attempt_id":id}),
    )?;
    event(db, "assignment.active", id)
}

pub fn event(db: &Connection, kind: &str, id: i64) -> Result<()> {
    history::event(db, kind, id)
}

pub fn mail(
    db: &Connection,
    attempt: i64,
    recipient: Actor,
    kind: &str,
    body: Value,
) -> Result<i64> {
    db.execute(
        "INSERT INTO inbox(attempt_id,recipient,kind,body) VALUES (?1,?2,?3,?4)",
        params![attempt, recipient.name(), kind, body.to_string()],
    )?;
    Ok(db.last_insert_rowid())
}

pub fn external_mutation_held(db: &Connection) -> Result<bool> {
    db.query_row(
        "SELECT recovery_id IS NOT NULL FROM history WHERE mode='active'",
        [],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

pub fn create_task(db: &Connection, brief: &str, criterion: &str) -> Result<i64> {
    objective(db)?;
    validate_text(brief)?;
    validate_text(criterion)?;
    db.execute(
        "INSERT INTO task(objective_id,brief,criterion,state) VALUES (1,?1,?2,'ready')",
        params![brief, criterion],
    )?;
    let id = db.last_insert_rowid();
    event(db, "task.created", id)?;
    Ok(id)
}

pub fn record_session(
    db: &Connection,
    grant_id: i64,
    cli_version: &str,
    session_id: &str,
) -> Result<Value> {
    record_session_for_provider(db, ProviderId::Omp, grant_id, cli_version, session_id, None)
}

pub fn record_session_for_provider(
    db: &Connection,
    provider: ProviderId,
    grant_id: i64,
    cli_version: &str,
    session_id: &str,
    run_profile: Option<&str>,
) -> Result<Value> {
    let (provider_name, profile_rev) = match provider {
        ProviderId::Omp => ("omp", crate::provider_catalog::OMP_PROFILE),
        ProviderId::Codex => ("codex", "codex-app-server-v1"),
        ProviderId::Antigravity => ("antigravity", "antigravity-acp-v1"),
        ProviderId::Claude => ("claude", "claude-code-v1"),
    };
    require(
        crate::provider_catalog::valid_cli_version(cli_version)
            && !session_id.is_empty()
            && session_id.len() <= 128
            && session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_:.".contains(&byte)),
        "INVALID_REQUEST",
        "expected a valid provider CLI version and bounded session ID",
    )?;
    let active = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_grant WHERE id=?1 AND revoked=0)",
        [grant_id],
        |r| r.get(0),
    )?;
    require(
        active,
        "GRANT_DENIED",
        "session observation requires an active grant generation",
    )?;
    let inserted = db.execute(
        "INSERT INTO provider_session VALUES (?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING",
        params![
            grant_id,
            provider_name,
            run_profile.unwrap_or(profile_rev),
            cli_version,
            session_id
        ],
    )?;
    if inserted == 1 {
        event(db, "session.observed", grant_id)?;
    } else {
        let same = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM provider_session WHERE grant_id=?1 AND session_id=?2)",
            params![grant_id, session_id],
            |r| r.get(0),
        )?;
        require(
            same,
            "CONFLICT",
            "a different session is already bound to this grant or session ID",
        )?;
    }
    let effective_profile = run_profile.unwrap_or(profile_rev);
    Ok(
        json!({"grant_id":grant_id,"provider":provider_name,"profile_revision":effective_profile,"session_id":session_id}),
    )
}

fn ensure_current_attempt(db: &Connection, attempt_id: i64) -> Result<()> {
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempt_identity i JOIN history h
         ON h.generation=i.origin_generation AND h.mode='active' WHERE i.attempt_id=?1)",
        [attempt_id],
        |r| r.get(0),
    )?;
    require(
        current,
        "STALE_ATTEMPT",
        "attempt does not belong to current generation",
    )
}

pub fn issue_grant(db: &Connection, scope: GrantScope) -> Result<Value> {
    objective(db)?;
    let (role, attempt, revision) = match scope {
        GrantScope::Supervisor => (Actor::Supervisor, None, None),
        GrantScope::Worker {
            attempt_id,
            task_rev,
        } => {
            let item = assignment(db, attempt_id)?;
            ensure_current_attempt(db, attempt_id)?;
            require(
                item.task_rev == task_rev && matches!(item.state.as_str(), "queued" | "active"),
                "STALE_ATTEMPT",
                "worker grant requires the current queued or active attempt",
            )?;
            (Actor::Worker, Some(attempt_id), Some(task_rev))
        }
    };
    let mut random = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let inserted = db.execute(
        "INSERT INTO agent_grant(objective_id,role,attempt_id,task_rev,token)
         VALUES (1,?1,?2,?3,?4) ON CONFLICT DO NOTHING",
        params![role.name(), attempt, revision, token],
    )?;
    require(
        inserted == 1,
        "CONFLICT",
        "revoke the existing grant before issuing another",
    )?;
    let id = db.last_insert_rowid();
    event(db, "grant.issued", id)?;
    Ok(json!({"grant_id":id,"grant":token,"scope":scope}))
}

fn require_uncertain(db: &Connection, attempt_id: i64) -> Result<()> {
    let uncertain = db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM effect e WHERE attempt_id=?1 AND {})",
            crate::recovery::UNCERTAIN_FAKE_EFFECT
        ),
        [attempt_id],
        |row| row.get(0),
    )?;
    require(uncertain, "CONFLICT", "expected an uncertain fake effect")
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingJudge(AtomicUsize);

    impl crate::judgment::JudgmentProvider for CountingJudge {
        fn name(&self) -> &str {
            "counting"
        }

        fn evaluate(
            &self,
            _req: &caor_protocol::judgment::JudgmentRequest,
        ) -> std::result::Result<
            caor_protocol::judgment::JudgmentResult,
            caor_protocol::judgment::JudgmentError,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(caor_protocol::judgment::JudgmentError::new(
                "TEST_ERROR",
                "should not be called",
            ))
        }
    }

    #[test]
    fn pooled_connection_reuses_autocommit_and_discards_open_tx() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::initialize(dir.path()).unwrap();
        assert_eq!(engine.pool.lock().unwrap().len(), 0);
        {
            let _conn = engine.connect().unwrap();
        }
        assert_eq!(engine.pool.lock().unwrap().len(), 1);
        {
            let conn = engine.connect().unwrap();
            conn.execute_batch("BEGIN").unwrap();
        }
        assert_eq!(engine.pool.lock().unwrap().len(), 0);
    }

    #[test]
    fn judge_evaluate_short_circuits_when_objective_completed() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::initialize(dir.path()).unwrap();
        let judge = std::sync::Arc::new(CountingJudge(AtomicUsize::new(0)));
        engine.set_judgment_provider(judge.clone());
        let token = "a".repeat(64);
        let db = engine.connect().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO objective VALUES(1,'Goal','Done');
             INSERT INTO task(id,objective_id,revision,brief,criterion,state) VALUES(1,1,1,'b','c','active');
             INSERT INTO attempt(id,task_id,task_rev,state) VALUES(1,1,1,'active');
             INSERT INTO automation_run(id,generation,objective_id,policy_revision,base_oid,profile_snapshots,runtime_snapshot)
                 SELECT 1,generation,1,1,'0000000000000000000000000000000000000000','[]','{}' FROM history WHERE mode='active';
             INSERT INTO automation_task_revision(task_id,task_rev,run_id,brief,criterion,worker_role,scope,worker_profile)
                 VALUES(1,1,1,'b','c','{\"name\":\"Judge\",\"source\":{\"kind\":\"preset\",\"id\":\"judge\",\"revision\":1},\"output_contract\":\"judge\",\"capabilities\":[\"judgment_typesafe\"],\"scope\":{\"kind\":\"read_only\"},\"instructions\":\"judge\"}','{\"kind\":\"read_only\"}','{}');
             INSERT INTO completion_proposal(id,objective_id,summary) VALUES(1,1,'done');
             INSERT INTO completion_decision(proposal_id,disposition,reason) VALUES(1,'approved',NULL);
             PRAGMA foreign_keys=ON;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_grant(id,objective_id,role,attempt_id,task_rev,token,revoked)
             VALUES(1,1,'worker',1,1,?1,0)",
            [&token],
        )
        .unwrap();
        drop(db);
        let req = ScopedRequest {
            grant: token,
            request: Request {
                v: 1,
                request_id: "judge-completed-1".into(),
                history: None,
                command: Command::JudgeEvaluate(caor_protocol::judgment::JudgmentRequest {
                    mode: caor_protocol::judgment::JudgmentMode::EvaluateEvidence,
                    state: "state".into(),
                    candidates: vec![],
                    criteria: vec![caor_protocol::judgment::JudgmentCriterion {
                        id: "c1".into(),
                        instructions: "check".into(),
                        rubric: vec!["ok".into()],
                    }],
                    abstain_threshold: None,
                }),
            },
        };
        let fake = FakeProvider::new(dir.path()).unwrap();
        let reply = engine.handle_scoped(req, &fake).unwrap();
        assert_eq!(reply["error"]["code"], "OBJECTIVE_COMPLETED");
        assert_eq!(judge.0.load(Ordering::SeqCst), 0);
    }
}
