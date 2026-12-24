use super::*;

pub(super) const RECONCILIATION_SCOPE: &str = "
    FROM git_operation o JOIN command_reply r USING(generation,principal,request_id)
         JOIN managed_worktree m ON m.worktree_id=o.worktree_id AND m.owner_generation=o.generation
            AND m.fencing_epoch=o.expected_epoch AND m.phase='quarantined'
         JOIN git_repo_fence f ON f.operation_id=o.operation_id
         JOIN history h ON h.generation=o.generation AND h.mode='active'
         WHERE o.operation_id=?1 AND o.phase='unresolved' AND o.claim_instance IS NOT NULL
           AND (o.kind NOT IN ('verify','author') OR o.principal IN ('operator','supervisor','worker') OR EXISTS(
               SELECT 1 FROM agent_grant g JOIN grant_identity gi ON gi.grant_id=g.id
               WHERE 'grant:'||g.id=o.principal AND g.revoked=0 AND gi.origin_generation=o.generation))
           AND (o.kind='cleanup' OR m.owner_attempt_id IS NULL OR EXISTS (
               SELECT 1 FROM attempt a WHERE a.id=m.owner_attempt_id
                  AND a.cancel_requested=0 AND a.state NOT IN ('cancelling','cancelled','failed')))";

pub fn has_reconciliation_scope(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 {RECONCILIATION_SCOPE})"),
        [id],
        |row| row.get(0),
    )?)
}

pub fn reconcile(root: &Path, db: &Connection, id: &str) -> Result<Value> {
    require(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "INVALID_REQUEST",
        "expected an opaque Git operation ID",
    )?;
    let record = db
        .query_row(
            &format!(
                "SELECT o.plan,o.worktree_id,o.generation,o.claim_instance,o.request_id,r.reply
                      {RECONCILIATION_SCOPE}"
            ),
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((plan, worktree, generation, instance, request, stored)) = record else {
        return reject(
            "INVALID_STATE",
            "only an unresolved current-generation claim can be reconciled",
        );
    };
    let file = receipt_directory(root).join(format!("{id}.json"));
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return reject(
                "OWNERSHIP_UNPROVEN",
                "no durable driver evidence; repository stays fenced",
            );
        }
        Err(error) => return Err(error.into()),
    };
    let receipt: DriverReceipt = serde_json::from_slice(&bytes)?;
    require(
        receipt.operation == id && receipt.generation == generation && receipt.instance == instance,
        "OWNERSHIP_UNPROVEN",
        "receipt does not bind to this generation and claim",
    )?;
    let plan: Plan = serde_json::from_str(&plan)?;
    revalidate_observation(&plan, &receipt.observation)?;
    let mut accepted: Value = serde_json::from_str(&stored)?;
    accepted["history"] = json!(History::load(db)?.id);
    let mut _refs_to_prune = Vec::new();
    let result = complete(
        db,
        Completion {
            id,
            worktree,
            request: &request,
            plan: &plan,
            accepted: &accepted,
            root,
        },
        Ok(receipt.observation),
        &mut _refs_to_prune,
    )?;
    // The original request receipt is settled with the new reconciliation receipt.
    Ok(result)
}

