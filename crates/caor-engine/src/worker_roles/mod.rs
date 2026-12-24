use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    automation::AutomationPolicy,
    engine::{Rejected, create_task, reject, require, validate_text},
    git_delivery::normalize_scope,
    history::{History, event},
    profiles,
    protocol::DependencyKind,
    role_registry::{
        MAX_ROLE_INSTRUCTIONS_BYTES, RoleCapability, RoleRegistry, validate_role_alias,
    },
    scheduler::add_dependency,
};
use caor_protocol::output_contracts::OutputContractKind;

mod planning;

pub use planning::{PlanItemRejection, plan_with_registry};

pub(super) const MAX_ROLES: usize = 64;
pub(super) const MAX_PRESET_BYTES: usize = 24 * 1024;
// Default discovery spreads 4 KiB across the three sections. A focused page
// can include one maximum-length path or profile even when the default page cannot.
pub(super) const FOCUSED_PAGE_BYTES: usize = 6 * 1024;
pub(super) const MAX_PATHS: usize = 64;
pub(super) const MAX_PLAN_TASKS: usize = 20;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleScope {
    ReadOnly,
    ReadOnlyValidation,
    Worktree { paths: Vec<String> },
}

impl RoleScope {
    fn normalized(&self) -> Result<Self> {
        let Self::Worktree { paths } = self else {
            return Ok(self.clone());
        };
        require(
            (1..=MAX_PATHS).contains(&paths.len()),
            "INVALID_SCOPE",
            "specify 1–64 worktree paths",
        )?;
        let mut normalized = BTreeSet::new();
        for path in paths {
            validate_text(path)?;
            require(
                !path.contains([',', '\n']) && path.trim() == path,
                "INVALID_SCOPE",
                "each worktree scope must be one relative path",
            )?;
            let path = normalize_scope(path)?;
            require(
                !path
                    .split('/')
                    .any(|part| part.eq_ignore_ascii_case(".git")),
                "INVALID_SCOPE",
                "a worktree scope cannot target Git metadata",
            )?;
            normalized.insert(path);
        }
        Ok(Self::Worktree {
            paths: normalized.into_iter().collect(),
        })
    }

    pub fn permits(&self, task: &Self) -> bool {
        match (self, task) {
            (_, Self::ReadOnly) => true,
            (Self::ReadOnlyValidation | Self::Worktree { .. }, Self::ReadOnlyValidation) => true,
            (Self::Worktree { paths: limits }, Self::Worktree { paths }) => {
                paths.iter().all(|path| {
                    limits
                        .iter()
                        .any(|limit| limit == "." || Path::new(path).starts_with(limit))
                })
            }
            (Self::ReadOnly, Self::ReadOnlyValidation) => false,
            (Self::ReadOnly | Self::ReadOnlyValidation, Self::Worktree { .. }) => false,
        }
    }

