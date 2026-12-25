//! Verification inputs and evidence subordinate to the Git operation driver.
pub mod automatic;

use anyhow::{Context, Result, ensure};
use caor_runtime::verification::{Outcome, ProcessEvidence, WRAPPER, WRAPPER_SOURCE, run};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use crate::{
    engine::{reject, require},
    git_delivery as git,
    git_operations::failpoint,
};

const INPUT_LIMIT: usize = 32 * 1024 * 1024;
const MAX_ARTIFACT: usize = 32 * 1024;
const ARTIFACT_DIRECTORY: &str = "verification-evidence";

mod materialize;
mod review;

pub use materialize::git_diff_bytes;
use materialize::{git_bytes, materialize, tree};
#[cfg(test)]
pub use review::any_pending_for_reported_attempts;
#[cfg(test)]
use review::is_awaiting_verification;
use review::run_diagnostic;
pub use review::{
    any_awaiting_verification_for_reported_attempts, check_combined_proof, diagnostic, for_review,
    guard_review_worktree, has_pending_for_report, outcome_status, require_review,
    status_for_attempt, tree_matches,
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Profile {
    revision: u32,
    argv: Option<Vec<String>>,
    timeout_ms: u64,
}

impl Profile {
    pub fn has_argv(&self) -> bool {
        self.argv.is_some()
    }

    pub fn new(argv: Option<Vec<String>>, timeout_ms: Option<u64>) -> Result<Self> {
        let timeout_ms = timeout_ms.unwrap_or(30_000);
        require(
            (1..=120_000).contains(&timeout_ms)
                && argv.as_ref().is_none_or(|argv| {
                    !argv.is_empty()
                        && !argv[0].is_empty()
                        && argv.len() <= 64
                        && argv
                            .iter()
                            .all(|arg| arg.len() <= 1024 && !arg.contains('\0'))
                }),
            "INVALID_REQUEST",
            "invalid verification argv or timeout",
        )?;
        Ok(Self {
            revision: 1,
            argv,
            timeout_ms,
        })
    }

    fn digest(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Seal<P = Profile> {
    base: String,
    commit: String,
    tree: String,
    branch: String,
    attempt: Option<i64>,
    task: Option<i64>,
    revision: Option<i64>,
    stable_attempt: Option<String>,
    pub profile: P,
}

impl Seal {
    pub fn capture(
        db: &Connection,
        worktree: i64,
        path: &Path,
        base: &str,
        commit: &str,
        profile: Profile,
    ) -> Result<Self> {
        let (branch, attempt): (String, Option<i64>) = db.query_row(
            "SELECT branch,attempt_id FROM git_worktree WHERE id=?1",
            [worktree],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (task, revision, stable_attempt) = match attempt {
            Some(attempt) => db
                .query_row(
                    "SELECT a.task_id,a.task_rev,i.stable_id FROM attempt a
                 JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
                 JOIN attempt_identity i ON i.attempt_id=a.id
                 JOIN history h ON h.generation=i.origin_generation AND h.mode='active'
                 WHERE a.id=?1",
                    [attempt],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .map_or_else(
                    || {
                        reject(
                            "STALE_TASK_REV",
                            "verification attempt is historical or stale",
                        )
                    },
                    Ok,
                )?,
            None => (None, None, None),
        };
        let tree = tree(path, commit)?;
        require(
            git::is_ancestor(path, base, commit)?,
            "STALE_BASE_OID",
            "candidate is not descended from its reserved base",
        )?;
        let seal = Self {
            base: base.into(),
            commit: commit.into(),
            tree,
            branch,
            attempt,
            task,
            revision,
            stable_attempt,
            profile,
        };
        Ok(seal)
    }

    pub fn validate_head(&self, path: &Path) -> Result<()> {
        require(
            self.matches_head(path)?,
            "STALE_CANDIDATE_OID",
            "candidate head or branch changed while sealing",
        )
    }

    pub fn record(&self, db: &Connection, operation: &str) -> Result<()> {
        db.execute(
            "INSERT INTO verification_seal
             SELECT operation_id,worktree_id,generation,expected_epoch,?2,?3,?4,?5,?6,?7,?8
             FROM git_operation WHERE operation_id=?1",
            params![
                operation,
                self.attempt,
                self.task,
                self.revision,
                self.base,
                self.commit,
                self.tree,
                serde_json::to_string(&self.profile)?
            ],
        )?;
        Ok(())
    }
}

impl<P> Seal<P> {
    fn matches_head(&self, path: &Path) -> Result<bool> {
        Ok(git::git(path, &["rev-parse", "HEAD"])? == self.commit
            && git::git(path, &["symbolic-ref", "HEAD"])? == format!("refs/heads/{}", self.branch)
            && tree(path, &self.commit)? == self.tree)
    }

    fn with_profile<Q>(&self, profile: Q) -> Seal<Q> {
        Seal {
            base: self.base.clone(),
            commit: self.commit.clone(),
            tree: self.tree.clone(),
            branch: self.branch.clone(),
            attempt: self.attempt,
            task: self.task,
            revision: self.revision,
            stable_attempt: self.stable_attempt.clone(),
            profile,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Manifest {
    operation: String,
    generation: String,
    resource: String,
    epoch: i64,
    instance: String,
    seal: Seal<ManifestProfile>,
    environment: RuntimeEnvironment,
    process: ProcessEvidence,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum ManifestProfile {
    Digest { sha256: String },
    Legacy(Profile),
}

impl ManifestProfile {
    fn matches(&self, profile: &Profile) -> Result<bool> {
        match self {
            Self::Digest { sha256 } => Ok(*sha256 == profile.digest()?),
            Self::Legacy(published) => Ok(published == profile),
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Artifact {
    sha256: String,
    bytes: usize,
}

#[derive(Deserialize, Serialize)]
pub(super) struct RuntimeEnvironment {
    platform: String,
    policy: String,
    wrapper_sha256: String,
    sandbox_sha256: Option<String>,
    launcher_sha256: Option<String>,
}

impl RuntimeEnvironment {
    fn capture(executed: bool) -> Self {
        use std::sync::OnceLock;
        static LAUNCHER_DIGEST: OnceLock<String> = OnceLock::new();
        static WRAPPER_SOURCE_DIGEST: OnceLock<String> = OnceLock::new();
        #[cfg(target_os = "linux")]
        use std::os::unix::fs::MetadataExt;
        #[cfg(target_os = "linux")]
        use std::sync::Mutex;
        #[cfg(target_os = "linux")]
        type ToolKey = (std::path::PathBuf, u64, u64, i64, i64, u64);
        #[cfg(target_os = "linux")]
        static SANDBOX_DIGEST_CACHE: OnceLock<Mutex<Option<(ToolKey, String)>>> = OnceLock::new();

        #[cfg(target_os = "linux")]
        fn digest_tool_cached(path: &Path) -> Option<String> {
            let meta = fs::metadata(path).ok()?;
            let key: ToolKey = (
                path.to_path_buf(),
                meta.dev(),
                meta.ino(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.len(),
            );
            let cache = SANDBOX_DIGEST_CACHE.get_or_init(|| Mutex::new(None));
            if let Ok(guard) = cache.lock()
                && let Some((cached_key, cached_digest)) = guard.as_ref()
                && *cached_key == key
            {
                return Some(cached_digest.clone());
            }
            let mut reader = File::open(path).ok()?.take(32 * 1024 * 1024 + 1);
            let mut hash = Sha256::new();
            let size = io::copy(&mut reader, &mut hash).ok()?;
            if size > 32 * 1024 * 1024 {
                return None;
            }
            let digest = format!("{:x}", hash.finalize());
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((key, digest.clone()));
            }
            Some(digest)
        }
        Self {
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            policy: caor_runtime::process::current_policy().as_str().into(),
            wrapper_sha256: WRAPPER_SOURCE_DIGEST
                .get_or_init(|| format!("{:x}", Sha256::digest(WRAPPER_SOURCE)))
                .clone(),
            #[cfg(target_os = "linux")]
            sandbox_sha256: executed
                .then(|| digest_tool_cached(&caor_runtime::process::resolve_bwrap()))
                .flatten(),
            #[cfg(not(target_os = "linux"))]
            sandbox_sha256: None,
            launcher_sha256: executed.then(|| {
                LAUNCHER_DIGEST
                    .get_or_init(|| format!("{:x}", Sha256::digest(WRAPPER)))
                    .clone()
            }),
        }
    }
}

pub(super) fn path(root: &Path, operation: &str) -> Result<std::path::PathBuf> {
    ensure!(
        operation.len() == 32 && operation.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid verification operation ID"
    );
    Ok(root
        .join(ARTIFACT_DIRECTORY)
        .join(format!("{operation}.json")))
}

pub(super) fn publish(root: &Path, manifest: &Manifest) -> Result<Artifact> {
    let path = path(root, &manifest.operation)?;
    let directory = path.parent().context("verification evidence directory")?;
    match fs::create_dir(directory) {
        Ok(()) => fs::set_permissions(directory, Permissions::from_mode(0o700))?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    ensure!(
        fs::symlink_metadata(directory)?.is_dir(),
        "invalid evidence directory"
    );
    let bytes = serde_json::to_vec(manifest)?;
    ensure!(
        bytes.len() <= MAX_ARTIFACT,
        "verification evidence exceeds metadata budget"
    );
    let mut receipt = tempfile::NamedTempFile::new_in(directory)?;
    receipt.write_all(&bytes)?;
    receipt.as_file().sync_all()?;
    receipt.persist_noclobber(&path)?;
    File::open(directory)?.sync_all()?;
    File::open(root)?.sync_all()?;
    Ok(Artifact {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes: bytes.len(),
    })
}

pub(super) fn load(root: &Path, operation: &str, sha: &str, size: usize) -> Result<Manifest> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(root, operation)?)?;
    ensure!(
        file.metadata()?.is_file() && size <= MAX_ARTIFACT,
        "invalid verification artifact"
    );
    let mut bytes = Vec::new();
    file.take(MAX_ARTIFACT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        size == bytes.len() && sha == format!("{:x}", Sha256::digest(&bytes)),
        "verification artifact size or digest mismatch"
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(manifest.operation == operation, "wrong artifact operation");
    Ok(manifest)
}

pub struct Execution<'a> {
    pub operation: &'a str,
    pub repo: &'a Path,
    pub worktree: Option<&'a Path>,
    pub seal: &'a Seal,
    pub scope_observation: Value,
}

pub fn execute(engine: &crate::engine::Engine, input: Execution<'_>) -> Result<Value> {
    let Execution {
        operation,
        repo,
        worktree,
        seal,
        mut scope_observation,
    } = input;
    let db = engine.connect()?;
    let (generation, epoch, instance, resource): (String, i64, String, String) = db.query_row(
        "SELECT o.generation,o.expected_epoch,o.claim_instance,m.resource_id FROM git_operation o
         JOIN managed_worktree m USING(worktree_id) WHERE o.operation_id=?1 AND o.phase='claimed'",
        [operation],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let cancelled = || -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM git_operation o JOIN managed_worktree m USING(worktree_id)
              LEFT JOIN attempt a ON a.id=m.owner_attempt_id WHERE o.operation_id=?1
              AND (a.cancel_requested=1 OR (o.principal LIKE 'grant:%' AND NOT EXISTS(
                SELECT 1 FROM agent_grant g JOIN grant_identity i ON i.grant_id=g.id
                WHERE 'grant:'||g.id=o.principal AND g.revoked=0 AND i.origin_generation=o.generation))))",
            [operation], |r| r.get(0),
        )?)
    };
    let environment = RuntimeEnvironment::capture(seal.profile.argv.is_some());
    let original_clean = match worktree {
        Some(path) => scope_observation["sealed"] == true && seal.matches_head(path)?,
        None => true,
    };
    let mut process = if !original_clean {
        // Existing working-tree commands may request diagnostic execution.
        // A diagnostic exit never becomes evidence for a committed candidate.
        if scope_observation["candidate_mode"] == "working_tree_diagnostic"
            && let (Some(path), Some(argv)) = (worktree, &seal.profile.argv)
        {
            let scratch = crate::maintenance::verification_scratch(engine.state_root())?;
            let result = run_diagnostic(
                scratch.path(),
                path,
                argv,
                seal.profile.timeout_ms,
                &cancelled,
            )?;
            scope_observation["test_exit_code"] = json!(result.exit_code);
        }
        ProcessEvidence::empty(Outcome::InputModified)
    } else {
        let checkout = crate::maintenance::verification_scratch(engine.state_root())?;
        match materialize(repo, &seal.tree, checkout.path()) {
            Ok(()) => run(
                checkout.path(),
                seal.profile.argv.as_deref(),
                seal.profile.timeout_ms,
                cancelled,
                failpoint,
            )?,
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "verification candidate materialization failed");
                ProcessEvidence::empty(Outcome::InfrastructureFailure)
            }
        }
    };
    if matches!(process.outcome, Outcome::Passed | Outcome::ScopeOnly) && cancelled()? {
        process.outcome = Outcome::Cancelled;
    }
    failpoint("verification_after_exit")?;
    if matches!(process.outcome, Outcome::Passed | Outcome::ScopeOnly)
        && let Some(path) = worktree
        && (!seal.matches_head(path)? || !git::git(path, &["status", "--porcelain"])?.is_empty())
    {
        process.outcome = Outcome::InputModified;
    }
    let manifest = Manifest {
        operation: operation.into(),
        generation,
        resource,
        epoch,
        instance,
        seal: seal.with_profile(ManifestProfile::Digest {
            sha256: seal.profile.digest()?,
        }),
        environment,
        process,
    };
    let artifact = publish(engine.state_root(), &manifest)?;
    failpoint("verification_artifact_published")?;
    let process = manifest.process;
    scope_observation["sealed"] = json!(matches!(
        process.outcome,
        Outcome::Passed | Outcome::ScopeOnly
    ));
    scope_observation["verification_outcome"] = json!(process.outcome);
    scope_observation["artifact"] = json!(artifact);
    scope_observation["output_counts"] = json!({"stdout":process.stdout_bytes, "stderr":process.stderr_bytes,
        "limited":process.output_limited});
    scope_observation["test_output"] = Value::Null; // No unsanitized verifier output is retained.
    if scope_observation["candidate_mode"] != "working_tree_diagnostic" {
        scope_observation["test_exit_code"] = json!(process.exit_code);
    }
    scope_observation["test_status"] = json!(match process.outcome {
        Outcome::Passed => "passed",
        Outcome::ScopeOnly => "not_requested",
        Outcome::Signaled => "no_exit_code",
        Outcome::Failed => "failed",
        _ => "unavailable",
    });
    Ok(scope_observation)
}

/// Register proof of the original claim and return whether its revision is still current.
pub fn register(
    db: &Connection,
    root: &Path,
    operation: &str,
    result: &Value,
    seal: Option<&Seal>,
) -> Result<bool> {
    let artifact: Artifact = serde_json::from_value(result["artifact"].clone())?;
    let manifest = load(root, operation, &artifact.sha256, artifact.bytes)?;
    let (generation, instance, resource, epoch, owned, current_revision) = db.query_row(
        "SELECT o.generation,o.claim_instance,m.resource_id,o.expected_epoch,
                    m.fencing_epoch=o.expected_epoch AND m.owner_generation=o.generation
                        AND m.owner_attempt_id IS s.attempt_id,
                    s.attempt_id IS NULL OR EXISTS(
                        SELECT 1 FROM task t WHERE t.id=s.task_id AND t.revision=s.task_rev)
             FROM git_operation o JOIN managed_worktree m USING(worktree_id)
             JOIN verification_seal s USING(operation_id) WHERE o.operation_id=?1",
        [operation],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, bool>(5)?,
            ))
        },
    )?;
    let matches_plan = match seal {
        Some(seal) => {
            manifest.seal == seal.with_profile(manifest.seal.profile.clone())
                && manifest.seal.profile.matches(&seal.profile)?
        }
        None => true,
    };
    ensure!(
        owned
            && manifest.generation == generation
            && manifest.instance == instance
            && manifest.resource == resource
            && manifest.epoch == epoch
            && matches_plan
            && json!(manifest.process.outcome) == result["verification_outcome"],
        "verification evidence no longer matches its claim"
    );
    let profile: Option<String> = db
        .query_row(
            "SELECT s.profile FROM verification_seal s
         WHERE s.operation_id=?1 AND s.base_oid=?2 AND s.commit_oid=?3 AND s.tree_oid=?4
           AND s.attempt_id IS ?5 AND s.task_id IS ?6 AND s.task_rev IS ?7",
            params![
                operation,
                manifest.seal.base,
                manifest.seal.commit,
                manifest.seal.tree,
                manifest.seal.attempt,
                manifest.seal.task,
                manifest.seal.revision
            ],
            |r| r.get(0),
        )
        .optional()?;
    let profile = profile.context("verification artifact differs from the persisted seal")?;
    ensure!(
        manifest
            .seal
            .profile
            .matches(&serde_json::from_str(&profile)?)?,
        "verification artifact differs from the persisted seal"
    );
    db.execute(
        "INSERT INTO verification_evidence(operation_id,execution_instance,outcome,exit_code,artifact_sha256,artifact_bytes) VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            operation,
            instance,
            json!(manifest.process.outcome).as_str(),
            manifest.process.exit_code,
            artifact.sha256,
            artifact.bytes as i64
        ],
    )?;
    Ok(current_revision)
}

pub(super) fn eligible(
    db: &Connection,
    worktree: i64,
    operation: Option<&str>,
) -> Result<Option<(String, String, String, usize)>> {
    Ok(db
        .query_row(
            "SELECT o.operation_id,s.commit_oid,e.artifact_sha256,e.artifact_bytes
         FROM verification_evidence e JOIN verification_seal s USING(operation_id)
         JOIN git_operation o USING(operation_id) JOIN history h ON h.generation=s.generation
         JOIN git_worktree w ON w.id=s.worktree_id JOIN managed_worktree m ON m.worktree_id=w.id
         WHERE s.worktree_id=?1 AND (?2 IS NULL OR o.operation_id=?2)
           AND h.mode='active' AND o.phase='applied' AND m.phase='usable'
           AND m.owner_generation=s.generation AND m.owner_attempt_id IS s.attempt_id
           AND (s.attempt_id IS NULL OR EXISTS(
               SELECT 1 FROM task t WHERE t.id=s.task_id AND t.revision=s.task_rev))
           AND s.commit_oid=w.candidate_oid AND w.state IN ('verified','retained')
           AND e.outcome IN ('passed','scope_only')
         ORDER BY s.resource_epoch DESC LIMIT 1",
            params![worktree, operation],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, u32>(3)? as usize,
                ))
            },
        )
        .optional()?)
}

