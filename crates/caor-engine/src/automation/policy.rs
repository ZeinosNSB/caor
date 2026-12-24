use super::*;

pub(super) fn default_worktree_retention_policy() -> String {
    "retain_on_issue".to_owned()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationPolicy {
    pub repo_path: PathBuf,
    pub supervisor_profile_id: String,
    pub worker_profile_ids: Vec<String>,
    #[serde(default)]
    pub write_scopes: Vec<String>,
    pub provision_root: Option<PathBuf>,
    pub verifier_ref: Option<String>,
    #[serde(default = "default_worktree_retention_policy")]
    pub worktree_retention_policy: String,
    pub limits: AutomationLimits,
}

pub(super) fn default_max_reworks_per_task() -> u8 {
    1
}
pub(super) fn default_max_runtime_retries() -> u8 {
    1
}
pub(super) fn default_no_progress_timeout_secs() -> u64 {
    crate::liveness::DEFAULT_NO_PROGRESS_TIMEOUT_SECS
}
pub(super) fn default_blocked_timeout_secs() -> u64 {
    crate::liveness::DEFAULT_BLOCKED_TIMEOUT_SECS
}
pub(super) fn default_drive_deadline_secs() -> u64 {
    crate::liveness::DEFAULT_DRIVE_DEADLINE_SECS
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationLimits {
    pub max_tasks: u16,
    pub max_attempts: u16,
    pub max_supervisor_turns: u16,
    pub worker_capacity: u8,
    pub max_provider_requests: u16,
    #[serde(default = "default_max_reworks_per_task")]
    pub max_reworks_per_task: u8,
    #[serde(default = "default_max_runtime_retries")]
    pub max_runtime_retries: u8,
    #[serde(default = "default_no_progress_timeout_secs")]
    pub no_progress_timeout_secs: u64,
    #[serde(default = "default_blocked_timeout_secs")]
    pub blocked_timeout_secs: u64,
    #[serde(default = "default_drive_deadline_secs")]
    pub drive_deadline_secs: u64,
}

// These fields bind the Run to the loaded OMP configuration. The snapshot
// carries neither authentication settings nor credential material.
#[derive(Clone, Serialize)]
pub struct Runtime {
    pub(super) mode: String,
    pub(super) expected_upstream_url: Option<String>,
    pub(super) omp_executable: Option<PathBuf>,
    pub(super) bun_executable: Option<PathBuf>,
    #[serde(skip)]
    pub(super) enabled: bool,
    pub(super) route: String,
    pub(super) model: Option<String>,
    pub(super) max_requests_per_run: u32,
    pub(super) max_requests_total: u32,
    pub(super) mock_relay_socket: Option<PathBuf>,
}

impl From<&RuntimeOmpSpec> for Runtime {
    fn from(spec: &RuntimeOmpSpec) -> Self {
        Self {
            mode: spec.mode.clone(),
            expected_upstream_url: spec.expected_upstream_url.clone(),
            omp_executable: spec.omp_executable.clone(),
            bun_executable: spec.bun_executable.clone(),
            enabled: spec.auto_dispatch.unwrap_or(spec.mode == "managed_offline"),
            route: spec.route.clone(),
            model: spec.model.clone(),
            max_requests_per_run: spec.max_requests_per_run,
            max_requests_total: spec.max_requests_total,
            mock_relay_socket: spec.mock_relay_socket.clone(),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct CodexRuntime {
    pub(super) mode: String,
    pub(super) executable: Option<PathBuf>,
    pub(super) self_bin: Option<PathBuf>,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: String,
    pub(super) turn_timeout_secs: u64,
    pub(super) max_turns: u32,
    #[serde(skip)]
    pub(super) enabled: bool,
}

impl From<&RuntimeCodexSpec> for CodexRuntime {
    fn from(spec: &RuntimeCodexSpec) -> Self {
        let mode = spec.mode.as_str().to_owned();
        Self {
            enabled: mode == "offline",
            mode,
            executable: spec.executable.clone(),
            self_bin: spec.self_bin.clone(),
            model: spec.model.clone(),
            reasoning_effort: spec.reasoning_effort.clone(),
            turn_timeout_secs: spec.turn_timeout_secs,
            max_turns: spec.max_turns,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct AntigravityRuntime {
    pub(super) mode: String,
    pub(super) executable: Option<PathBuf>,
    pub(super) self_bin: Option<PathBuf>,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) turn_timeout_secs: u64,
    pub(super) max_turns: u32,
    #[serde(skip)]
    pub(super) enabled: bool,
}

impl From<&RuntimeAntigravitySpec> for AntigravityRuntime {
    fn from(spec: &RuntimeAntigravitySpec) -> Self {
        Self {
            enabled: spec.mode == "offline_acp",
            mode: spec.mode.clone(),
            executable: spec.executable.clone(),
            self_bin: spec.self_bin.clone(),
            model: spec.model.clone(),
            reasoning_effort: spec.reasoning_effort.clone(),
            turn_timeout_secs: spec.turn_timeout_secs,
            max_turns: spec.max_turns,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct ClaudeRuntime {
    pub(super) mode: String,
    pub(super) executable: Option<PathBuf>,
    pub(super) self_bin: Option<PathBuf>,
    pub(super) model: Option<String>,
    pub(super) turn_timeout_secs: u64,
    pub(super) max_turns: u32,
    #[serde(skip)]
    pub(super) enabled: bool,
}

impl From<&crate::runtime_specs::RuntimeClaudeSpec> for ClaudeRuntime {
    fn from(spec: &crate::runtime_specs::RuntimeClaudeSpec) -> Self {
        let mode = spec.mode.as_str().to_owned();
        Self {
            enabled: mode == "offline",
            mode,
            executable: spec.executable.clone(),
            self_bin: spec.self_bin.clone(),
            model: spec.model.clone(),
            turn_timeout_secs: spec.turn_timeout_secs,
            max_turns: spec.max_turns,
        }
    }
}

pub fn provider_id_of(profile: &Value) -> Result<ProviderId> {
    match profile["provider"].as_str() {
        Some("omp") => Ok(ProviderId::Omp),
        Some("codex") => Ok(ProviderId::Codex),
        Some("antigravity") => Ok(ProviderId::Antigravity),
        Some("claude") => Ok(ProviderId::Claude),
        _ => reject(
            "PROFILE_MODE_UNSUPPORTED",
            "automatic orchestration requires an omp, codex, antigravity, or claude profile",
        ),
    }
}

pub(super) fn required_providers(profiles: &Value) -> Result<BTreeSet<ProviderId>> {
    let mut set = BTreeSet::new();
    set.insert(provider_id_of(&profiles["supervisor"])?);
    let workers = profiles["workers"]
        .as_array()
        .context("worker profile snapshots array")?;
    for worker in workers {
        set.insert(provider_id_of(worker)?);
    }
    Ok(set)
}

pub(super) fn snapshot_matches(expected: &Value, current_map: &Value) -> bool {
    if let Some(expected_providers) = expected.get("providers") {
        current_map.get("providers") == Some(expected_providers)
    } else {
        // Legacy flat OMP snapshot compatibility.
        current_map.pointer("/providers/omp") == Some(expected)
    }
}

pub(super) struct PolicyRevision {
    pub(super) revision: i64,
    pub(super) repo_id: i64,
    pub(super) policy: AutomationPolicy,
}

pub(super) fn current_policy(db: &Connection, generation: &str) -> Result<Option<PolicyRevision>> {
    let row: Option<(i64, i64, String)> = db
        .query_row(
            "SELECT revision,repo_id,policy FROM automation_policy
             WHERE generation=?1 ORDER BY revision DESC LIMIT 1",
            [generation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(revision, repo_id, encoded)| {
        Ok(PolicyRevision {
            revision,
            repo_id,
            policy: serde_json::from_str(&encoded)?,
        })
    })
    .transpose()
}

pub(super) fn repo_paths(path: &Path) -> Result<(PathBuf, PathBuf)> {
    require(
        path.is_absolute(),
        "INVALID_REPO",
        "repo_path must be absolute",
    )?;
    git::canonicalize_repo(path)
        .map_err(|_| Rejected("INVALID_REPO", "repo_path must identify a Git checkout").into())
}

#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct RepositoryIdentity {
    pub(super) checkout: (u64, u64),
    pub(super) git_common_dir: (u64, u64),
}

impl RepositoryIdentity {
    pub(super) fn observe(checkout: &Path, git_common_dir: &Path) -> Result<Self> {
        let unidentified = |_| {
            Rejected(
                "OWNERSHIP_UNPROVEN",
                "the approved Git repository cannot be identified",
            )
        };
        Ok(Self {
            checkout: git_operations::dir_identity(checkout).map_err(unidentified)?,
            git_common_dir: git_operations::dir_identity(git_common_dir).map_err(unidentified)?,
        })
    }
}

pub struct ApprovedRepository {
    pub checkout: PathBuf,
    pub git_common_dir: PathBuf,
    pub(super) identity: RepositoryIdentity,
}

impl ApprovedRepository {
    pub fn validate(&self) -> Result<()> {
        let (checkout, common) = repo_paths(&self.checkout).map_err(|_| {
            Rejected(
                "OWNERSHIP_UNPROVEN",
                "the approved Git repository cannot be resolved",
            )
        })?;
        require(
            checkout == self.checkout
                && common == self.git_common_dir
                && RepositoryIdentity::observe(&checkout, &common)? == self.identity,
            "OWNERSHIP_UNPROVEN",
            "the approved Git repository identity changed",
        )
    }
}

pub fn checked_repository(
    db: &Connection,
    generation: &str,
    policy_revision: i64,
) -> Result<ApprovedRepository> {
    let row: Option<(String, String, String)> = db
        .query_row(
            "SELECT r.canonical_root,r.git_common_dir,p.repo_identity FROM automation_policy p
         JOIN git_repo r ON r.id=p.repo_id WHERE p.generation=?1 AND p.revision=?2",
            params![generation, policy_revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((checkout, git_common_dir, identity)) = row else {
        return reject(
            "POLICY_REQUIRED",
            "no approved Git repository for this policy revision",
        );
    };
    let repository = ApprovedRepository {
        checkout: checkout.into(),
        git_common_dir: git_common_dir.into(),
        identity: serde_json::from_str(&identity)?,
    };
    repository.validate()?;
    Ok(repository)
}

pub(super) fn provision_path(path: &Path, repo: &Path, common: &Path) -> Result<PathBuf> {
    require(
        path.is_absolute(),
        "INVALID_PROVISION_ROOT",
        "provision_root must be absolute",
    )?;
    let root = path
        .canonicalize()
        .map_err(|_| Rejected("INVALID_PROVISION_ROOT", "provision_root must exist"))?;
    let primary = git::primary_checkout(repo).map_err(|_| {
        Rejected(
            "INVALID_REPO",
            "the primary Git checkout cannot be resolved",
        )
    })?;
    require(
        root.is_dir()
            && !root.starts_with(repo)
            && !root.starts_with(&primary)
            && !root.starts_with(common),
        "INVALID_PROVISION_ROOT",
        "provision_root must be a directory outside the checkout and Git common directory",
    )?;
    Ok(root)
}

pub(super) fn canonical_policy(
    policy: &AutomationPolicy,
    repo: PathBuf,
    common: &Path,
) -> Result<AutomationPolicy> {
    let limits = &policy.limits;
    require(
        (1..=1000).contains(&limits.max_tasks)
            && (limits.max_tasks..=3000).contains(&limits.max_attempts)
            && (1..=256).contains(&limits.max_supervisor_turns)
            && (1..=64).contains(&limits.worker_capacity)
            && (limits.max_supervisor_turns..=256).contains(&limits.max_provider_requests)
            && limits.max_reworks_per_task <= 5
            && limits.max_runtime_retries <= 5,
        "INVALID_LIMITS",
        "limits permit 1–1000 tasks, up to 3000 attempts, 1–64 concurrent Workers, 1–256 provider requests covering the allowed Supervisor turns, and 0–5 reworks/retries per task",
    )?;
    let distinct_worker_ids: BTreeSet<_> = policy.worker_profile_ids.iter().collect();
    require(
        (1..=64).contains(&policy.worker_profile_ids.len())
            && policy.worker_profile_ids.len() == distinct_worker_ids.len(),
        "INVALID_POLICY",
        "approve 1–64 distinct Worker profiles",
    )?;
    require(
        policy.write_scopes.len() <= 64,
        "INVALID_SCOPE",
        "approve at most 64 write scopes",
    )?;
    let mut scopes = BTreeSet::new();
    for scope in &policy.write_scopes {
        validate_text(scope)?;
        require(
            !scope.contains([',', '\n']) && scope.trim() == scope,
            "INVALID_SCOPE",
            "each write scope must be one relative path",
        )?;
        let normalized = git::normalize_scope(scope)?;
        require(
            !normalized
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".git")),
            "INVALID_SCOPE",
            "a write scope cannot target Git metadata",
        )?;
        scopes.insert(normalized);
    }
    let provision_root = match (&policy.provision_root, scopes.is_empty()) {
        (Some(path), false) => Some(provision_path(path, &repo, common)?),
        (None, true) => None,
        _ => {
            return reject(
                "INVALID_PROVISION_ROOT",
                "provision_root must be supplied exactly when write scopes are configured",
            );
        }
    };
    require(
        matches!(
            policy.worktree_retention_policy.as_str(),
            "retain" | "retain_on_issue" | "cleanup_after_delivery"
        ),
        "INVALID_POLICY",
        "worktree_retention_policy must be retain, retain_on_issue, or cleanup_after_delivery",
    )?;
    Ok(AutomationPolicy {
        repo_path: repo,
        write_scopes: scopes.into_iter().collect(),
        provision_root,
        ..policy.clone()
    })
}

pub(super) fn verifier<'a>(
    engine: &'a Engine,
    policy: &AutomationPolicy,
) -> Result<Option<&'a automatic::Config>> {
    match policy.verifier_ref.as_deref() {
        None if policy.write_scopes.is_empty() => Ok(None),
        Some(VERIFIER_REF) => engine
            .automatic_verification
            .as_ref()
            .filter(|config| config.applies_to(&policy.repo_path))
            .map(Some)
            .ok_or_else(|| {
                Rejected(
                    "VERIFIER_UNAVAILABLE",
                    "the registered verifier does not match this repository",
                )
                .into()
            }),
        None => reject(
            "VERIFIER_REQUIRED",
            "a writable policy requires the registered automatic_verification reference",
        ),
        Some(_) => reject(
            "VERIFIER_UNAVAILABLE",
            "the verifier reference is not registered",
        ),
    }
}

pub(super) fn managed_profile(db: &Connection, id: &str, role: &str) -> Result<Value> {
    profiles::require_admitted(db, id, role)?;
    let profile = profiles::get(db, id)?;
    let supported_provider = matches!(
        profile["provider"].as_str(),
        Some("omp" | "codex" | "antigravity" | "claude")
    );
    require(
        supported_provider
            && profile["lifecycle_mode"] == "managed_offline"
            && matches!(
                profile["auth_mode"].as_str(),
                Some("none" | "isolated_relay")
            ),
        "PROFILE_MODE_UNSUPPORTED",
        "automatic orchestration requires a managed offline omp, codex, antigravity, or claude profile",
    )?;
    Ok(profile)
}

pub(super) fn profile_snapshots(db: &Connection, policy: &AutomationPolicy) -> Result<Value> {
    let supervisor = managed_profile(db, &policy.supervisor_profile_id, "supervisor")?;
    require(
        supervisor["work_scope"] == "read_only",
        "PROFILE_SCOPE_CONFLICT",
        "the Supervisor profile must be read-only",
    )?;
    let workers = policy
        .worker_profile_ids
        .iter()
        .map(|id| managed_profile(db, id, "worker"))
        .collect::<Result<Vec<_>>>()?;
    let writable = workers
        .iter()
        .any(|profile| profile["work_scope"] == "worktree");
    require(
        writable != policy.write_scopes.is_empty(),
        "PROFILE_SCOPE_CONFLICT",
        "approved Worker profiles and policy write scopes must agree",
    )?;
    Ok(json!({"supervisor":supervisor,"workers":workers}))
}

pub(super) fn run_slot(db: &Connection, history: &History) -> Result<()> {
    require(
        history.mode == "active",
        "RESTORE_QUARANTINED",
        "recovery review is required",
    )?;
    require(
        !external_mutation_held(db)?,
        "RECOVERY_HOLD",
        "external mutations remain fenced for restored history",
    )?;
    let has_objective: bool =
        db.query_row("SELECT EXISTS(SELECT 1 FROM objective)", [], |row| {
            row.get(0)
        })?;
    require(
        !has_objective,
        "OBJECTIVE_EXISTS",
        "this state root already has an objective",
    )?;
    require(
        scheduler::status(db)?["paused"] == false,
        "PAUSED",
        "scheduler is paused",
    )
}