pub(super) fn revalidate_observation(plan: &Plan, evidence: &Observation) -> Result<()> {
    observe_repo(plan)?;
    let Observation::Applied(result, registration) = evidence else {
        if let Action::RefApply { target, old, .. } = &plan.action {
            require(
                git::resolve_ref_oid(&plan.repository, target)? != *old,
                "OWNERSHIP_UNPROVEN",
                "ref no longer matches the rejected CAS observation",
            )?;
            return Ok(());
        }
        return reject("OWNERSHIP_UNPROVEN", "no revalidatable postcondition");
    };
    match &plan.action {
        Action::Provision { .. } => {
            let fresh = registered(&plan.worktree, &plan.common)?;
            ensure!(
                registration.as_ref() == Some(&fresh),
                "provision registration changed"
            );
            ensure!(
                fs::read_to_string(fresh.git_dir.join("orchestration-owner"))? == plan.resource,
                "provision owner marker changed"
            );
            let expected_start = result["start_oid"]
                .as_str()
                .or_else(|| result["base_oid"].as_str())
                .context("provision start commit")?;
            ensure!(
                git::git(&plan.worktree, &["rev-parse", "HEAD"])? == expected_start,
                "provision start commit changed"
            );
        }
        Action::Verify { head, seal, .. } => {
            observe_owned(plan)?;
            ensure!(
                git::git(&plan.worktree, &["rev-parse", "HEAD"])? == *head,
                "verified candidate changed"
            );
            if result["sealed"] == true {
                seal.as_deref()
                    .context("missing candidate seal")?
                    .validate_head(&plan.worktree)?;
                ensure!(
                    git::git(&plan.worktree, &["status", "--porcelain"])?.is_empty(),
                    "verified checkout is no longer clean"
                );
            }
        }
        Action::Combine { combine } => {
            observe_owned(plan)?;
            git::revalidate_combined(&plan.repository, combine, result)?;
        }
        Action::Integrate { integrate } => {
            observe_owned(plan)?;
            crate::git_integration::revalidate_integration(&plan.repository, integrate, result)?;
        }
        Action::Author { draft } => {
            observe_owned(plan)?;
            git::revalidate_draft(
                &plan.worktree,
                draft,
                result["candidate_oid"]
                    .as_str()
                    .context("authored candidate OID")?,
            )?;
        }
        Action::Cleanup { .. } => {
            ensure!(
                !plan.worktree.try_exists()?
                    && !plan
                        .registration
                        .as_ref()
                        .context("missing prior registration")?
                        .git_dir
                        .try_exists()?,
                "cleanup postcondition no longer holds"
            );
        }
        Action::RefApply {
            target, candidate, ..
        } => {
            git::require_direct_ref(&plan.repository, target)?;
            observe_owned(plan)?;
            ensure!(
                git::resolve_ref_oid(&plan.repository, target)? == *candidate,
                "ref postcondition no longer holds"
            );
        }
    }
    Ok(())
}

pub(super) fn settle(
    db: &Connection,
    worktree: i64,
    plan: &Plan,
    evidence: &Value,
    registration: Option<Registration>,
) -> Result<()> {
    match &plan.action {
        Action::Provision { .. } => {
            let registration = registration.context("missing registration proof")?;
            db.execute(
                "UPDATE managed_worktree SET phase='usable',directory_identity=?2,
                registration_identity=?3,repo_identity=?4 WHERE worktree_id=?1",
                params![
                    worktree,
                    serde_json::to_string(&registration.directory)?,
                    serde_json::to_string(&registration)?,
                    serde_json::to_string(&plan.repo_directory)?
                ],
            )?;
            db.execute(
                "UPDATE git_worktree SET state=?2,updated_at=unixepoch() WHERE id=?1",
                params![
                    worktree,
                    evidence["state"]
                        .as_str()
                        .context("planned worktree state")?
                ],
            )?;
        }
        Action::Verify { .. } => git::settle_verification(db, worktree, evidence)?,
        Action::Combine { .. } | Action::Integrate { .. } => (),
        Action::Author { .. } => git::settle_draft(
            db,
            worktree,
            evidence["candidate_oid"]
                .as_str()
                .context("authored candidate OID")?,
        )?,
        Action::Cleanup { .. } => {
            db.execute(
                "UPDATE git_worktree SET state='cleaned',updated_at=unixepoch() WHERE id=?1",
                [worktree],
            )?;
            db.execute(
                "UPDATE managed_worktree SET phase='retired' WHERE worktree_id=?1",
                [worktree],
            )?;
        }
        Action::RefApply {
            delivery,
            candidate,
            ..
        } => {
            ensure!(1==db.execute("UPDATE git_delivery SET effect_state='applied',result_oid=?2,updated_at=unixepoch()
                WHERE id=?1 AND effect_state='previewed'",params![delivery,candidate])?,
                "delivery changed during Git operation");
            db.execute(
                "UPDATE git_worktree SET state='retained',updated_at=unixepoch() WHERE id=?1",
                [worktree],
            )?;
            history::event(db, "git.delivery_applied", *delivery)?;
        }
    }
    Ok(())
}

pub(super) fn update_reply(db: &Connection, id: &str, reply: &Value) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE command_reply SET reply=?2 WHERE (generation,principal,request_id)=
        (SELECT generation,principal,request_id FROM git_operation WHERE operation_id=?1)",
            params![id, reply.to_string()]
        )? == 1,
        "operation has no durable command receipt"
    );
    Ok(())
}

