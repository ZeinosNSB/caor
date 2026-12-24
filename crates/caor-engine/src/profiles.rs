use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::engine::{event, reject, require, validate_text};
use crate::protocol::{ProfileUpsert, ProviderId};

pub fn list(db: &Connection) -> Result<Value> {
    let mut stmt = db.prepare_cached(
        "SELECT id,role,provider,model,reasoning_effort,capabilities,auth_mode,work_scope,
                max_concurrency,lifecycle_mode,enabled,admitted,external_scoped_admitted,admission_reason
         FROM agent_profile ORDER BY role, id",
    )?;
    let profiles = stmt
        .query_map([], |r| {
            let caps: String = r.get(5)?;
            let cap_list: Vec<&str> = caps
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let managed: bool = r.get(11)?;
            let external_scoped: bool = r.get(12)?;
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "role": r.get::<_, String>(1)?,
                "provider": r.get::<_, String>(2)?,
                "model": r.get::<_, String>(3)?,
                "reasoning_effort": r.get::<_, Option<String>>(4)?,
                "capabilities": cap_list,
                "auth_mode": r.get::<_, String>(6)?,
                "work_scope": r.get::<_, String>(7)?,
                "max_concurrency": r.get::<_, i64>(8)?,
                "lifecycle_mode": r.get::<_, String>(9)?,
                "enabled": r.get::<_, bool>(10)?,
                "admitted": managed,
                "managed_admission": managed,
                "external_scoped_admission": external_scoped,
                "admission_reason": r.get::<_, String>(13)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"profiles": profiles}))
}

fn provider_name(p: ProviderId) -> &'static str {
    match p {
        ProviderId::Omp => "omp",
        ProviderId::Codex => "codex",
        ProviderId::Antigravity => "antigravity",
        ProviderId::Claude => "claude",
    }
}