pub(super) fn require_proof(
    db: &Connection,
    root: &Path,
    worktree: i64,
    existing: Option<&str>,
) -> Result<(String, String)> {
    let Some((operation, oid, sha, size)) = eligible(db, worktree, existing)? else {
        return reject(
            "VERIFICATION_FAILED",
            "no current sealed evidence for this candidate",
        );
    };
    let manifest = load(root, &operation, &sha, size).ok();
    require(
        manifest.as_ref().is_some_and(|m| m.seal.commit == oid),
        "VERIFICATION_FAILED",
        "required verification artifact is missing or corrupt",
    )?;
    let manifest = manifest.context("verification manifest")?;
    let checkout: String = db.query_row(
        "SELECT worktree_path FROM git_worktree WHERE id=?1",
        [worktree],
        |r| r.get(0),
    )?;
    let checkout = Path::new(&checkout);
    require(
        manifest.seal.matches_head(checkout)?
            && git::git(checkout, &["status", "--porcelain"])?.is_empty(),
        "STALE_CANDIDATE_OID",
        "candidate no longer matches the sealed checkout",
    )?;
    Ok((operation, oid))
}

#[derive(Serialize)]
pub struct ReviewCandidate {
    pub task_id: i64,
    pub task_rev: i64,
    pub attempt_id: i64,
    pub report_id: i64,
    pub candidate_oid: String,
    pub base_oid: String,
    pub operation_id: String,
    pub generation: String,
    pub scope: crate::worker_roles::RoleScope,
    #[serde(skip)]
    pub policy_revision: i64,
}

