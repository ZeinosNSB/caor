use super::*;

pub(super) fn objective_progress(db: &Connection) -> Result<Value> {
    let mut query = db.prepare_cached("SELECT state,count(*) FROM task GROUP BY state")?;
    let mut rows = query.query([])?;
    let mut by_state = json!({});
    let mut total = 0;
    while let Some(row) = rows.next()? {
        let count = row.get::<_, i64>(1)?;
        total += count;
        by_state[row.get::<_, String>(0)?] = json!(count);
    }
    Ok(
        json!({"total":total,"accepted":by_state["accepted"].as_i64().unwrap_or(0),"by_state":by_state}),
    )
}

// Each query returns a unique key and compact detail. Report verification is
// evaluated only on the selected page by the same code as task details.
const REVIEW_SOURCES: &[(&str, &str)] = &[
    ("report", "SELECT CAST(r.id AS TEXT) id, json_object('attempt_id',a.id,'task_id',a.task_id,
            'task_rev',a.task_rev,'report_id',r.id,'summary',substr(r.summary,1,256),'disposition','pending')
        FROM report r JOIN delegation d ON d.final_report_id=r.id AND d.attempt_id=r.attempt_id
        JOIN attempt a ON a.id=r.attempt_id
        JOIN task t ON t.id=a.task_id AND t.revision=a.task_rev
        JOIN attempt_identity i ON i.attempt_id=a.id
        JOIN history h ON h.generation=i.origin_generation AND h.mode='active'
        WHERE r.kind='final' AND a.state='reported'
          AND NOT EXISTS(SELECT 1 FROM review WHERE report_id=r.id)
          AND NOT EXISTS(SELECT 1 FROM report_rejection WHERE report_id=r.id)"),
    ("operation", "SELECT o.operation_id id,json_object('operation_id',o.operation_id,'kind',o.kind,'phase',o.phase,
            'generation',o.generation,'worktree_id',o.worktree_id,'repo_id',o.repo_id,
            'fenced',json(CASE WHEN f.repo_id IS NULL THEN 'false' ELSE 'true' END))
        FROM git_operation o LEFT JOIN git_repo_fence f USING(operation_id)
        WHERE o.phase='unresolved' OR f.repo_id IS NOT NULL"),
    ("worktree", "SELECT CAST(w.id AS TEXT) id,json_object('worktree_id',w.id,'repo_id',w.repo_id,
            'attempt_id',w.attempt_id,'state',w.state,'ownership_phase',m.phase,'owner_generation',m.owner_generation)
        FROM git_worktree w JOIN managed_worktree m ON m.worktree_id=w.id
        WHERE m.phase='quarantined' OR w.state='uncertain'"),
    ("writer", "SELECT CAST(r.id AS TEXT) id,json_object('run_id',r.id,'attempt_id',a.id,'task_id',a.task_id,
            'task_rev',a.task_rev,'state',r.state)
        FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id JOIN attempt a ON a.id=g.attempt_id
        WHERE r.role='worker' AND a.scope_kind='worktree' AND r.state='uncertain'"),
    ("effect", "SELECT CAST(e.attempt_id AS TEXT) id,json_object('attempt_id',a.id,'task_id',a.task_id,
            'task_rev',a.task_rev,'state',e.state)
        FROM effect e JOIN attempt a ON a.id=e.attempt_id WHERE e.state='uncertain'"),
    ("delivery", "SELECT CAST(id AS TEXT) id,json_object('delivery_id',id,'attempt_id',attempt_id,
            'report_id',report_id,'worktree_id',worktree_id,'effect_state',effect_state)
        FROM git_delivery WHERE effect_state IN ('claimed','uncertain')"),
];