pub fn upsert(db: &Connection, spec: &ProfileUpsert) -> Result<Value> {
    validate_text(&spec.id)?;
    require(
        spec.id.len() <= 64
            && spec
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "INVALID_REQUEST",
        "profile id must be <= 64 alphanumeric, '-', '_', or '.' characters",
    )?;
    validate_text(&spec.model)?;
    if let Some(ref effort) = spec.reasoning_effort {
        validate_text(effort)?;
    }
    require(
        matches!(spec.role.as_str(), "supervisor" | "worker"),
        "INVALID_REQUEST",
        "role must be 'supervisor' or 'worker'",
    )?;
    require(
        matches!(
            spec.auth_mode.as_str(),
            "none" | "native" | "isolated_relay"
        ),
        "INVALID_REQUEST",
        "auth_mode must be 'none', 'native', or 'isolated_relay'",
    )?;
    require(
        matches!(spec.work_scope.as_str(), "read_only" | "worktree"),
        "INVALID_REQUEST",
        "work_scope must be 'read_only' or 'worktree'",
    )?;
    require(
        (1..=64).contains(&spec.max_concurrency),
        "INVALID_REQUEST",
        "max_concurrency must be between 1 and 64",
    )?;
    require(
        matches!(
            spec.lifecycle_mode.as_str(),
            "fake" | "managed_offline" | "external_scoped"
        ),
        "INVALID_REQUEST",
        "invalid lifecycle_mode",
    )?;

    let provider_str = match spec.provider.as_deref() {
        Some("fake") => "fake",
        Some(other) => {
            let parsed: ProviderId = serde_json::from_value(Value::String(other.into()))
                .map_err(|_| anyhow::anyhow!("unsupported provider"))?;
            provider_name(parsed)
        }
        None => return reject("INVALID_REQUEST", "provider is required"),
    };

    // Enforce capability/admission gate: unqualified providers/modes cannot be marked admitted.
    let (admitted, reason) = match (
        provider_str,
        spec.lifecycle_mode.as_str(),
        spec.work_scope.as_str(),
    ) {
        ("fake", "fake", _) => (true, "Offline deterministic fake profile"),
        ("omp", "managed_offline", "read_only") => {
            (true, "Engine-owned isolated OMP reader verified in P1/P2")
        }
        ("omp", "managed_offline", "worktree") => (
            spec.admitted_override.unwrap_or(false),
            if spec.admitted_override.unwrap_or(false) {
                "OMP worktree profile explicitly admitted after isolated writable verification"
            } else {
                "OMP worktree writer gated on isolated writable verification"
            },
        ),
        ("codex", "managed_offline", "read_only") => (
            true,
            "Engine-owned offline Codex reader admitted for managed automation",
        ),
        ("codex", "managed_offline", "worktree") => (
            spec.admitted_override.unwrap_or(false),
            if spec.admitted_override.unwrap_or(false) {
                "Codex offline worktree profile explicitly admitted"
            } else {
                "Codex offline worktree writer gated on explicit admission override"
            },
        ),
        ("codex", _, _) => (
            false,
            "Codex managed_admission disabled pending V12 credential isolation",
        ),
        ("antigravity", "managed_offline", "read_only") => (
            true,
            "Engine-owned offline Antigravity reader admitted for managed automation",
        ),
        ("antigravity", "managed_offline", "worktree") => (
            spec.admitted_override.unwrap_or(false),
            if spec.admitted_override.unwrap_or(false) {
                "Antigravity offline worktree profile explicitly admitted"
            } else {
                "Antigravity offline worktree writer gated on explicit admission override"
            },
        ),
        ("antigravity", _, _) => (
            false,
            "Antigravity requires authenticated session/new and scoped dispatch proof",
        ),
        ("claude", "managed_offline", "read_only") => (
            true,
            "Engine-owned offline Claude reader admitted for managed automation",
        ),
        ("claude", "managed_offline", "worktree") => (
            spec.admitted_override.unwrap_or(false),
            if spec.admitted_override.unwrap_or(false) {
                "Claude offline worktree profile explicitly admitted"
            } else {
                "Claude offline worktree writer gated on explicit admission override"
            },
        ),
        ("claude", _, _) => (false, "Claude Code live qualification required"),
        _ => (false, "Unsupported provider/lifecycle combination"),
    };

    let external_scoped = matches!(
        (
            provider_str,
            spec.lifecycle_mode.as_str(),
            spec.work_scope.as_str()
        ),
        ("codex", "external_scoped", "read_only")
    );
    let caps = spec.capabilities.join(",");
    validate_text(&caps)?;

    db.execute(
        "INSERT INTO agent_profile(id,role,provider,model,reasoning_effort,capabilities,auth_mode,work_scope,max_concurrency,lifecycle_mode,enabled,admitted,external_scoped_admitted,admission_reason)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
         ON CONFLICT(id) DO UPDATE SET
            role=excluded.role,
            provider=excluded.provider,
            model=excluded.model,
            reasoning_effort=excluded.reasoning_effort,
            capabilities=excluded.capabilities,
            auth_mode=excluded.auth_mode,
            work_scope=excluded.work_scope,
            max_concurrency=excluded.max_concurrency,
            lifecycle_mode=excluded.lifecycle_mode,
            enabled=excluded.enabled,
            admitted=excluded.admitted,
            external_scoped_admitted=excluded.external_scoped_admitted,
            admission_reason=excluded.admission_reason",
        params![
            spec.id,
            spec.role,
            provider_str,
            spec.model,
            spec.reasoning_effort,
            caps,
            spec.auth_mode,
            spec.work_scope,
            spec.max_concurrency,
            spec.lifecycle_mode,
            i64::from(spec.enabled),
            i64::from(admitted),
            i64::from(external_scoped),
            reason,
        ],
    )?;
    event(db, "profile.upserted", 1)?;
    get(db, &spec.id)
}