pub const ASYNC_CAPACITY: usize = 16;
pub const ASYNC_EXECUTORS: usize = 2;

pub fn verification_admission_available(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT count(*) < 4 FROM git_operation
         WHERE generation=(SELECT generation FROM history WHERE mode='active')
           AND kind IN ('verify','combine','integrate') AND phase IN ('planned','claimed')",
        [],
        |r| r.get(0),
    )?)
}

// The initial receipt is already part of T1. Its transport disposition
// distinguishes scheduled work from legacy plans waiting for caller replay.
pub(super) const ASYNC_PENDING: &str = "FROM git_operation o JOIN command_reply r
    USING(generation,principal,request_id) WHERE o.generation=(SELECT generation FROM history WHERE mode='active')
    AND o.principal='operator' AND o.phase IN ('planned','claimed')
    AND json_extract(r.reply,'$.disposition')='accepted'";

pub fn check_async_capacity(db: &Connection) -> Result<()> {
    let pending: i64 = db.query_row(&format!("SELECT count(*) {ASYNC_PENDING}"), [], |row| {
        row.get(0)
    })?;
    require(
        pending < ASYNC_CAPACITY as i64,
        "EXECUTION_BUSY",
        "operation backlog is full; retry this ID after capacity becomes available",
    )
}

pub fn scheduled(engine: &Engine) -> Result<Vec<(String, Value)>> {
    let db = engine.connect()?;
    let mut statement = db.prepare(&format!(
        "SELECT o.operation_id,r.reply {ASYNC_PENDING} AND o.phase='planned' ORDER BY o.rowid LIMIT {ASYNC_CAPACITY}"
    ))?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (id, reply) = row?;
        Ok((id, serde_json::from_str(&reply)?))
    })
    .collect()
}

