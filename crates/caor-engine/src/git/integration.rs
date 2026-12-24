//! Automated scratch integration merge train (`Action::Integrate`).
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::engine::{Engine, reject, require};
use crate::git_delivery as git;
use crate::verification;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationInput {
    pub task_id: i64,
    pub task_rev: i64,
    pub report_id: i64,
    pub attempt_id: i64,
    pub worktree_id: i64,
    pub commit_oid: String,
    pub work_scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationPlan {
    pub integration_id: i64,
    pub run_id: i64,
    pub base_oid: String,
    pub inputs: Vec<IntegrationInput>,
    pub profile: crate::verification::Profile,
}

pub fn integration_ref(operation_id: &str) -> String {
    format!("refs/caor/integration/{operation_id}")
}

fn sorted_inputs(inputs: &[IntegrationInput]) -> Vec<IntegrationInput> {
    let mut sorted = inputs.to_vec();
    sorted.sort_by(|a, b| {
        a.task_id
            .cmp(&b.task_id)
            .then_with(|| a.task_rev.cmp(&b.task_rev))
            .then_with(|| a.report_id.cmp(&b.report_id))
            .then_with(|| a.attempt_id.cmp(&b.attempt_id))
            .then_with(|| a.worktree_id.cmp(&b.worktree_id))
            .then_with(|| a.commit_oid.cmp(&b.commit_oid))
            .then_with(|| a.work_scope.cmp(&b.work_scope))
    });
    sorted
}

pub fn compute_input_digest(base_oid: &str, inputs: &[IntegrationInput]) -> (String, String) {
    let sorted = sorted_inputs(inputs);
    let canonical_json =
        serde_json::to_string(&sorted).expect("IntegrationInput serialization cannot fail");
    let mut hasher = Sha256::new();
    hasher.update(base_oid.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical_json.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    (digest, canonical_json)
}

pub fn perform_integration(
    engine: &Engine,
    operation_id: &str,
    repo: &Path,
    plan: &IntegrationPlan,
) -> Result<Value> {
    require(
        !plan.inputs.is_empty(),
        "INVALID_REQUEST",
        "integration plan requires at least one input candidate",
    )?;
    require(
        plan.profile.has_argv(),
        "VERIFICATION_REQUIRED",
        "integration verification requires an explicit verifier command",
    )?;
    let inputs = sorted_inputs(&plan.inputs);
    let scratch = tempfile::tempdir()?;
    let wt_canon = git::scratch_repo(repo, scratch.path())?;
    git::git(
        &wt_canon,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "checkout",
            "--quiet",
            "--detach",
            &plan.base_oid,
        ],
    )?;

    for input in &inputs {
        let merge_res = Command::new("/usr/bin/git")
            .arg("-C")
            .arg(&wt_canon)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Orchestration Integrator")
            .env("GIT_AUTHOR_EMAIL", "integrator@orchestration.local")
            .env("GIT_COMMITTER_NAME", "Orchestration Integrator")
            .env("GIT_COMMITTER_EMAIL", "integrator@orchestration.local")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "merge",
                "--no-edit",
                "--no-ff",
                &input.commit_oid,
            ])
            .output()?;
        if !merge_res.status.success() {
            let unmerged = git::git_raw(&wt_canon, &["ls-files", "-u"])
                .map(|out| {
                    out.status.success() && out.stdout.iter().any(|b| !b.is_ascii_whitespace())
                })
                .unwrap_or(false);
            let _ = git::git_raw(&wt_canon, &["merge", "--abort"]);
            if merge_res.status.code() == Some(1) && unmerged {
                return Ok(json!({
                    "integration_id": plan.integration_id,
                    "run_id": plan.run_id,
                    "base_oid": plan.base_oid,
                    "outcome": "conflict",
                    "verification_outcome": "conflict",
                    "combined_oid": Value::Null,
                    "integration_ref": Value::Null,
                    "tree_oid": Value::Null,
                    "sealed": false,
                    "error_reason": "merge_conflict",
                    "conflict_task_id": input.task_id,
                    "conflict_commit_oid": input.commit_oid,
                }));
            }
            let stderr = String::from_utf8_lossy(&merge_res.stderr);
            anyhow::bail!(
                "git merge failed (exit {:?}): {}",
                merge_res.status.code(),
                stderr.trim()
            );
        }
    }

    let combined_oid = git::git(&wt_canon, &["rev-parse", "HEAD"])?;
    require(
        git::is_ancestor(&wt_canon, &plan.base_oid, &combined_oid)?,
        "FORGED_EVIDENCE",
        "combined integration commit must descend from base_oid",
    )?;
    for input in &inputs {
        require(
            git::is_ancestor(&wt_canon, &input.commit_oid, &combined_oid)?,
            "FORGED_EVIDENCE",
            "combined integration commit must descend from every input candidate",
        )?;
    }
    let tree_oid = git::git(
        &wt_canon,
        &["rev-parse", &format!("{combined_oid}^{{tree}}")],
    )?;

    let primary_worktree_id = inputs
        .iter()
        .map(|i| i.worktree_id)
        .min()
        .context("integration inputs must be non-empty")?;
    crate::git_operations::failpoint("verification_before_sealing")?;
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let seal = verification::Seal::capture(
        &tx,
        primary_worktree_id,
        &wt_canon,
        &plan.base_oid,
        &combined_oid,
        plan.profile.clone(),
    )?;
    seal.record(&tx, operation_id)?;
    crate::git_operations::failpoint("verification_after_sealing")?;
    tx.commit()?;

    let mut result = verification::execute(
        engine,
        verification::Execution {
            operation: operation_id,
            repo: &wt_canon,
            worktree: None,
            seal: &seal,
            scope_observation: json!({}),
        },
    )?;

    let raw_outcome = result["verification_outcome"]
        .as_str()
        .unwrap_or("infrastructure_failure");
    let (outcome, error_reason) = match raw_outcome {
        "passed" => ("passed", None),
        "scope_only" => ("inconclusive", Some("integration_scope_only_forbidden")),
        "failed" => ("failed", Some("integration_verification_failed")),
        _ => (
            "inconclusive",
            Some("integration_verification_inconclusive"),
        ),
    };

    if matches!(outcome, "passed" | "failed") {
        let iref = integration_ref(operation_id);
        let refspec = format!("{combined_oid}:{iref}");
        git::git(
            repo,
            &[
                "-c",
                "core.fsync=all",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--",
                wt_canon.to_str().context("scratch checkout path")?,
                &refspec,
            ],
        )?;
        result["combined_oid"] = json!(combined_oid);
        result["integration_ref"] = json!(iref);
        result["tree_oid"] = json!(tree_oid);
    } else {
        result["combined_oid"] = Value::Null;
        result["integration_ref"] = Value::Null;
        result["tree_oid"] = Value::Null;
        result["sealed"] = json!(false);
    }

    result["integration_id"] = json!(plan.integration_id);
    result["run_id"] = json!(plan.run_id);
    result["base_oid"] = json!(plan.base_oid);
    result["outcome"] = json!(outcome);
    result["error_reason"] = json!(error_reason);
    Ok(result)
}