pub fn get(db: &Connection, id: &str) -> Result<Value> {
    db.query_row(
        "SELECT id,role,provider,model,reasoning_effort,capabilities,auth_mode,work_scope,
                max_concurrency,lifecycle_mode,enabled,admitted,external_scoped_admitted,admission_reason
         FROM agent_profile WHERE id=?1",
        [id],
        |r| {
            let caps: String = r.get(5)?;
            let cap_list: Vec<&str> = caps
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let managed: bool = r.get(11)?;
            let external_scoped: bool = r.get(12)?;
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "role": r.get::<_, String>(1)?,
                "provider": r.get::<_, String>(2)?,
                "model": r.get::<_, String>(3)?,
                "reasoning_effort": r.get::<_, Option<String>>(4)?,
                "capabilities": cap_list,
                "auth_mode": r.get::<_, String>(6)?,
                "work_scope": r.get::<_, String>(7)?,
                "max_concurrency": r.get::<_, i64>(8)?,
                "lifecycle_mode": r.get::<_, String>(9)?,
                "enabled": r.get::<_, bool>(10)?,
                "admitted": managed,
                "managed_admission": managed,
                "external_scoped_admission": external_scoped,
                "admission_reason": r.get::<_, String>(13)?,
            }))
        },
    )
    .optional()?
    .map_or_else(|| reject("NOT_FOUND", "unknown agent profile"), Ok)
}

pub fn require_admitted(db: &Connection, profile_id: &str, expected_role: &str) -> Result<()> {
    let row: Option<(String, bool, bool, String)> = db
        .query_row(
            "SELECT role, enabled, admitted, admission_reason FROM agent_profile WHERE id=?1",
            [profile_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((role, enabled, admitted, _reason)) = row else {
        return reject("NOT_FOUND", "unknown agent profile");
    };
    require(
        role == expected_role,
        "CONFLICT",
        "agent profile role does not match target role",
    )?;
    require(enabled, "PROFILE_DISABLED", "agent profile is disabled")?;
    require(
        admitted,
        "PROFILE_UNADMITTED",
        "agent profile is not admitted for managed execution",
    )?;
    Ok(())
}

struct ExternalProfileRow {
    role: String,
    provider: String,
    model: String,
    reasoning_effort: Option<String>,
    lifecycle_mode: String,
    enabled: bool,
    external_admitted: bool,
}

pub fn require_external_scoped(
    db: &Connection,
    profile_id: &str,
    expected_role: &str,
) -> Result<(String, String, Option<String>)> {
    let row: Option<ExternalProfileRow> = db
        .query_row(
            "SELECT role, provider, model, reasoning_effort, lifecycle_mode, enabled, external_scoped_admitted
             FROM agent_profile WHERE id=?1",
            [profile_id],
            |r| {
                Ok(ExternalProfileRow {
                    role: r.get(0)?,
                    provider: r.get(1)?,
                    model: r.get(2)?,
                    reasoning_effort: r.get(3)?,
                    lifecycle_mode: r.get(4)?,
                    enabled: r.get(5)?,
                    external_admitted: r.get(6)?,
                })
            },
        )
        .optional()?;
    let Some(ExternalProfileRow {
        role,
        provider,
        model,
        reasoning_effort,
        lifecycle_mode,
        enabled,
        external_admitted,
    }) = row
    else {
        return reject("NOT_FOUND", "unknown agent profile");
    };
    require(
        role == expected_role,
        "CONFLICT",
        "agent profile role does not match target role",
    )?;
    require(enabled, "PROFILE_DISABLED", "agent profile is disabled")?;
    require(
        lifecycle_mode == "external_scoped" && external_admitted,
        "PROFILE_UNADMITTED",
        "agent profile is not qualified for external-scoped attachment",
    )?;
    Ok((provider, model, reasoning_effort))
}

pub fn require_worker_for_objective(db: &Connection, profile_id: &str) -> Result<()> {
    let row: Option<(String, String, String, bool, bool)> = db
        .query_row(
            "SELECT role, provider, work_scope, enabled, admitted FROM agent_profile WHERE id=?1",
            [profile_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((role, provider, work_scope, enabled, admitted)) = row else {
        return reject("NOT_FOUND", "unknown agent profile");
    };
    require(
        role == "worker",
        "CONFLICT",
        "agent profile role does not match target role",
    )?;
    require(enabled, "PROFILE_DISABLED", "agent profile is disabled")?;
    if admitted {
        return Ok(());
    }
    let writable_authorized: bool = db
        .query_row(
            "SELECT writable_authorized FROM objective_profile WHERE objective_id=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    require(
        writable_authorized
            && matches!(
                provider.as_str(),
                "omp" | "codex" | "antigravity" | "claude"
            )
            && work_scope == "worktree",
        "PROFILE_UNADMITTED",
        "agent profile is not admitted for this objective",
    )?;
    Ok(())
}