pub fn drive_scheduled(engine: &Engine, id: &str, accepted: Value) -> Result<()> {
    let result = drive(engine, id, engine.instance_id(), accepted.clone());
    if matches!(&result, Ok(reply) if reply["disposition"] == "deferred") {
        // Leave the receipt pending and use the scheduled executor's idle cadence.
        std::thread::sleep(std::time::Duration::from_millis(100));
        return Ok(());
    }
    if matches!(&result, Ok(reply) if reply["disposition"] != "accepted") {
        return Ok(());
    }
    if let Err(error) = result {
        tracing::error!(operation_id = %id, error = %format!("{error:#}"), "scheduled Git operation interrupted");
    }
    // A changed precondition or an interrupted claim is never an instruction
    // to rerun the effect or release the repository fence.
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row: Option<(i64, String, String)> = tx.query_row(
        r#"UPDATE git_operation SET phase=CASE phase WHEN 'planned' THEN 'abandoned' ELSE 'unresolved' END,evidence='{"reason":"scheduled_execution_interrupted"}'
         WHERE operation_id=?1 AND principal='operator' AND (phase='planned'
           OR (phase='claimed' AND claim_instance=?2))
           AND generation=(SELECT generation FROM history WHERE mode='active')
         RETURNING worktree_id,request_id,phase"#,
        params![id,engine.instance_id()], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))
    ).optional()?;
    if let Some((worktree, request, phase)) = row {
        tx.execute(
            "UPDATE managed_worktree SET phase='quarantined' WHERE worktree_id=?1",
            [worktree],
        )?;
        let mut reply = failure(
            Some(&request),
            if phase == "abandoned" {
                "OPERATION_ABANDONED"
            } else {
                "OUTCOME_UNKNOWN"
            },
            "operation and retained fence require reconciliation",
        );
        reply["operation_id"] = json!(id);
        reply["history"] = accepted["history"].clone();
        update_reply(&tx, id, &reply)?;
        let kind = if phase == "abandoned" {
            "git.operation_abandoned"
        } else {
            "git.operation_unresolved"
        };
        event(&tx, kind, worktree, id)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn status(db: &Connection, id: &str) -> Result<Value> {
    require(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "INVALID_REQUEST",
        "expected an opaque operation ID",
    )?;
    let result = db
        .query_row(
            "SELECT o.kind,o.phase,o.generation,o.worktree_id,o.request_id,
            f.repo_id IS NOT NULL, coalesce(a.cancel_requested,0)
         FROM git_operation o
         LEFT JOIN git_repo_fence f ON f.operation_id=o.operation_id
         LEFT JOIN managed_worktree m ON m.worktree_id=o.worktree_id
         LEFT JOIN attempt a ON a.id=m.owner_attempt_id WHERE o.operation_id=?1",
            [id],
            |row| {
                Ok(json!({"operation_id":id,"kind":row.get::<_,String>(0)?,
         "phase":row.get::<_,String>(1)?,"generation":row.get::<_,String>(2)?,
         "worktree_id":row.get::<_,i64>(3)?,"request_id":row.get::<_,String>(4)?,
         "fenced":row.get::<_,bool>(5)?,"cancel_requested":row.get::<_,bool>(6)?}))
            },
        )
        .optional()?;
    match result {
        Some(status) => Ok(status),
        None => reject("NOT_FOUND", "operation not found"),
    }
}

pub fn recover_claims(engine: &Engine) -> Result<()> {
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut stmt = tx.prepare(
        "SELECT o.operation_id,o.request_id,o.worktree_id FROM git_operation o JOIN history h
        ON h.generation=o.generation AND h.mode='active' WHERE o.phase='claimed'",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (id, request, worktree) in rows {
        tx.execute("UPDATE git_operation SET phase='unresolved',evidence='{\"reason\":\"claim_interrupted\"}' WHERE operation_id=?1",[&id])?;
        tx.execute(
            "UPDATE managed_worktree SET phase='quarantined' WHERE worktree_id=?1",
            [worktree],
        )?;
        let mut reply = failure(
            Some(&request),
            "OUTCOME_UNKNOWN",
            "interrupted Git claim requires reconciliation",
        );
        reply["operation_id"] = json!(id);
        update_reply(&tx, &id, &reply)?;
        event(&tx, "git.operation_unresolved", worktree, &id)?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn event(db: &Connection, kind: &str, worktree: i64, id: &str) -> Result<()> {
    event_seq(db, kind, worktree, id).map(|_| ())
}

pub(super) fn event_seq(db: &Connection, kind: &str, worktree: i64, id: &str) -> Result<i64> {
    let seq = history::event_seq(db, kind, worktree)?;
    db.execute(
        "UPDATE event SET operation_id=?1 WHERE seq=?2 AND generation=
         (SELECT generation FROM history WHERE mode='active')",
        params![id, seq],
    )?;
    Ok(seq)
}

pub fn project(db: &Connection) -> Result<Vec<Value>> {
    let mut stmt=db.prepare("SELECT o.operation_id,o.kind,o.phase,o.generation,o.worktree_id,
        f.repo_id IS NOT NULL FROM git_operation o LEFT JOIN git_repo_fence f ON f.operation_id=o.operation_id
        ORDER BY o.rowid DESC LIMIT 30")?;
    let items = stmt.query_map([],|r|Ok(json!({
        "operation_id":r.get::<_,String>(0)?,"kind":r.get::<_,String>(1)?,"phase":r.get::<_,String>(2)?,
        "generation":r.get::<_,String>(3)?,"worktree_id":r.get::<_,i64>(4)?,"fenced":r.get::<_,bool>(5)?
    })))?.collect::<rusqlite::Result<_>>()?;
    Ok(items)
}

pub fn inspect(db: &Connection, id: &str) -> Result<Value> {
    let row: Option<(String, String, String, i64, Option<String>, String)> = db
        .query_row(
            "SELECT o.kind,o.phase,o.generation,o.worktree_id,o.evidence,o.plan
         FROM git_operation o WHERE o.operation_id=?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((kind, phase, generation, tree, evidence, plan)) = row else {
        return reject("NOT_FOUND", "Git operation not found");
    };
    let plan: Plan = serde_json::from_str(&plan)?;
    let current = if observe_repo(&plan).is_ok() {
        match &plan.action {
            Action::RefApply {
                target, candidate, ..
            } => git::resolve_ref_oid(&plan.repository, target).ok().map(
                |oid| json!({"current_oid":oid,"desired_postcondition_holds":oid==*candidate}),
            ),
            _ => Some(json!({"path_present":plan.worktree.try_exists().ok(),
                "registered_owner_matches":observe_owned(&plan).is_ok()})),
        }
    } else {
        None
    };
    let fenced: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_repo_fence WHERE operation_id=?1)",
        [id],
        |r| r.get(0),
    )?;
    Ok(
        json!({"operation_id":id,"kind":kind,"phase":phase,"generation":generation,"worktree_id":tree,
        "fenced":fenced,"observation":current,"evidence":evidence.map(|s|serde_json::from_str::<Value>(&s)).transpose()?}),
    )
}

pub fn abandon(db: &Connection, id: &str, reason: &str) -> Result<Value> {
    crate::engine::validate_text(reason)?;
    let previous = inspect(db, id)?;
    let changed = db.execute(
        "UPDATE git_operation SET phase='abandoned',evidence=?2
        WHERE operation_id=?1 AND phase IN ('planned','unresolved')
        AND generation=(SELECT generation FROM history WHERE mode='active')",
        params![id, json!({"reason":reason,"previous":previous}).to_string()],
    )?;
    require(
        changed == 1,
        "INVALID_STATE",
        "only a planned or unresolved current operation may be abandoned",
    )?;
    let worktree = previous["worktree_id"].as_i64().context("worktree ID")?;
    db.execute(
        "UPDATE managed_worktree SET phase='quarantined' WHERE worktree_id=?1",
        [worktree],
    )?;
    if previous["phase"] == "planned" {
        let request: String = db.query_row(
            "SELECT request_id FROM git_operation WHERE operation_id=?1",
            [id],
            |r| r.get(0),
        )?;
        let mut reply = failure(
            Some(&request),
            "OPERATION_ABANDONED",
            "operation was abandoned before claim; repository remains fenced",
        );
        reply["operation_id"] = json!(id);
        update_reply(db, id, &reply)?;
    }
    event(db, "git.operation_abandoned", worktree, id)?;
    Ok(json!({"operation_id":id,"phase":"abandoned","fenced":true}))
}

#[derive(Debug)]
pub(super) struct InjectedFailure(&'static str);

impl std::fmt::Display for InjectedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "injected Git operation interruption at {}", self.0)
    }
}
impl std::error::Error for InjectedFailure {}

pub fn failpoint(point: &'static str) -> Result<()> {
    if cfg!(debug_assertions) && std::env::var("ORCH_TEST_GIT_FAILURE").as_deref() == Ok(point) {
        return Err(InjectedFailure(point).into());
    }
    Ok(())
}