pub fn revalidate_integration(repo: &Path, plan: &IntegrationPlan, result: &Value) -> Result<()> {
    let outcome = result["outcome"].as_str().unwrap_or("inconclusive");
    if !matches!(outcome, "passed" | "failed") {
        return Ok(());
    }
    let oid = result["combined_oid"]
        .as_str()
        .context("combined integration OID")?;
    let tree = result["tree_oid"]
        .as_str()
        .context("combined integration tree")?;
    let iref = result["integration_ref"]
        .as_str()
        .context("integration ref")?;
    let ref_ok = git::resolve_ref_oid(repo, iref)? == oid;
    let tree_ok = verification::tree_matches(repo, oid, tree)?;
    let base_ok = git::is_ancestor(repo, &plan.base_oid, oid)?;
    let mut inputs_ok = true;
    for input in &plan.inputs {
        if !git::is_ancestor(repo, &input.commit_oid, oid)? {
            inputs_ok = false;
            break;
        }
    }
    if !(ref_ok && tree_ok && base_ok && inputs_ok) {
        return reject(
            "STALE_CANDIDATE_OID",
            "combined integration candidate or ref changed",
        );
    }
    Ok(())
}

pub fn settle_integration(
    db: &Connection,
    operation_id: &str,
    plan: &IntegrationPlan,
    evidence: &Value,
) -> Result<()> {
    let outcome = evidence["outcome"]
        .as_str()
        .context("integration outcome")?;
    let (combined_oid, iref) = if matches!(outcome, "passed" | "failed") {
        (
            evidence["combined_oid"].as_str(),
            evidence["integration_ref"].as_str(),
        )
    } else {
        (None, None)
    };
    let error_reason = evidence["error_reason"].as_str();
    let updated = db.execute(
        "UPDATE automation_integration
         SET outcome=?2, combined_oid=?3, integration_ref=?4, error_reason=?5, settled_at=unixepoch()
         WHERE id=?1 AND operation_id=?6 AND outcome='pending'",
        params![
            plan.integration_id,
            outcome,
            combined_oid,
            iref,
            error_reason,
            operation_id
        ],
    )?;
    ensure!(
        updated == 1,
        "automation_integration row is no longer pending"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use crate::git_delivery as git;
    use crate::history::History;
    use crate::verification::Profile;

    fn git_ok(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_repo(dir: &Path) -> (String, String, String, String) {
        git_ok(dir, &["init", "-b", "main"]);
        fs::write(dir.join("shared.txt"), "base\n").unwrap();
        fs::create_dir_all(dir.join("code/a")).unwrap();
        fs::create_dir_all(dir.join("code/b")).unwrap();
        fs::write(dir.join("code/a/a.txt"), "init-a\n").unwrap();
        fs::write(dir.join("code/b/b.txt"), "init-b\n").unwrap();
        git_ok(dir, &["add", "."]);
        git_ok(dir, &["commit", "-m", "base"]);
        let base_oid = git_ok(dir, &["rev-parse", "HEAD"]);

        // Disjoint branch A
        git_ok(dir, &["checkout", "-b", "branch-a", &base_oid]);
        fs::write(dir.join("code/a/a.txt"), "change-a\n").unwrap();
        git_ok(dir, &["add", "code/a/a.txt"]);
        git_ok(dir, &["commit", "-m", "commit-a"]);
        let oid_a = git_ok(dir, &["rev-parse", "HEAD"]);

        // Disjoint branch B
        git_ok(dir, &["checkout", "-b", "branch-b", &base_oid]);
        fs::write(dir.join("code/b/b.txt"), "change-b\n").unwrap();
        git_ok(dir, &["add", "code/b/b.txt"]);
        git_ok(dir, &["commit", "-m", "commit-b"]);
        let oid_b = git_ok(dir, &["rev-parse", "HEAD"]);

        // Conflicting branch C (edits code/a/a.txt differently)
        git_ok(dir, &["checkout", "-b", "branch-c", &base_oid]);
        fs::write(dir.join("code/a/a.txt"), "conflict-c\n").unwrap();
        git_ok(dir, &["add", "code/a/a.txt"]);
        git_ok(dir, &["commit", "-m", "commit-c"]);
        let oid_c = git_ok(dir, &["rev-parse", "HEAD"]);

        git_ok(dir, &["checkout", "main"]);
        (base_oid, oid_a, oid_b, oid_c)
    }

    fn setup_claimed_op(
        engine: &Engine,
        repo: &Path,
        op_id: &str,
        base_oid: &str,
        inputs: &[IntegrationInput],
        profile: &Profile,
    ) -> IntegrationPlan {
        let mut db = engine.connect().unwrap();
        let history = History::load(&db).unwrap();
        let generation = history.id.generation;
        let (canonical_root, common_dir) = git::canonicalize_repo(repo).unwrap();
        let wt1_path = repo.parent().unwrap().join(format!("wt-{op_id}-1"));
        let wt2_path = repo.parent().unwrap().join(format!("wt-{op_id}-2"));

        let plan = IntegrationPlan {
            integration_id: 0,
            run_id: 0,
            base_oid: base_oid.to_owned(),
            inputs: inputs.to_vec(),
            profile: profile.clone(),
        };
        let (digest, inputs_json) = compute_input_digest(base_oid, inputs);

        let tx = db.transaction().unwrap();
        let repo_id: i64 = tx
            .query_row(
                "INSERT INTO git_repo(canonical_root, git_common_dir)
                 VALUES (?1, ?2)
                 ON CONFLICT(canonical_root) DO UPDATE SET git_common_dir=excluded.git_common_dir
                 RETURNING id",
                rusqlite::params![
                    canonical_root.to_str().unwrap(),
                    common_dir.to_str().unwrap()
                ],
                |r| r.get(0),
            )
            .unwrap();
        let mut worktree_ids = Vec::new();
        for (idx, wt_path) in [wt1_path, wt2_path].iter().enumerate() {
            let wt_id: i64 = tx
                .query_row(
                    "INSERT INTO git_worktree(repo_id, worktree_path, branch, base_oid, work_scope, state)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'prepared')
                     RETURNING id",
                    rusqlite::params![
                        repo_id,
                        wt_path.to_str().unwrap(),
                        format!("task/{op_id}/{}", idx + 1),
                        base_oid,
                        format!("code/{}", if idx == 0 { "a" } else { "b" })
                    ],
                    |r| r.get(0),
                )
                .unwrap();
            let wt_resource = format!("wt:{op_id}:{}", idx + 1);
            tx.execute(
                "INSERT INTO managed_worktree(worktree_id, repo_id, resource_id, owner_generation, fencing_epoch, phase, directory_identity, registration_identity, repo_identity)
                 VALUES (?1, ?2, ?3, ?4, 1, 'usable', '[1,1]', '{}', '[1,2]')",
                rusqlite::params![wt_id, repo_id, wt_resource, generation],
            )
            .unwrap();
            worktree_ids.push(wt_id);
        }

        let mut bound_inputs = inputs.to_vec();
        bound_inputs[0].worktree_id = worktree_ids[0];
        bound_inputs[1].worktree_id = worktree_ids[1];
        let _ = (digest, inputs_json);
        let (digest, inputs_json) = compute_input_digest(base_oid, &bound_inputs);

        tx.execute(
            "INSERT OR IGNORE INTO objective(id, goal, criterion) VALUES (1, 'test', 'pass')",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT OR IGNORE INTO automation_policy(generation, revision, repo_id, repo_identity, policy)
             VALUES (?1, 1, ?2, '{}', '{}')",
            rusqlite::params![generation, repo_id],
        )
        .unwrap();
        tx.execute(
            "INSERT OR IGNORE INTO automation_run(generation, objective_id, policy_revision, base_oid, profile_snapshots, verifier_snapshot, runtime_snapshot)
             VALUES (?1, 1, 1, ?2, '{}', '{\"test_argv\":[\"sh\",\"-c\",\"true\"]}', '{}')",
            rusqlite::params![generation, base_oid],
        )
        .unwrap();
        let run_id: i64 = tx
            .query_row(
                "SELECT id FROM automation_run WHERE objective_id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let req_id = format!("req-{op_id}");
        tx.execute(
            "INSERT INTO command_key(generation, principal, request_id, command)
             VALUES (?1, 'operator', ?2, 'git.integrate')",
            rusqlite::params![generation, req_id],
        )
        .unwrap();
        tx.execute(
            "UPDATE git_operation SET phase='applied', evidence='{}'
             WHERE repo_id=?1 AND phase='claimed'",
            rusqlite::params![repo_id],
        )
        .unwrap();
        tx.execute(
            "DELETE FROM git_repo_fence WHERE repo_id=?1",
            rusqlite::params![repo_id],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO git_operation(operation_id, repo_id, worktree_id, generation, principal, request_id, expected_epoch, kind, plan, phase, claim_instance)
             VALUES (?1, ?2, ?3, ?4, 'operator', ?5, 1, 'integrate', '{}', 'claimed', 'inst-1')",
            rusqlite::params![op_id, repo_id, worktree_ids[0], generation, req_id],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO git_repo_fence(repo_id, operation_id) VALUES (?1, ?2)",
            rusqlite::params![repo_id, op_id],
        )
        .unwrap();
        let integration_id: i64 = tx
            .query_row(
                "INSERT INTO automation_integration(run_id, generation, base_oid, input_digest, inputs_json, operation_id, outcome)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')
                 RETURNING id",
                rusqlite::params![run_id, generation, base_oid, digest, inputs_json, op_id],
                |r| r.get(0),
            )
            .unwrap();
        tx.commit().unwrap();

        IntegrationPlan {
            integration_id,
            run_id,
            base_oid: plan.base_oid,
            inputs: bound_inputs,
            profile: plan.profile,
        }
    }

    #[test]
    fn compute_input_digest_is_order_independent_and_sensitive_to_oid() {
        let a = IntegrationInput {
            task_id: 1,
            task_rev: 1,
            report_id: 10,
            attempt_id: 100,
            worktree_id: 1000,
            commit_oid: "1111111111111111111111111111111111111111".into(),
            work_scope: "code/a".into(),
        };
        let b = IntegrationInput {
            task_id: 2,
            task_rev: 1,
            report_id: 20,
            attempt_id: 200,
            worktree_id: 2000,
            commit_oid: "2222222222222222222222222222222222222222".into(),
            work_scope: "code/b".into(),
        };
        let base = "0000000000000000000000000000000000000000";

        let (d_ab, json_ab) = compute_input_digest(base, &[a.clone(), b.clone()]);
        let (d_ba, json_ba) = compute_input_digest(base, &[b.clone(), a.clone()]);
        assert_eq!(d_ab, d_ba, "digest must not depend on input order");
        assert_eq!(json_ab, json_ba, "canonical JSON must be sorted by task_id");
        assert_eq!(d_ab.len(), 64, "digest must be SHA-256 hex");

        let mut a_mod = a.clone();
        a_mod.commit_oid = "3333333333333333333333333333333333333333".into();
        let (d_mod, _) = compute_input_digest(base, &[a_mod, b.clone()]);
        assert_ne!(d_ab, d_mod, "changing commit_oid must change digest");

        let (d_base, _) = compute_input_digest("ffffffffffffffffffffffffffffffffffffffff", &[a, b]);
        assert_ne!(d_ab, d_base, "changing base_oid must change digest");
    }

    #[test]
    fn perform_integration_handles_pass_semantic_failure_conflict_and_inconclusive() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let state_root = tmp.path().join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let (base_oid, oid_a, oid_b, oid_c) = init_repo(&repo);
        let engine = Engine::initialize(&state_root).unwrap();

        let make_inputs = |oid1: &str, oid2: &str, base_report: i64| {
            vec![
                IntegrationInput {
                    task_id: 1,
                    task_rev: 1,
                    report_id: base_report,
                    attempt_id: 100,
                    worktree_id: 0,
                    commit_oid: oid1.to_owned(),
                    work_scope: "code/a".into(),
                },
                IntegrationInput {
                    task_id: 2,
                    task_rev: 1,
                    report_id: base_report + 1,
                    attempt_id: 200,
                    worktree_id: 0,
                    commit_oid: oid2.to_owned(),
                    work_scope: "code/b".into(),
                },
            ]
        };

        // 1. Clean merge + passing test
        let pass_profile =
            Profile::new(Some(vec!["sh".into(), "-c".into(), "true".into()]), None).unwrap();
        let pass_plan = setup_claimed_op(
            &engine,
            &repo,
            "11111111111111111111111111111111",
            &base_oid,
            &make_inputs(&oid_a, &oid_b, 10),
            &pass_profile,
        );
        let pass_res = perform_integration(
            &engine,
            "11111111111111111111111111111111",
            &repo,
            &pass_plan,
        )
        .unwrap();
        assert_eq!(pass_res["outcome"], "passed");
        let pass_oid = pass_res["combined_oid"].as_str().unwrap();
        let pass_ref = integration_ref("11111111111111111111111111111111");
        assert_eq!(git::resolve_ref_oid(&repo, &pass_ref).unwrap(), pass_oid);
        assert!(git::is_ancestor(&repo, &oid_a, pass_oid).unwrap());
        assert!(git::is_ancestor(&repo, &oid_b, pass_oid).unwrap());
        revalidate_integration(&repo, &pass_plan, &pass_res).unwrap();
        let db = engine.connect().unwrap();
        settle_integration(
            &db,
            "11111111111111111111111111111111",
            &pass_plan,
            &pass_res,
        )
        .unwrap();
        let (outcome, stored_ref): (String, Option<String>) = db
            .query_row(
                "SELECT outcome, integration_ref FROM automation_integration WHERE id=?1",
                [pass_plan.integration_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(outcome, "passed");
        assert_eq!(stored_ref.as_deref(), Some(pass_ref.as_str()));

        // 2. Clean merge + failing test
        let fail_profile =
            Profile::new(Some(vec!["sh".into(), "-c".into(), "false".into()]), None).unwrap();
        let fail_plan = setup_claimed_op(
            &engine,
            &repo,
            "22222222222222222222222222222222",
            &base_oid,
            &make_inputs(&oid_a, &oid_b, 30),
            &fail_profile,
        );
        let fail_res = perform_integration(
            &engine,
            "22222222222222222222222222222222",
            &repo,
            &fail_plan,
        )
        .unwrap();
        assert_eq!(fail_res["outcome"], "failed");
        assert_eq!(fail_res["error_reason"], "integration_verification_failed");
        let fail_oid = fail_res["combined_oid"].as_str().unwrap();
        let fail_ref = integration_ref("22222222222222222222222222222222");
        assert_eq!(git::resolve_ref_oid(&repo, &fail_ref).unwrap(), fail_oid);
        revalidate_integration(&repo, &fail_plan, &fail_res).unwrap();

        // 3. Merge conflict
        let conflict_plan = setup_claimed_op(
            &engine,
            &repo,
            "33333333333333333333333333333333",
            &base_oid,
            &make_inputs(&oid_a, &oid_c, 50),
            &pass_profile,
        );
        let conflict_res = perform_integration(
            &engine,
            "33333333333333333333333333333333",
            &repo,
            &conflict_plan,
        )
        .unwrap();
        assert_eq!(conflict_res["outcome"], "conflict");
        assert!(conflict_res["combined_oid"].is_null());
        assert_eq!(
            git::resolve_ref_oid(&repo, &integration_ref("33333333333333333333333333333333"))
                .unwrap(),
            "0000000000000000000000000000000000000000"
        );

        // 4. Inconclusive verification (timeout)
        let inc_profile = Profile::new(
            Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            Some(100),
        )
        .unwrap();
        let inc_plan = setup_claimed_op(
            &engine,
            &repo,
            "44444444444444444444444444444444",
            &base_oid,
            &make_inputs(&oid_a, &oid_b, 70),
            &inc_profile,
        );
        let inc_res = perform_integration(
            &engine,
            "44444444444444444444444444444444",
            &repo,
            &inc_plan,
        )
        .unwrap();
        assert_eq!(inc_res["outcome"], "inconclusive");
        assert!(inc_res["combined_oid"].is_null());
        assert_eq!(
            git::resolve_ref_oid(&repo, &integration_ref("44444444444444444444444444444444"))
                .unwrap(),
            "0000000000000000000000000000000000000000"
        );

        // Ensure main branch was never mutated
        let main_path = PathBuf::from(&repo);
        assert_eq!(
            git::resolve_ref_oid(&main_path, "refs/heads/main").unwrap(),
            base_oid
        );
    }
}
