//! Pure serde runtime specification structs shared between engine policy checks
//! and provider adapters.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

fn default_agy_mode() -> String {
    "offline_acp".into()
}
fn default_agy_timeout() -> u64 {
    120
}
fn default_agy_max_turns() -> u32 {
    4
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAntigravitySpec {
    #[serde(default)]
    pub executable: Option<PathBuf>,
    #[serde(default)]
    pub self_bin: Option<PathBuf>,
    #[serde(default = "default_agy_mode")]
    pub mode: String, // "offline_acp" | "managed_native_readonly"
    #[serde(default)]
    pub allow_reduced_trust_agy: bool,
    #[serde(default)]
    pub auth_token_path: Option<PathBuf>,
    #[serde(default)]
    pub installation_id_path: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default = "default_agy_timeout")]
    pub turn_timeout_secs: u64,
    #[serde(default = "default_agy_max_turns")]
    pub max_turns: u32,
}

fn default_effort() -> String {
    "xhigh".into()
}
fn default_turn_timeout() -> u64 {
    180
}
fn default_max_turns() -> u32 {
    6
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexMode {
    #[default]
    Offline,
    TrustedNative,
}

impl CodexMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::TrustedNative => "trusted_native",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCodexSpec {
    #[serde(default)]
    pub executable: Option<PathBuf>,
    #[serde(default)]
    pub self_bin: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_effort")]
    pub reasoning_effort: String,
    #[serde(default)]
    pub mode: CodexMode,
    #[serde(default)]
    pub acknowledge_provider_policy_trust: bool,
    #[serde(default)]
    pub auth_json: Option<PathBuf>,
    #[serde(default)]
    pub config_toml: Option<PathBuf>,
    #[serde(default = "default_turn_timeout")]
    pub turn_timeout_secs: u64,
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_turn_timeout")]
    pub invocation_timeout_secs: u64,
}

fn default_claude_timeout() -> u64 {
    180
}
fn default_claude_max_turns() -> u32 {
    6
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeMode {
    #[default]
    Offline,
    TrustedNative,
}

impl ClaudeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::TrustedNative => "trusted_native",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeClaudeSpec {
    #[serde(default)]
    pub executable: Option<PathBuf>,
    #[serde(default)]
    pub self_bin: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub mode: ClaudeMode,
    #[serde(default)]
    pub acknowledge_provider_policy_trust: bool,
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
    #[serde(default = "default_claude_timeout")]
    pub turn_timeout_secs: u64,
    #[serde(default = "default_claude_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_claude_timeout")]
    pub invocation_timeout_secs: u64,
}

fn default_mode() -> String {
    "managed_offline".into()
}
fn default_max_per_run() -> u32 {
    12
}
fn default_max_total() -> u32 {
    24
}
fn default_req_timeout() -> u64 {
    50
}
fn default_session_timeout() -> u64 {
    360
}
fn default_max_tokens() -> u32 {
    768
}
fn default_context_window() -> u32 {
    8192
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeOmpSpec {
    #[serde(default)]
    pub omp_executable: Option<PathBuf>,
    #[serde(default)]
    pub bun_executable: Option<PathBuf>,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_max_per_run")]
    pub max_requests_per_run: u32,
    #[serde(default = "default_max_total")]
    pub max_requests_total: u32,
    #[serde(default = "default_req_timeout")]
    pub request_timeout_secs: u64,
    #[serde(default = "default_session_timeout")]
    pub session_timeout_secs: u64,
    #[serde(default = "default_max_tokens")]
    pub max_output_tokens: u32,
    #[serde(default = "default_context_window")]
    pub context_window: u32,
    #[serde(default)]
    pub models_yml: Option<PathBuf>,
    #[serde(default)]
    pub expected_upstream_url: Option<String>,
    #[serde(default)]
    pub mock_relay_socket: Option<PathBuf>,
    #[serde(default)]
    pub auto_dispatch: Option<bool>,
}

impl RuntimeOmpSpec {
    pub fn upstream_model(&self) -> Result<&str> {
        let Some(raw_model) = self.model.as_deref().filter(|s| !s.is_empty()) else {
            anyhow::bail!("omp.model is not configured; using CLI default model");
        };
        let valid_segment = |value: &str| {
            !value.is_empty()
                && value != "."
                && value != ".."
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        };
        ensure!(
            self.route.len() <= 64 && valid_segment(&self.route),
            "invalid omp.route"
        );
        let model = match raw_model.split_once('/') {
            Some((route, model)) if route == self.route => model,
            Some(_) => {
                anyhow::bail!("qualified omp.model must start with omp.route followed by '/'")
            }
            None => raw_model,
        };
        ensure!(
            model.len() <= 128 && model.split('/').all(valid_segment),
            "invalid omp.model ID"
        );
        Ok(model)
    }
}