pub(super) fn review_queue(
    db: &Connection,
    cursor: Option<&ReviewCursor>,
    limit: u8,
) -> Result<Value> {
    validate_page(0, limit)?;
    let history = History::load(db)?.id;
    let mut start = 0;
    let mut after = "";
    if let Some(cursor) = cursor {
        require(
            cursor.history == history,
            "HISTORY_MISMATCH",
            "review cursor belongs to another history",
        )?;
        start = REVIEW_SOURCES
            .iter()
            .position(|&(c, _)| c == cursor.category)
            .ok_or(Rejected("INVALID_REQUEST", "invalid review category"))?;
        after = &cursor.id;
        require(
            if cursor.category == "operation" {
                after.len() == 32 && after.bytes().all(|b| b.is_ascii_hexdigit())
            } else {
                after
                    .parse::<i64>()
                    .is_ok_and(|id| id > 0 && id.to_string() == after)
            },
            "INVALID_REQUEST",
            "invalid review cursor ID",
        )?;
    }
    let mut counts = json!({});
    let mut items = Vec::new();
    let limit = usize::from(limit);
    for (index, &(category, source)) in REVIEW_SOURCES.iter().enumerate() {
        let count: i64 = db.query_row(&format!("SELECT COUNT(*) FROM ({source})"), [], |r| {
            r.get(0)
        })?;
        counts[category] = json!(count);
        if count == 0 || index < start || items.len() > limit {
            continue;
        }
        let is_operation = category == "operation";
        let (where_clause, order_clause) = if is_operation {
            ("WHERE id>?1", "ORDER BY id")
        } else {
            (
                "WHERE (?1 = '' OR CAST(id AS INTEGER) > CAST(?1 AS INTEGER))",
                "ORDER BY CAST(id AS INTEGER)",
            )
        };
        let mut query = db.prepare(&format!(
            "SELECT * FROM ({source}) {where_clause} {order_clause} LIMIT ?2"
        ))?;
        let key = if index == start { after } else { "" };
        let mut rows = query.query(params![key, (limit + 1 - items.len()) as i64])?;
        while let Some(row) = rows.next()? {
            let mut item: Value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            item["category"] = json!(category);
            item["id"] = json!(row.get::<_, String>(0)?);
            if category == "report" {
                let attempt = item["attempt_id"]
                    .as_i64()
                    .context("review queue report missing attempt_id")?;
                let report = item["report_id"]
                    .as_i64()
                    .context("review queue report missing report_id")?;
                item["verification"] =
                    crate::verification::status_for_attempt(db, attempt, Some(report))?;
                item["finding_counts"] = crate::findings::counts_for_attempt(db, attempt)?;
            }
            items.push(item);
        }
    }
    let next = if items.len() > limit {
        items.pop();
        let last = &items[limit - 1];
        json!({"history":history,"category":last["category"],"id":last["id"]})
    } else {
        Value::Null
    };
    Ok(json!({"counts":counts,"items":items,"history":history,"next_cursor":next}))
}