    pub fn is_read_only_like(&self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadOnlyValidation)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoleUpsert {
    pub id: String,
    pub expected_revision: i64,
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub scope: RoleScope,
    pub worker_profile_ids: Vec<String>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_contract: Option<OutputContractKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<RoleCapability>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleChoice {
    Preset { id: String, revision: i64 },
    Task { name: String, instructions: String },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum PlanDependency {
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<PlanEdge>,
    },
    Task {
        task_id: i64,
        task_rev: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<PlanEdge>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEdge {
    Reported,
    CandidateVerified,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviseKind {
    Rework,
    RuntimeRetry,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRevise {
    pub task_id: i64,
    pub expected_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ReviseKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_report_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_candidate_oid: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrationFixRequest {
    pub integration_id: i64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTask {
    pub key: String,
    pub brief: String,
    pub criterion: String,
    pub worker_profile_id: String,
    pub scope: RoleScope,
    pub role: RoleChoice,
    pub dependencies: Vec<PlanDependency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revise: Option<PlanRevise>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_fix: Option<IntegrationFixRequest>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RoleSnapshot {
    pub name: String,
    pub source: RoleSource,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_contract: Option<OutputContractKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<RoleCapability>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoleSource {
    Preset { id: String, revision: i64 },
    Task,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Preset {
    pub(super) id: String,
    pub(super) revision: i64,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) instructions: String,
    pub(super) scope: RoleScope,
    pub(super) worker_profile_ids: Vec<String>,
    pub(super) enabled: bool,
    #[serde(default)]
    pub(super) output_contract: OutputContractKind,
    #[serde(default)]
    pub(super) capabilities: Vec<RoleCapability>,
    #[serde(default)]
    pub(super) builtin: bool,
}

impl Preset {
    pub(super) fn summary(&self) -> Value {
        json!({
            "id":self.id,"revision":self.revision,"name":self.name,"description":self.description,
            "scope":self.scope,"worker_profile_ids":self.worker_profile_ids,
            "output_contract":self.output_contract,"capabilities":self.capabilities,
            "builtin":self.builtin
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSection {
    Roles,
    WorkerProfiles,
    WriteScopes,
}

pub(super) fn validate_instructions(text: &str) -> Result<()> {
    require(
        !text.trim().is_empty()
            && text.len() <= MAX_ROLE_INSTRUCTIONS_BYTES
            && !text.chars().any(|c| c.is_control() && c != '\n'),
        "INVALID_REQUEST",
        "role instructions must be 1–16384 bytes of printable text or newlines",
    )
}

pub(super) fn presets_with_registry(
    db: &Connection,
    generation: &str,
    registry: &RoleRegistry,
) -> Result<BTreeMap<String, Preset>> {
    let mut catalog = BTreeMap::new();
    for def in registry.list() {
        catalog.insert(
            def.alias.clone(),
            Preset {
                id: def.alias.clone(),
                revision: 1,
                name: def.display_name.clone(),
                description: def.description.clone(),
                instructions: def.instructions.clone(),
                scope: def.scope.clone(),
                worker_profile_ids: Vec::new(),
                enabled: true,
                output_contract: def.output_contract,
                capabilities: def.capabilities.clone(),
                builtin: def.builtin,
            },
        );
    }

    let mut stmt = db.prepare(
        "WITH latest AS (
            SELECT id,max(revision) AS revision FROM worker_role_revision
            WHERE generation=?1 GROUP BY id
         )
         SELECT r.id,r.revision,r.name,r.description,r.instructions,r.scope,r.worker_profile_ids,r.enabled,
                r.output_contract,r.capabilities
         FROM worker_role_revision r JOIN latest USING(id,revision) WHERE r.generation=?1
         ORDER BY r.id",
    )?;
    let rows = stmt.query_map([generation], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
        ))
    })?;
    for row in rows {
        let (
            id,
            revision,
            name,
            description,
            instructions,
            scope,
            worker_profile_ids,
            enabled,
            output_contract,
            capabilities,
        ) = row?;
        let builtin = registry.get(&id).is_some_and(|r| r.builtin);
        let parsed_contract = OutputContractKind::parse(&output_contract).with_context(|| {
            format!("invalid output_contract '{output_contract}' for role '{id}'")
        })?;
        let parsed_caps: Vec<RoleCapability> = serde_json::from_str(&capabilities)
            .with_context(|| format!("invalid capabilities JSON for role '{id}'"))?;
        catalog.insert(
            id.clone(),
            Preset {
                id,
                revision,
                name,
                description,
                instructions,
                scope: serde_json::from_str(&scope)?,
                worker_profile_ids: serde_json::from_str(&worker_profile_ids)?,
                enabled,
                output_contract: parsed_contract,
                capabilities: parsed_caps,
                builtin,
            },
        );
    }
    Ok(catalog)
}

pub fn presets_projection(db: &Connection, generation: &str) -> Result<Value> {
    let items: Vec<Preset> = presets_with_registry(db, generation, RoleRegistry::builtins())?
        .into_values()
        .collect();
    Ok(serde_json::to_value(items)?)
}

pub(super) fn validate_id(id: &str) -> Result<()> {
    require(
        (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "INVALID_REQUEST",
        "identifiers must contain 1–64 alphanumeric, dot, dash or underscore characters",
    )
}

pub fn upsert_with_registry(
    db: &Connection,
    spec: &RoleUpsert,
    registry: &RoleRegistry,
) -> Result<Value> {
    validate_role_alias(&spec.id).map_err(|_| {
        Rejected(
            "RESERVED_ROLE_ID",
            "role alias is invalid or reserved ('supervisor' cannot be registered as a worker preset)",
        )
    })?;
    let generation = History::load(db)?.id.generation;
    let catalog = presets_with_registry(db, &generation, registry)?;
    let existing = catalog.get(&spec.id);
    let current = existing.map_or(0, |role| role.revision);
    require(
        current == spec.expected_revision,
        "PRESET_REVISION_CONFLICT",
        "refresh the Worker role preset revision",
    )?;
    require(
        current != 0 || catalog.len() < MAX_ROLES,
        "CAPACITY",
        "the Worker role catalog can contain at most 64 presets",
    )?;
    validate_id(&spec.id)?;
    validate_text(&spec.name)?;
    validate_text(&spec.description)?;
    validate_instructions(&spec.instructions)?;
    let scope = spec.scope.normalized()?;
    let output_contract = spec
        .output_contract
        .or_else(|| existing.map(|r| r.output_contract))
        .unwrap_or(OutputContractKind::General);
    let mut capabilities = spec
        .capabilities
        .clone()
        .or_else(|| existing.map(|r| r.capabilities.clone()))
        .unwrap_or_default();
    capabilities.sort();
    capabilities.dedup();
    if capabilities.contains(&RoleCapability::ValidationExec) {
        require(
            matches!(
                scope,
                RoleScope::ReadOnlyValidation | RoleScope::Worktree { .. }
            ),
            "INVALID_SCOPE",
            "validation_exec capability requires read_only_validation or worktree scope",
        )?;
    }
    if capabilities.contains(&RoleCapability::JudgmentTypesafe) {
        require(
            matches!(scope, RoleScope::ReadOnly),
            "INVALID_SCOPE",
            "judgment_typesafe capability requires read_only scope",
        )?;
    }
    let distinct: BTreeSet<_> = spec.worker_profile_ids.iter().collect();
    require(
        distinct.len() <= MAX_ROLES && distinct.len() == spec.worker_profile_ids.len(),
        "INVALID_REQUEST",
        "specify at most 64 distinct Worker profile IDs",
    )?;
    for id in &distinct {
        validate_id(id)?;
        require(
            profiles::get(db, id)?["role"] == "worker",
            "PROFILE_ROLE_CONFLICT",
            "a Worker role preset can reference only Worker profiles",
        )?;
    }
    let revision = current + 1;
    let preset = Preset {
        id: spec.id.clone(),
        revision,
        name: spec.name.clone(),
        description: spec.description.clone(),
        instructions: spec.instructions.clone(),
        scope,
        worker_profile_ids: distinct.into_iter().cloned().collect(),
        enabled: spec.enabled,
        output_contract,
        capabilities,
        builtin: registry.get(&spec.id).is_some_and(|r| r.builtin),
    };
    require(
        serde_json::to_vec(&preset)?.len() <= MAX_PRESET_BYTES,
        "INVALID_REQUEST",
        "encoded Worker role preset exceeds 24 KiB",
    )?;
    require(
        serde_json::to_vec(&preset.summary())?.len() + 2 <= FOCUSED_PAGE_BYTES,
        "INVALID_REQUEST",
        "encoded Supervisor role summary exceeds the catalog page size",
    )?;
    db.execute(
        "INSERT INTO worker_role_revision(generation,id,revision,name,description,instructions,
            scope,worker_profile_ids,enabled,output_contract,capabilities)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            generation,
            preset.id,
            revision,
            preset.name,
            preset.description,
            preset.instructions,
            serde_json::to_string(&preset.scope)?,
            serde_json::to_string(&preset.worker_profile_ids)?,
            preset.enabled,
            preset.output_contract.as_str(),
            serde_json::to_string(&preset.capabilities)?,
        ],
    )?;
    event(db, "worker_role.upserted", revision)?;
    Ok(json!({
        "id":spec.id,"revision":revision,"enabled":spec.enabled,
        "output_contract":preset.output_contract,"capabilities":preset.capabilities
    }))
}

pub(super) struct PlanningContext {
    pub(super) id: i64,
    pub(super) objective: i64,
    pub(super) generation: String,
    pub(super) policy_revision: i64,
    pub(super) base_oid: String,
    pub(super) policy: AutomationPolicy,
    pub(super) profiles: Vec<Value>,
}

pub(super) fn planning_context(db: &Connection, id: i64) -> Result<PlanningContext> {
    let (objective, generation, policy_revision, base_oid, policy, snapshots): (
        i64,
        String,
        i64,
        String,
        String,
        String,
    ) = db.query_row(
        "SELECT r.objective_id,r.generation,r.policy_revision,r.base_oid,p.policy,r.profile_snapshots
         FROM automation_run r
         JOIN automation_policy p ON p.generation=r.generation AND p.revision=r.policy_revision
         WHERE r.id=?1",
        [id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    #[derive(Deserialize)]
    struct Snapshots {
        workers: Vec<Value>,
    }
    Ok(PlanningContext {
        id,
        objective,
        generation,
        policy_revision,
        base_oid,
        policy: serde_json::from_str(&policy)?,
        profiles: serde_json::from_str::<Snapshots>(&snapshots)?.workers,
    })
}

pub(super) fn catalog_page(
    mut entries: Vec<(String, Value)>,
    section: Option<CatalogSection>,
    this_section: CatalogSection,
    cursor: Option<&str>,
    default_bytes: usize,
) -> Result<(Vec<Value>, Option<String>)> {
    let bytes = match section {
        None => default_bytes,
        Some(selected) if selected == this_section => FOCUSED_PAGE_BYTES,
        Some(_) => return Ok((Vec::new(), None)),
    };
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut values = Vec::new();
    let mut size = 2; // Opening and closing brackets.
    let mut after = cursor.unwrap_or_default().to_owned();
    for (key, value) in entries {
        if cursor.is_some_and(|previous| key.as_str() <= previous) {
            continue;
        }
        let encoded = serde_json::to_vec(&value)?.len();
        let next_size = size + encoded + usize::from(!values.is_empty());
        if next_size > bytes {
            return Ok((values, Some(after)));
        }
        size = next_size;
        values.push(value);
        after = key;
    }
    Ok((values, None))
}

pub fn list_with_registry(
    db: &Connection,
    registry: &RoleRegistry,
    operator: bool,
    run_id: Option<i64>,
    section: Option<CatalogSection>,
    cursor: Option<&str>,
    query: Option<&str>,
) -> Result<Value> {
    require(
        cursor.is_none() || section.is_some(),
        "INVALID_REQUEST",
        "pass a catalog section when continuing a page",
    )?;
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
        validate_id(cursor)?;
    }
    let query = if let Some(query) = query {
        require(
            section == Some(CatalogSection::Roles),
            "INVALID_REQUEST",
            "a catalog query requires the roles section",
        )?;
        require(
            !query.trim().is_empty() && query.len() <= 128 && !query.chars().any(char::is_control),
            "INVALID_REQUEST",
            "a catalog query must contain 1–128 bytes of printable text",
        )?;
        Some(query.trim().to_lowercase())
    } else {
        None
    };
    let generation = History::load(db)?.id.generation;
    let mut roles: Vec<_> = presets_with_registry(db, &generation, registry)?
        .into_values()
        .collect();
    if operator && section.is_none() {
        return Ok(json!({"roles":roles,"worker_profiles":[],"write_scopes":[]}));
    }

    let context = run_id.map(|id| planning_context(db, id)).transpose()?;
    let mut worker_profiles = Vec::new();
    let mut write_scopes = Vec::new();
    if let Some(ctx) = &context {
        for profile in &ctx.profiles {
            let id = profile["id"]
                .as_str()
                .context("pinned Worker profile has no ID")?;
            worker_profiles.push((id.into(), json!({
                "id":id,"work_scope":profile["work_scope"],"capabilities":profile["capabilities"]
            })));
        }
        write_scopes.extend(
            ctx.policy
                .write_scopes
                .iter()
                .enumerate()
                .map(|(index, scope)| (format!("{index:02}"), json!(scope))),
        );
        roles.retain_mut(|role| {
            let unrestricted = role.worker_profile_ids.is_empty();
            role.worker_profile_ids
                .retain(|id| ctx.policy.worker_profile_ids.contains(id));
            role.enabled && (unrestricted || !role.worker_profile_ids.is_empty())
        });
    } else if !operator {
        roles.retain(|role| role.enabled);
        for role in &mut roles {
            role.worker_profile_ids.clear();
        }
    }
    if let Some(query) = &query {
        roles.retain(|role| {
            role.id.to_ascii_lowercase().contains(query) || role.name.to_lowercase().contains(query)
        });
    }
    let (roles, next_role) = catalog_page(
        roles
            .into_iter()
            .map(|role| (role.id.clone(), role.summary()))
            .collect(),
        section,
        CatalogSection::Roles,
        cursor,
        2048,
    )?;
    let (worker_profiles, next_profile) = catalog_page(
        worker_profiles,
        section,
        CatalogSection::WorkerProfiles,
        cursor,
        1024,
    )?;
    let (write_scopes, next_scope) = catalog_page(
        write_scopes,
        section,
        CatalogSection::WriteScopes,
        cursor,
        1024,
    )?;
    Ok(json!({
        "roles":roles,"worker_profiles":worker_profiles,"write_scopes":write_scopes,
        "next":{"roles":next_role,"worker_profiles":next_profile,"write_scopes":next_scope}
    }))
}

pub fn decode_role(encoded: Option<String>) -> Result<Option<RoleSnapshot>> {
    encoded
        .map(|value| serde_json::from_str(&value).context("read pinned Worker role"))
        .transpose()
}