pub fn review_candidate(db: &Connection, attempt: i64) -> Result<Option<ReviewCandidate>> {
    let Some((mut item,scope))=db.query_row(
        "SELECT s.task_id,s.task_rev,s.attempt_id,b.report_id,s.commit_oid,s.base_oid,s.operation_id,s.generation,u.policy_revision,ar.scope
         FROM automation_review_assignment b JOIN verification_seal s USING(operation_id)
         JOIN automation_task_revision ar ON ar.task_id=s.task_id AND ar.task_rev=s.task_rev
         JOIN automation_run u ON u.id=ar.run_id WHERE b.reviewer_attempt=?1",
        [attempt],|r|Ok((ReviewCandidate{task_id:r.get(0)?,task_rev:r.get(1)?,attempt_id:r.get(2)?,
            report_id:r.get(3)?,candidate_oid:r.get(4)?,base_oid:r.get(5)?,operation_id:r.get(6)?,
            generation:r.get(7)?,policy_revision:r.get(8)?,scope:crate::worker_roles::RoleScope::ReadOnly},r.get::<_,String>(9)?))).optional()? else {return Ok(None)};
    item.scope = serde_json::from_str(&scope)?;
    Ok(Some(item))
}

pub fn check_review(db: &Connection, root: &Path, attempt: i64, grant: Option<i64>) -> Result<()> {
    let proof=db.query_row(
        "SELECT v.operation_id,e.artifact_sha256,e.artifact_bytes FROM automation_review_assignment b
         JOIN attempt a ON a.id=b.reviewer_attempt AND a.scope_kind='read_only' AND a.cancel_requested=0
         JOIN automation_verified_candidate v ON v.reviewer_task=a.task_id AND v.reviewer_rev=a.task_rev
           AND v.report_id=b.report_id AND v.operation_id=b.operation_id
         JOIN verification_evidence e ON e.operation_id=b.operation_id
         JOIN attempt_identity i ON i.attempt_id=a.id AND i.origin_generation=v.generation
         WHERE a.id=?1 AND NOT EXISTS(SELECT 1 FROM attempt n WHERE n.task_id=a.task_id AND n.id>a.id)
           AND ((?2 IS NULL AND a.state='queued') OR (a.state='active' AND EXISTS(
               SELECT 1 FROM agent_grant g JOIN provider_run p ON p.grant_id=g.id
               JOIN run_identity ri ON ri.run_id=p.id AND ri.origin_generation=v.generation
               JOIN provider_session ps ON ps.grant_id=g.id AND ps.provider=p.provider AND ps.profile_revision=p.profile_revision
               WHERE g.id=?2 AND g.attempt_id=a.id AND g.revoked=0 AND p.state='ready')))",
        params![attempt,grant],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,u32>(2)?))).optional()?;
    let Some((op, sha, size)) = proof else {
        return reject(
            "STALE_ATTEMPT",
            "review requires the current verified candidate and assignment",
        );
    };
    require(
        load(root, &op, &sha, size as usize).is_ok(),
        "VERIFICATION_FAILED",
        "review evidence is missing or corrupt",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, FakeProvider};
    use crate::protocol::{Actor, Request, ScopedRequest};

    #[test]
    fn reads_legacy_manual_manifest_with_original_profile() {
        let root = tempfile::tempdir().unwrap();
        let operation = "0123456789abcdef0123456789abcdef";
        let mut bytes = serde_json::to_vec(&json!({
            "operation": operation, "generation": "generation", "resource": "resource",
            "epoch": 1, "instance": "instance",
            "seal": {
                "attempt": 1, "task": 1, "revision": 1, "stable_attempt": "attempt",
                "base": "base", "commit": "candidate", "tree": "tree", "branch": "candidate",
                "profile": {"revision": 1, "argv": ["/bin/true"], "timeout_ms": 10}
            },
            "environment": RuntimeEnvironment::capture(false),
            "process": ProcessEvidence::empty(Outcome::ScopeOnly)
        }))
        .unwrap();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let path = path(root.path(), operation).unwrap();
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, &bytes).unwrap();
        let manifest = load(root.path(), operation, &sha, bytes.len()).unwrap();
        assert_eq!(manifest.seal.commit, "candidate");
        assert!(
            manifest
                .seal
                .profile
                .matches(&Profile::new(Some(vec!["/bin/true".into()]), Some(10)).unwrap())
                .unwrap()
        );
        bytes[0] = b'[';
        fs::write(&path, &bytes).unwrap();
        assert!(load(root.path(), operation, &sha, bytes.len()).is_err());
    }

    fn req(id: &str, op: &str, body: Option<Value>) -> Request {
        let mut obj = json!({"v": 1, "request_id": id, "op": op});
        if let Some(b) = body {
            obj["body"] = b;
        }
        serde_json::from_value(obj).unwrap()
    }

    #[test]
    fn any_pending_for_reported_attempts_tracks_planned_and_abandoned() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let repo = root.path().join("repo");
        let wt = root.path().join("wt");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        git::git(&repo, &["init", "-b", "main"]).unwrap();
        git::git(&repo, &["config", "user.name", "Fixture"]).unwrap();
        git::git(&repo, &["config", "user.email", "fixture@local"]).unwrap();
        fs::write(
            repo.join("calculator.py"),
            "def add(a, b):\n    return a - b\n",
        )
        .unwrap();
        git::git(&repo, &["add", "."]).unwrap();
        git::git(&repo, &["commit", "-m", "base"]).unwrap();
        let base_oid = git::git(&repo, &["rev-parse", "HEAD"]).unwrap();

        let engine = Engine::initialize(&state).unwrap();
        let provider = FakeProvider::new(&state).unwrap();

        engine
            .handle(
                Actor::Operator,
                req(
                    "open",
                    "objective.open",
                    Some(json!({"goal": "Gate test", "criterion": "Pending check"})),
                ),
                &provider,
            )
            .unwrap();
        let sup = engine
            .handle(
                Actor::Operator,
                req(
                    "sg",
                    "grant.issue",
                    Some(json!({"scope": {"role": "supervisor"}})),
                ),
                &provider,
            )
            .unwrap()["result"]["grant"]
            .as_str()
            .unwrap()
            .to_owned();
        let tid = engine
            .handle_scoped(
                ScopedRequest {
                    grant: sup.clone(),
                    request: req(
                        "t1",
                        "task.create",
                        Some(json!({"brief": "Fix", "criterion": "Done"})),
                    ),
                },
                &provider,
            )
            .unwrap()["result"]["task_id"]
            .as_i64()
            .unwrap();
        let aid = engine
            .handle_scoped(
                ScopedRequest {
                    grant: sup,
                    request: req(
                        "a1",
                        "task.assign",
                        Some(json!({"task_id": tid, "task_rev": 1, "role": "reader"})),
                    ),
                },
                &provider,
            )
            .unwrap()["result"]["attempt_id"]
            .as_i64()
            .unwrap();
        assert!(engine.drive_one(&provider).unwrap());
        let wg = engine
            .handle(
                Actor::Operator,
                req(
                    "wg",
                    "grant.issue",
                    Some(json!({"scope": {"role": "worker", "attempt_id": aid, "task_rev": 1}})),
                ),
                &provider,
            )
            .unwrap()["result"]["grant"]
            .as_str()
            .unwrap()
            .to_owned();
        let wt_id = engine
            .handle(
                Actor::Operator,
                req(
                    "prep",
                    "git.worktree_prepare",
                    Some(json!({
                        "repo_path": repo,
                        "attempt_id": aid,
                        "worktree_path": wt,
                        "branch": "task-1",
                        "base_rev": base_oid,
                        "work_scope": "calculator.py",
                    })),
                ),
                &provider,
            )
            .unwrap()["result"]["worktree_id"]
            .as_i64()
            .unwrap();
        fs::write(
            wt.join("calculator.py"),
            "def add(a, b):\n    return a + b\n",
        )
        .unwrap();
        let cand_oid = engine
            .handle_scoped(
                ScopedRequest {
                    grant: wg.clone(),
                    request: req(
                        "c1",
                        "git.candidate_commit",
                        Some(json!({"worktree_path": wt, "attempt_id": aid, "message": "Fix"})),
                    ),
                },
                &provider,
            )
            .unwrap()["result"]["candidate_oid"]
            .as_str()
            .unwrap()
            .to_owned();
        let tree_oid = git::git(&wt, &["rev-parse", "HEAD^{tree}"]).unwrap();
        engine
            .handle_scoped(
                ScopedRequest {
                    grant: wg,
                    request: req(
                        "r1",
                        "report.submit",
                        Some(json!({
                            "attempt_id": aid,
                            "task_id": tid,
                            "task_rev": 1,
                            "kind": "final",
                            "summary": "Fixed"
                        })),
                    ),
                },
                &provider,
            )
            .unwrap();

        let conn = engine.connect().unwrap();
        let unscheduled = status_for_attempt(&conn, aid, None).unwrap();
        assert_eq!(unscheduled["status"], "missing");
        assert_eq!(unscheduled["pending"], false);
        assert!(unscheduled["verification_operation_id"].is_null());
        assert!(!any_pending_for_reported_attempts(&conn).unwrap());
        assert!(any_awaiting_verification_for_reported_attempts(&conn).unwrap());

        let (generation, repo_id, epoch): (String, i64, i64) = conn
            .query_row(
                "SELECT m.owner_generation, m.repo_id, m.fencing_epoch
                 FROM managed_worktree m WHERE m.worktree_id=?1",
                [wt_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO command_key(generation, principal, request_id, command)
             VALUES (?1, 'operator', 'gate-verify', 'git.worktree_verify')",
            [&generation],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO git_operation(operation_id, repo_id, worktree_id, generation, principal, request_id, expected_epoch, kind, plan, phase)
             VALUES ('op-gate', ?1, ?2, ?3, 'operator', 'gate-verify', ?4, 'verify', '{}', 'planned')",
            params![repo_id, wt_id, &generation, epoch],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_seal(operation_id, worktree_id, generation, resource_epoch, attempt_id, task_id, task_rev, base_oid, commit_oid, tree_oid, profile)
             VALUES ('op-gate', ?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, '{}')",
            params![wt_id, &generation, epoch, aid, tid, &base_oid, &cand_oid, &tree_oid],
        )
        .unwrap();

        let planned = status_for_attempt(&conn, aid, None).unwrap();
        assert_eq!(planned["status"], "pending");
        assert_eq!(planned["pending"], true);
        assert!(any_pending_for_reported_attempts(&conn).unwrap());
        assert!(any_awaiting_verification_for_reported_attempts(&conn).unwrap());

        conn.execute(
            "UPDATE git_operation SET phase='claimed', claim_instance='inst-1' WHERE operation_id='op-gate'",
            [],
        )
        .unwrap();
        let claimed = status_for_attempt(&conn, aid, None).unwrap();
        assert_eq!(claimed["status"], "pending");
        assert_eq!(claimed["pending"], true);
        assert!(any_pending_for_reported_attempts(&conn).unwrap());
        assert!(any_awaiting_verification_for_reported_attempts(&conn).unwrap());

        conn.execute(
            "UPDATE git_operation SET phase='unresolved', evidence='{\"reason\":\"uncertain\"}' WHERE operation_id='op-gate'",
            [],
        )
        .unwrap();
        let unresolved = status_for_attempt(&conn, aid, None).unwrap();
        assert_eq!(unresolved["status"], "inconclusive");
        assert_eq!(unresolved["pending"], false);
        assert!(!any_pending_for_reported_attempts(&conn).unwrap());
        assert!(!any_awaiting_verification_for_reported_attempts(&conn).unwrap());

        conn.execute(
            "UPDATE git_operation SET phase='abandoned', evidence='{\"reason\":\"done\"}' WHERE operation_id='op-gate'",
            [],
        )
        .unwrap();
        let abandoned = status_for_attempt(&conn, aid, None).unwrap();
        assert_eq!(abandoned["status"], "missing");
        assert_eq!(abandoned["verification_phase"], "abandoned");
        assert!(!any_pending_for_reported_attempts(&conn).unwrap());
        assert!(!any_awaiting_verification_for_reported_attempts(&conn).unwrap());

        // Read-only reported attempt never blocks continuation.
        let ro_status = json!({
            "status": "not_required",
            "required": false,
            "pending": false,
            "candidate_oid": null,
            "verification_operation_id": null,
        });
        assert!(!is_awaiting_verification(&ro_status));
    }
}
