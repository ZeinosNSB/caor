//! Pure judgment domain types and provider trait (zero I/O, zero DB).
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_STATE_BYTES: usize = 32 * 1024;
const MAX_CRITERIA: usize = 8;
const MAX_CANDIDATES: usize = 8;

fn default_typesafe_endpoint() -> String {
    "https://api.typesafe.ai/v1/systemone".into()
}
fn default_typesafe_model() -> String {
    "jev-latest".into()
}
fn default_typesafe_provider_preset() -> String {
    "typesafe_cloud".into()
}
fn default_typesafe_timeout() -> u64 {
    20
}
fn default_abstain_threshold() -> f64 {
    0.60
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeTypeSafeSpec {
    #[serde(default = "default_typesafe_provider_preset")]
    pub provider_preset: String,
    #[serde(default = "default_typesafe_endpoint")]
    pub endpoint_url: String,
    #[serde(default = "default_typesafe_model")]
    pub model: String,
    #[serde(default)]
    pub api_key_file: Option<PathBuf>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default = "default_typesafe_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_abstain_threshold")]
    pub abstain_confidence_threshold: f64,
    #[serde(default)]
    pub classify_stalled_attempts: bool,
}

impl Default for RuntimeTypeSafeSpec {
    fn default() -> Self {
        Self {
            provider_preset: default_typesafe_provider_preset(),
            endpoint_url: default_typesafe_endpoint(),
            model: default_typesafe_model(),
            api_key_file: None,
            api_key_env: Some("TYPESAFE_API_KEY".into()),
            timeout_secs: default_typesafe_timeout(),
            abstain_confidence_threshold: default_abstain_threshold(),
            classify_stalled_attempts: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineVerdict {
    Approve,
    Reject,
    RequestChanges,
    Abstain,
}

impl EngineVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::RequestChanges => "request_changes",
            Self::Abstain => "abstain",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "approve" => Some(Self::Approve),
            "reject" => Some(Self::Reject),
            "request_changes" => Some(Self::RequestChanges),
            "abstain" => Some(Self::Abstain),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentMode {
    EvaluateEvidence,
    CompareCandidates,
    ResolveConflict,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JudgmentCriterion {
    pub id: String,
    pub instructions: String,
    pub rubric: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JudgmentCandidate {
    pub id: String,
    pub description: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JudgmentRequest {
    pub mode: JudgmentMode,
    pub state: String,
    #[serde(default)]
    pub criteria: Vec<JudgmentCriterion>,
    #[serde(default)]
    pub candidates: Vec<JudgmentCandidate>,
    #[serde(default)]
    pub abstain_threshold: Option<f64>,
}

impl JudgmentRequest {
    pub fn validate(&self) -> Result<(), JudgmentError> {
        if self.state.trim().is_empty() || self.state.len() > MAX_STATE_BYTES {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "judgment state must be 1..=32768 bytes",
            ));
        }
        if self.criteria.len() > MAX_CRITERIA {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "judgment request supports at most 8 criteria",
            ));
        }
        for c in &self.criteria {
            if !valid_id(&c.id)
                || c.instructions.trim().is_empty()
                || !(2..=10).contains(&c.rubric.len())
                || c.rubric.iter().any(|lvl| lvl.trim().is_empty())
            {
                return Err(JudgmentError::new(
                    "INVALID_REQUEST",
                    "each judgment criterion requires a valid id, instructions, and 2..=10 non-empty rubric levels",
                ));
            }
        }
        if self.candidates.len() > MAX_CANDIDATES {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "judgment request supports at most 8 candidates",
            ));
        }
        if self.mode == JudgmentMode::CompareCandidates && self.candidates.len() < 2 {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "compare_candidates mode requires at least 2 candidates",
            ));
        }
        for cand in &self.candidates {
            if !valid_id(&cand.id) || cand.description.trim().is_empty() {
                return Err(JudgmentError::new(
                    "INVALID_REQUEST",
                    "each judgment candidate requires a valid id and non-empty description",
                ));
            }
        }
        if let Some(t) = self.abstain_threshold
            && (!t.is_finite() || !(0.0..=1.0).contains(&t))
        {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "abstain_threshold must be between 0.0 and 1.0",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct CriterionScore {
    pub id: String,
    pub score: f64,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
    #[serde(default)]
    pub legend: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct JudgmentResult {
    pub provider: String,
    pub model: String,
    pub verdict: EngineVerdict,
    pub confidence: f64,
    pub abstained: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstention_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winning_candidate: Option<String>,
    pub verdict_probabilities: BTreeMap<String, f64>,
    pub criteria_scores: Vec<CriterionScore>,
    pub evidence_sufficient_prob: f64,
    pub recommendation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct JudgmentError {
    pub code: &'static str,
    pub message: String,
}

impl JudgmentError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Runtime-independent judgment capability interface.
pub trait JudgmentProvider: Send + Sync {
    fn name(&self) -> &str;
    fn evaluate(&self, request: &JudgmentRequest) -> Result<JudgmentResult, JudgmentError>;
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