pub(super) fn add_operator_details(db: &Connection, view: &mut Value) -> Result<()> {
    let mut tasks = db.prepare_cached(
        "SELECT t.brief,t.criterion,d.final_report_id,r.summary,f.source_report_id,
                a.scope_kind,a.worktree_path,t.profile_id,a.task_rev=t.revision
         FROM task t
         LEFT JOIN attempt a ON a.id=(SELECT MAX(id) FROM attempt WHERE task_id=t.id)
         LEFT JOIN delegation d ON d.attempt_id=a.id
         LEFT JOIN report r ON r.id=d.final_report_id
         LEFT JOIN task_follow_up f ON f.task_id=t.id WHERE t.id=?1",
    )?;
    for row in view["tasks"]
        .as_array_mut()
        .expect("snapshot contains task array")
    {
        let task_id = row["task_id"].as_i64().expect("snapshot contains task ID");
        let task_rev = row["revision"].as_i64().unwrap_or(1);
        let (mut details, current_attempt) = tasks.query_row([task_id], |r| {
            let report = if let Some(id) = r.get::<_, Option<i64>>(2)? {
                Some(json!({"report_id":id,"summary":r.get::<_,String>(3)?}))
            } else {
                None
            };
            Ok((
                json!({"brief":r.get::<_,String>(0)?,"criterion":r.get::<_,String>(1)?,
                "report":report,
                "source_report_id":r.get::<_,Option<i64>>(4)?,
                "scope_kind":r.get::<_,Option<String>>(5)?,
                "worktree_path":r.get::<_,Option<String>>(6)?,
                "profile_id":r.get::<_,Option<String>>(7)?}),
                r.get::<_, Option<bool>>(8)?.unwrap_or(false),
            ))
        })?;
        if let Some((role_json, scope_json, profile_json)) = db
            .query_row(
                "SELECT worker_role,scope,worker_profile FROM automation_task_revision
                     WHERE task_id=?1 AND task_rev=?2",
                params![task_id, task_rev],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
        {
            details["worker_role"] = serde_json::from_str(&role_json)?;
            details["scope"] = serde_json::from_str(&scope_json)?;
            if let Ok(profile) = serde_json::from_str::<Value>(&profile_json)
                && let Some(id) = profile.get("id")
            {
                details["worker_profile_id"] = id.clone();
            }
        }
        if let Some(att_id) = row["attempt_id"].as_i64() {
            let rep_id = details["report"]["report_id"].as_i64();
            if let Some(id) = rep_id {
                details["report"]["attempt_id"] = json!(att_id);
                let disposition = report_disposition(db, id)?;
                details["report"]["accepted"] = json!(disposition == Some("accepted"));
                details["report"]["disposition"] = json!(disposition.unwrap_or("pending"));
                if let Some(verdict) = db
                    .query_row(
                        "SELECT verdict FROM automation_review_verdict WHERE report_id=?1",
                        [id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    details["report"]["verdict"] = json!(verdict);
                }
            }
            details["verification"] = if current_attempt {
                crate::verification::status_for_attempt(db, att_id, rep_id)?
            } else {
                Value::Null
            };
        }
        row["details"] = details;
    }
    view["scheduler"] = crate::scheduler::status(db)?;
    view["profiles"] = crate::profiles::list(db)?["profiles"].clone();

    let mut inbox = db.prepare_cached(
        "SELECT i.id,i.attempt_id,i.recipient,i.kind,i.body,i.ack,substr(r.summary,1,512)
         FROM inbox i LEFT JOIN report r ON i.kind='report' AND r.attempt_id=i.attempt_id
             AND r.id=json_extract(i.body,'$.report_id')
         ORDER BY i.id DESC LIMIT 12",
    )?;
    view["inbox"] =
        json!(inbox.query_map([], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,
        r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,bool>(5)?,
        r.get::<_,Option<String>>(6)?)))?
        .map(|result| -> Result<Value> {
            let (id, attempt, recipient, kind, body, acknowledged, summary) = result?;
            Ok(json!({"message_id":id,"attempt_id":attempt,"recipient":recipient,"kind":kind,
                "body":serde_json::from_str::<Value>(&body)?,"acknowledged":acknowledged,"summary":summary}))
        }).collect::<Result<Vec<_>>>()?);

    let mut sessions = db.prepare_cached(
        "SELECT g.role,g.attempt_id,g.revoked,p.provider,p.session_id FROM provider_session p
         JOIN agent_grant g ON g.id=p.grant_id ORDER BY g.id DESC LIMIT 12",
    )?;
    view["sessions"] = json!(sessions.query_map([], |r| Ok(json!({"role":r.get::<_,String>(0)?,
        "attempt_id":r.get::<_,Option<i64>>(1)?,"grant_revoked":r.get::<_,bool>(2)?,"provider":r.get::<_,String>(3)?,
        "session_id":r.get::<_,String>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?);
    let mut launches = db.prepare_cached(
        "SELECT r.role,r.provider,r.state,r.reason,r.id,r.profile_revision,g.attempt_id,p.session_id,a.worktree_path,r.reported_model,p.cli_version
         FROM provider_run r JOIN agent_grant g ON g.id=r.grant_id
         LEFT JOIN attempt a ON a.id=g.attempt_id LEFT JOIN provider_session p ON p.grant_id=g.id
         ORDER BY r.id DESC LIMIT 12",
    )?;
    view["provider_runs"] = json!(launches.query_map([], |r| Ok(json!({"role":r.get::<_,String>(0)?,
        "provider":r.get::<_,String>(1)?,"state":r.get::<_,String>(2)?,"reason":r.get::<_,Option<String>>(3)?,
        "run_id":r.get::<_,i64>(4)?,"profile_revision":r.get::<_,String>(5)?,
        "attempt_id":r.get::<_,Option<i64>>(6)?,"session_id":r.get::<_,Option<String>>(7)?,
        "worktree_path":r.get::<_,Option<String>>(8)?,"reported_model":r.get::<_,Option<String>>(9)?,"cli_version":r.get::<_,Option<String>>(10)?.filter(|v| v != "unobserved")})))?
        .collect::<rusqlite::Result<Vec<_>>>()?);
    view["operator_lifecycle"] = json!(1);
    view["activity_summary"] = crate::activity::summary_for_projection(db)?;
    view["review_findings"] = crate::findings::summary_for_projection(db)?;
    if let Some(proposal) = operator_lifecycle::latest_completion_proposal(db)? {
        view["completion_proposal"] = proposal;
    }

    view["objective_profiles"] = db
        .query_row(
            "SELECT supervisor_profile_id, default_worker_profile_id, writable_authorized FROM objective_profile WHERE objective_id=1",
            [],
            |r| Ok(json!({
                "supervisor_profile_id": r.get::<_, Option<String>>(0)?,
                "default_worker_profile_id": r.get::<_, Option<String>>(1)?,
                "writable_authorized": r.get::<_, bool>(2)?,
            })),
        )
        .optional()?
        .unwrap_or_else(|| json!({"supervisor_profile_id": null, "default_worker_profile_id": null, "writable_authorized": false}));

    view["external_supervisor"] = db
        .query_row(
            "SELECT p.grant_id, p.provider, p.profile_revision, p.cli_version, p.session_id
             FROM provider_session p
             JOIN agent_grant g ON g.id = p.grant_id
             WHERE g.role='supervisor' AND g.revoked=0
             ORDER BY p.grant_id DESC LIMIT 1",
            [],
            |r| {
                Ok(json!({
                    "attached": true,
                    "grant_id": r.get::<_, i64>(0)?,
                    "provider": r.get::<_, String>(1)?,
                    "profile_id": r.get::<_, String>(2)?,
                    "cli_version": r.get::<_, String>(3)?,
                    "session_id": r.get::<_, String>(4)?,
                    "managed_admission": false,
                }))
            },
        )
        .optional()?
        .unwrap_or_else(|| json!({"attached": false, "managed_admission": false}));

    let mut deps = db.prepare_cached(
        "SELECT task_id, depends_on_task_id, required_rev, kind FROM task_dependency
         ORDER BY task_id, depends_on_task_id LIMIT 257",
    )?;
    let mut dependencies = deps
        .query_map([], |r| {
            Ok(json!({
                "task_id":r.get::<_,i64>(0)?,
                "depends_on_task_id":r.get::<_,i64>(1)?,
                "required_rev":r.get::<_,i64>(2)?,
                "kind":r.get::<_,String>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if dependencies.len() > 256 {
        dependencies.pop();
        view["dependencies_truncated"] = json!(true);
    }
    view["dependencies"] = json!(dependencies);

    let mut groups_q =
        db.prepare_cached("SELECT id, name, max_tasks FROM task_group ORDER BY id DESC LIMIT 12")?;
    let mut members_q = db.prepare_cached(
        "SELECT task_id, required FROM task_group_member WHERE group_id=?1 ORDER BY task_id",
    )?;
    let group_rows = groups_q
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut groups = Vec::new();
    for (gid, name, max_tasks) in group_rows {
        let members = members_q
            .query_map([gid], |r| {
                Ok(json!({"task_id": r.get::<_, i64>(0)?, "required": r.get::<_, bool>(1)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        groups.push(
            json!({"group_id": gid, "name": name, "max_tasks": max_tasks, "members": members}),
        );
    }
    view["groups"] = json!(groups);

    let mut attempts_q = db.prepare_cached(
        "SELECT a.id, a.task_id, a.task_rev, a.state, a.scope_kind, a.worktree_path, a.cancel_reason, t.profile_id, e.native_provider
         FROM attempt a JOIN task t ON t.id = a.task_id
         LEFT JOIN effect e ON e.attempt_id=a.id ORDER BY a.id DESC LIMIT 24",
    )?;
    view["attempts"] = json!(
        attempts_q
            .query_map([], |r| {
                Ok(json!({
                    "attempt_id": r.get::<_, i64>(0)?,
                    "task_id": r.get::<_, i64>(1)?,
                    "task_rev": r.get::<_, i64>(2)?,
                    "state": r.get::<_, String>(3)?,
                    "scope_kind": r.get::<_, String>(4)?,
                    "worktree_path": r.get::<_, Option<String>>(5)?,
                    "cancel_reason": r.get::<_, Option<String>>(6)?,
                    "profile_id": r.get::<_, Option<String>>(7)?,
                    "native_provider": r.get::<_, Option<String>>(8)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    );

    let mut repos_q = db.prepare_cached(
        "SELECT id, canonical_root, git_common_dir FROM git_repo ORDER BY id LIMIT 257",
    )?;
    let mut repos = repos_q
        .query_map([], |r| {
            Ok(json!({
                "repo_id":r.get::<_,i64>(0)?,
                "canonical_root":r.get::<_,String>(1)?,
                "git_common_dir":r.get::<_,String>(2)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if repos.len() > 256 {
        repos.pop();
        view["git_repos_truncated"] = json!(true);
    }
    view["git_repos"] = json!(repos);

    let mut wt_q = db.prepare_cached(
        "SELECT w.id, w.repo_id, r.canonical_root, w.attempt_id, w.worktree_path, w.branch,
                w.base_oid, w.candidate_oid, w.work_scope, w.state, w.retention_policy,
                w.verified_diff_stat, w.verified_test_exit,m.phase,m.owner_generation,m.resource_id,
                (SELECT e.outcome FROM verification_evidence e JOIN verification_seal s USING(operation_id)
                 JOIN git_operation o USING(operation_id) JOIN history h ON h.generation=s.generation
                 WHERE o.kind='verify' AND s.worktree_id=w.id AND h.mode='active' AND s.commit_oid=w.candidate_oid
                   AND s.attempt_id IS w.attempt_id
                   AND (s.attempt_id IS NULL OR s.task_rev=t.revision)
                 ORDER BY s.resource_epoch DESC LIMIT 1),
                EXISTS(SELECT 1 FROM managed_writer_ready ready WHERE ready.id=w.id),
                (SELECT o.operation_id FROM git_operation o JOIN verification_seal s USING(operation_id)
                 JOIN history h ON h.generation=s.generation
                 WHERE o.kind='verify' AND s.worktree_id=w.id AND h.mode='active' AND s.commit_oid=w.candidate_oid
                   AND s.attempt_id IS w.attempt_id
                   AND (s.attempt_id IS NULL OR s.task_rev=t.revision)
                 ORDER BY s.resource_epoch DESC, o.rowid DESC LIMIT 1),
                (SELECT o.phase FROM git_operation o JOIN verification_seal s USING(operation_id)
                 JOIN history h ON h.generation=s.generation
                 WHERE o.kind='verify' AND s.worktree_id=w.id AND h.mode='active' AND s.commit_oid=w.candidate_oid
                   AND s.attempt_id IS w.attempt_id
                   AND (s.attempt_id IS NULL OR s.task_rev=t.revision)
                 ORDER BY s.resource_epoch DESC, o.rowid DESC LIMIT 1),
                (SELECT s.generation FROM git_operation o JOIN verification_seal s USING(operation_id)
                 JOIN history h ON h.generation=s.generation
                 WHERE o.kind='verify' AND s.worktree_id=w.id AND h.mode='active' AND s.commit_oid=w.candidate_oid
                   AND s.attempt_id IS w.attempt_id
                   AND (s.attempt_id IS NULL OR s.task_rev=t.revision)
                 ORDER BY s.resource_epoch DESC, o.rowid DESC LIMIT 1)
         FROM git_worktree w JOIN git_repo r ON r.id = w.repo_id
         JOIN managed_worktree m ON m.worktree_id=w.id
         LEFT JOIN attempt a ON a.id=w.attempt_id
         LEFT JOIN task t ON t.id=a.task_id
         ORDER BY w.id DESC LIMIT 24",
    )?;
    view["git_worktrees"] = json!(
        wt_q.query_map([], |r| {
            let outcome: Option<String> = r.get(16)?;
            let op_id: Option<String> = r.get(18)?;
            let op_phase: Option<String> = r.get(19)?;
            let verif_gen: Option<String> = r.get(20)?;
            let pending =
                outcome.is_none() && matches!(op_phase.as_deref(), Some("planned" | "claimed"));
            let verif_status = match (outcome.as_deref(), op_phase.as_deref()) {
                (Some("passed"), _) => "verified",
                (
                    Some(
                        "failed"
                        | "input_modified"
                        | "resource_limit_exceeded"
                        | "signaled"
                        | "timed_out",
                    ),
                    _,
                ) => "failed",
                (Some(_), _) => "inconclusive",
                (None, Some("planned" | "claimed")) => "pending",
                (None, Some("unresolved")) => "inconclusive",
                _ => "missing",
            };
            Ok(json!({
                "worktree_id": r.get::<_, i64>(0)?,
                "repo_id": r.get::<_, i64>(1)?,
                "canonical_root": r.get::<_, String>(2)?,
                "attempt_id": r.get::<_, Option<i64>>(3)?,
                "worktree_path": r.get::<_, String>(4)?,
                "branch": r.get::<_, String>(5)?,
                "base_oid": r.get::<_, String>(6)?,
                "candidate_oid": r.get::<_, Option<String>>(7)?,
                "work_scope": r.get::<_, String>(8)?,
                "state": r.get::<_, String>(9)?,
                "retention_policy": r.get::<_, String>(10)?,
                "verified_diff_stat": r.get::<_, Option<String>>(11)?,
                "verified_test_exit": r.get::<_, Option<i64>>(12)?,
                "ownership_phase": r.get::<_, String>(13)?,
                "owner_generation": r.get::<_, String>(14)?,
                "resource_id": r.get::<_, String>(15)?,
                "verification_outcome": outcome,
                "verification_operation_id": op_id,
                "verification_phase": op_phase,
                "verification_generation": verif_gen,
                "verification_pending": pending,
                "verification_status": verif_status,
                "writer_ownership_ready": r.get::<_, bool>(17)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    );

    view["git_operations"] = json!(crate::git_operations::project(db)?);
    view["git_deliveries"] =
        crate::git_delivery::delivery_status(db, None, None)?["deliveries"].clone();
    view["provider_capabilities"] = crate::provider_catalog::discover()["providers"].clone();
    Ok(())
}

pub fn objective(db: &Connection) -> Result<Value> {
    let result = db
        .query_row("SELECT goal,criterion FROM objective", [], |r| {
            Ok(json!({"id":1,"goal":r.get::<_,String>(0)?,"criterion":r.get::<_,String>(1)?}))
        })
        .optional()?;
    let mut value = result.ok_or(Rejected("NOT_FOUND", "open the fixture objective first"))?;
    value["state"] = json!(if operator_lifecycle::objective_is_completed(db)? {
        "completed"
    } else {
        "open"
    });
    let over_limit: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task LIMIT 1 OFFSET 20)",
        [],
        |r| r.get(0),
    )?;
    value["completion_blockers"] = if over_limit {
        json!(["Completion requires at most 20 tasks"])
    } else {
        json!([])
    };
    Ok(value)
}

pub(super) fn snapshot(db: &Connection) -> Result<Value> {
    let objective = match objective(db) {
        Ok(value) => Some(value),
        Err(error) if error.is::<Rejected>() => None,
        Err(error) => return Err(error),
    };
    let mut query = db.prepare_cached(
        "SELECT t.id,t.revision,t.state,a.id,e.state,i.stable_id,i.origin_generation
         FROM task t
         LEFT JOIN attempt a ON a.id=(SELECT MAX(id) FROM attempt WHERE task_id=t.id)
         LEFT JOIN effect e ON e.attempt_id=a.id
         LEFT JOIN attempt_identity i ON i.attempt_id=a.id
         ORDER BY t.id DESC LIMIT 20",
    )?;
    let tasks = query.query_map([], |r| Ok(json!({
        "task_id":r.get::<_,i64>(0)?, "revision":r.get::<_,i64>(1)?, "state":r.get::<_,String>(2)?,
        "attempt_id":r.get::<_,Option<i64>>(3)?, "effect":r.get::<_,Option<String>>(4)?,
        "stable_attempt_id":r.get::<_,Option<String>>(5)?,"origin_generation":r.get::<_,Option<String>>(6)?,
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let history = History::load(db)?;
    let attention: i64 =
        db.query_row("SELECT count(*) FROM inbox WHERE ack=0", [], |r| r.get(0))?;
    Ok(
        json!({"objective":objective,"tasks":tasks,"event_seq":history.high_seq,"history":history.id,
        "cursor":{"history":history.id,"seq":history.high_seq},"retained_after":history.retained_after,"unacknowledged":attention}),
    )
}

pub(super) fn validate_page(after: i64, limit: u8) -> Result<()> {
    require(
        after >= 0 && (1..=40).contains(&limit),
        "INVALID_REQUEST",
        "expected a nonnegative cursor and a page size of 1–40",
    )
}
