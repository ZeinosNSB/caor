use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::worker_roles::RoleScope;
use caor_protocol::output_contracts::OutputContractKind;

pub const RESERVED_SUPERVISOR_ALIAS: &str = "supervisor";
pub const MAX_ROLE_INSTRUCTIONS_BYTES: usize = 16 * 1024;

const BASE_CONTRACT_MD: &str = include_str!("../../../roles/_base.md");

const BUILTIN_ROLE_FILES: [(&str, &str); 10] = [
    ("general", include_str!("../../../roles/general.md")),
    ("planner", include_str!("../../../roles/planner.md")),
    ("architect", include_str!("../../../roles/architect.md")),
    ("researcher", include_str!("../../../roles/researcher.md")),
    ("coder", include_str!("../../../roles/coder.md")),
    ("designer", include_str!("../../../roles/designer.md")),
    ("debugger", include_str!("../../../roles/debugger.md")),
    ("reviewer", include_str!("../../../roles/reviewer.md")),
    ("verifier", include_str!("../../../roles/verifier.md")),
    ("judge", include_str!("../../../roles/judge.md")),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleCapability {
    ValidationExec,
    JudgmentTypesafe,
}

impl RoleCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ValidationExec => "validation_exec",
            Self::JudgmentTypesafe => "judgment_typesafe",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "validation_exec" => Some(Self::ValidationExec),
            "judgment_typesafe" => Some(Self::JudgmentTypesafe),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultAccess {
    ReadOnly,
    ReadOnlyValidation,
    ReadWrite,
    ReadWriteScoped,
}

impl DefaultAccess {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "read_only" => Some(Self::ReadOnly),
            "read_only_validation" => Some(Self::ReadOnlyValidation),
            "read_write" => Some(Self::ReadWrite),
            "read_write_scoped" => Some(Self::ReadWriteScoped),
            _ => None,
        }
    }

    pub fn to_role_scope(self) -> RoleScope {
        match self {
            Self::ReadOnly => RoleScope::ReadOnly,
            Self::ReadOnlyValidation => RoleScope::ReadOnlyValidation,
            Self::ReadWrite | Self::ReadWriteScoped => RoleScope::Worktree {
                paths: vec![".".into()],
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RoleDefinition {
    pub alias: String,
    pub display_name: String,
    pub description: String,
    pub default_access: DefaultAccess,
    pub scope: RoleScope,
    pub capabilities: Vec<RoleCapability>,
    pub output_contract: OutputContractKind,
    pub instructions: String,
    pub builtin: bool,
}

#[derive(Clone)]
pub struct RoleRegistry {
    base_contract: String,
    roles: BTreeMap<String, RoleDefinition>,
}

impl RoleRegistry {
    pub fn builtins() -> &'static Self {
        static BUILTINS: OnceLock<RoleRegistry> = OnceLock::new();
        BUILTINS.get_or_init(|| {
            Self::from_builtin_sources().expect("embedded built-in role definitions must be valid")
        })
    }

    fn from_builtin_sources() -> Result<Self> {
        let mut roles = BTreeMap::new();
        for (expected_alias, source) in BUILTIN_ROLE_FILES {
            let role = parse_role_markdown(source, true)
                .with_context(|| format!("parse embedded role '{expected_alias}'"))?;
            ensure!(
                role.alias == expected_alias,
                "embedded role file '{expected_alias}' declared mismatched alias '{}'",
                role.alias
            );
            ensure!(
                roles.insert(role.alias.clone(), role).is_none(),
                "duplicate embedded role alias '{expected_alias}'"
            );
        }
        Ok(Self {
            base_contract: BASE_CONTRACT_MD.trim().to_owned(),
            roles,
        })
    }

    /// Loads built-in roles overlaid with optional declarative `.md` files from `roles_dir`.
    /// Files named `_base.md` override the shared worker contract; other `.md` files register
    /// custom roles or override built-in definitions with identical aliases.
    pub fn load_with_dir(roles_dir: Option<&Path>) -> Result<Self> {
        let Some(dir) = roles_dir else {
            return Ok(Self::builtins().clone());
        };
        let mut registry = Self::builtins().clone();
        ensure!(
            dir.is_dir(),
            "roles_dir '{}' must be an existing directory",
            dir.display()
        );
        let mut entries: Vec<_> = fs::read_dir(dir)
            .with_context(|| format!("read roles_dir '{}'", dir.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let content = fs::read_to_string(&path)
                .with_context(|| format!("read role file '{}'", path.display()))?;
            if path.file_name().and_then(|n| n.to_str()) == Some("_base.md") {
                let trimmed = content.trim();
                ensure!(
                    !trimmed.is_empty() && trimmed.len() <= MAX_ROLE_INSTRUCTIONS_BYTES,
                    "custom _base.md must be 1..={MAX_ROLE_INSTRUCTIONS_BYTES} bytes"
                );
                registry.base_contract = trimmed.to_owned();
                continue;
            }
            let role = parse_role_markdown(&content, false)
                .with_context(|| format!("parse role file '{}'", path.display()))?;
            registry.register_custom(role)?;
        }
        Ok(registry)
    }

    pub fn register_custom(&mut self, mut role: RoleDefinition) -> Result<()> {
        validate_role_definition(&role)?;
        role.builtin = false;
        self.roles.insert(role.alias.clone(), role);
        Ok(())
    }

    pub fn base_contract(&self) -> &str {
        &self.base_contract
    }

    pub fn get(&self, alias: &str) -> Option<&RoleDefinition> {
        self.roles.get(alias)
    }

    pub fn list(&self) -> impl Iterator<Item = &RoleDefinition> {
        self.roles.values()
    }

    pub fn len(&self) -> usize {
        self.roles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roles.is_empty()
    }
}

pub fn validate_role_alias(alias: &str) -> Result<()> {
    ensure!(
        !alias.eq_ignore_ascii_case(RESERVED_SUPERVISOR_ALIAS),
        "'{RESERVED_SUPERVISOR_ALIAS}' is reserved and cannot be registered as a worker role preset"
    );
    ensure!(
        (1..=64).contains(&alias.len())
            && alias
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "role alias must contain 1–64 alphanumeric, dot, dash, or underscore characters"
    );
    Ok(())
}

pub fn validate_role_definition(role: &RoleDefinition) -> Result<()> {
    validate_role_alias(&role.alias)?;
    ensure!(
        !role.display_name.trim().is_empty() && role.display_name.len() <= 128,
        "display_name must be 1..=128 bytes"
    );
    ensure!(
        !role.description.trim().is_empty() && role.description.len() <= 512,
        "description must be 1..=512 bytes"
    );
    ensure!(
        !role.instructions.trim().is_empty()
            && role.instructions.len() <= MAX_ROLE_INSTRUCTIONS_BYTES
            && !role
                .instructions
                .chars()
                .any(|c| c.is_control() && c != '\n'),
        "role instructions must be 1..={MAX_ROLE_INSTRUCTIONS_BYTES} bytes of printable text or newlines"
    );
    if role.capabilities.contains(&RoleCapability::ValidationExec) {
        ensure!(
            matches!(
                role.scope,
                RoleScope::ReadOnlyValidation | RoleScope::Worktree { .. }
            ),
            "validation_exec capability requires read_only_validation or worktree scope"
        );
    }
    if role
        .capabilities
        .contains(&RoleCapability::JudgmentTypesafe)
    {
        ensure!(
            matches!(role.scope, RoleScope::ReadOnly),
            "judgment_typesafe capability requires read_only scope"
        );
    }
    Ok(())
}

/// Parses a declarative role Markdown file with strict YAML frontmatter.
pub fn parse_role_markdown(source: &str, builtin: bool) -> Result<RoleDefinition> {
    let normalized = source.replace("\r\n", "\n");
    let rest = normalized
        .strip_prefix("---\n")
        .context("role definition must start with YAML frontmatter '---'")?;
    let Some((frontmatter, body)) = rest.split_once("\n---\n") else {
        bail!("role definition frontmatter must be terminated with '---'");
    };

    let mut alias: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut default_access: Option<DefaultAccess> = None;
    let mut output_contract: Option<OutputContractKind> = None;
    let mut capabilities: Vec<RoleCapability> = Vec::new();
    let mut in_capabilities_list = false;

    for raw_line in frontmatter.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if in_capabilities_list {
            if let Some(item) = line.strip_prefix("- ") {
                let cap = RoleCapability::parse(strip_quotes(item.trim()))
                    .with_context(|| format!("unknown capability '{}'", item.trim()))?;
                if !capabilities.contains(&cap) {
                    capabilities.push(cap);
                }
                continue;
            }
            in_capabilities_list = false;
        }
        let Some((key, value)) = line.split_once(':') else {
            bail!("invalid frontmatter line: '{line}'");
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "alias" => alias = Some(strip_quotes(value).to_owned()),
            "display_name" => display_name = Some(strip_quotes(value).to_owned()),
            "description" => description = Some(strip_quotes(value).to_owned()),
            "default_access" => {
                default_access = Some(
                    DefaultAccess::parse(strip_quotes(value))
                        .with_context(|| format!("unknown default_access '{value}'"))?,
                );
            }
            "output_contract" => {
                output_contract = Some(
                    OutputContractKind::parse(strip_quotes(value))
                        .with_context(|| format!("unknown output_contract '{value}'"))?,
                );
            }
            "capabilities" => {
                if value.is_empty() {
                    in_capabilities_list = true;
                } else {
                    let inner = value
                        .strip_prefix('[')
                        .and_then(|v| v.strip_suffix(']'))
                        .context("capabilities must be a YAML list '[...]' or block items")?;
                    for part in inner.split(',') {
                        let item = strip_quotes(part.trim());
                        if item.is_empty() {
                            continue;
                        }
                        let cap = RoleCapability::parse(item)
                            .with_context(|| format!("unknown capability '{item}'"))?;
                        if !capabilities.contains(&cap) {
                            capabilities.push(cap);
                        }
                    }
                }
            }
            other => bail!("unknown role frontmatter key '{other}'"),
        }
    }

    let default_access = default_access.context("missing required frontmatter 'default_access'")?;
    let role = RoleDefinition {
        alias: alias.context("missing required frontmatter 'alias'")?,
        display_name: display_name.context("missing required frontmatter 'display_name'")?,
        description: description.context("missing required frontmatter 'description'")?,
        scope: default_access.to_role_scope(),
        default_access,
        capabilities,
        output_contract: output_contract
            .context("missing required frontmatter 'output_contract'")?,
        instructions: body.trim().to_owned(),
        builtin,
    };
    validate_role_definition(&role)?;
    Ok(role)
}

fn strip_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(s)
}
