use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Rejected, reject, require};

/// Canonical output contract identifier matching each built-in worker role.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OutputContractKind {
    #[default]
    General,
    Planner,
    Architect,
    Researcher,
    Coder,
    Designer,
    Debugger,
    Reviewer,
    Verifier,
    Judge,
}

impl OutputContractKind {
    pub const ALL: [Self; 10] = [
        Self::General,
        Self::Planner,
        Self::Architect,
        Self::Researcher,
        Self::Coder,
        Self::Designer,
        Self::Debugger,
        Self::Reviewer,
        Self::Verifier,
        Self::Judge,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Planner => "planner",
            Self::Architect => "architect",
            Self::Researcher => "researcher",
            Self::Coder => "coder",
            Self::Designer => "designer",
            Self::Debugger => "debugger",
            Self::Reviewer => "reviewer",
            Self::Verifier => "verifier",
            Self::Judge => "judge",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "general" => Some(Self::General),
            "planner" => Some(Self::Planner),
            "architect" => Some(Self::Architect),
            "researcher" => Some(Self::Researcher),
            "coder" => Some(Self::Coder),
            "designer" => Some(Self::Designer),
            "debugger" => Some(Self::Debugger),
            "reviewer" => Some(Self::Reviewer),
            "verifier" => Some(Self::Verifier),
            "judge" => Some(Self::Judge),
            _ => None,
        }
    }

    pub fn requires_evidence_when_completed(self) -> bool {
        matches!(
            self,
            Self::Researcher
                | Self::Coder
                | Self::Debugger
                | Self::Reviewer
                | Self::Verifier
                | Self::Judge
        )
    }

    pub fn prompt_spec(self) -> &'static str {
        match self {
            Self::General => {
                r#"{"contract":"general","status":"completed|partial|blocked|failed","summary":"...","evidence":[{"kind":"...","reference":"...","detail":"..."}],"blockers":[],"artifacts":[{"path":"...","kind":"...","description":"..."}],"next_actions":[],"result":{"kind":"general","approach":"...","key_outputs":["..."],"open_questions":[]}}"#
            }
            Self::Planner => {
                r#"{"contract":"planner","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"planner","goals":["..."],"tasks":[{"key":"...","title":"...","scope":"...","depends_on":[],"acceptance_criterion":"...","suggested_role":"..."}],"dependencies":[],"risks":[],"open_questions":[]}}"#
            }
            Self::Architect => {
                r#"{"contract":"architect","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"architect","decision_summary":"...","boundaries":["..."],"interfaces":["..."],"tradeoffs":["..."],"risks":[],"migration_notes":[]}}"#
            }
            Self::Researcher => {
                r#"{"contract":"researcher","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"researcher","questions":["..."],"findings":[{"claim":"...","source":"...","confidence":"high|medium|low"}],"alternatives":[],"unknowns":[]}}"#
            }
            Self::Coder => {
                r#"{"contract":"coder","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"coder","changes":["..."],"files_modified":["..."],"tests_run":[{"command":"...","exit_code":0,"outcome":"pass|fail|blocked"}],"candidate_oid":null}}"#
            }
            Self::Designer => {
                r#"{"contract":"designer","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"designer","design_summary":"...","design_tokens":[],"interaction_states":[],"accessibility_checks":[],"files_modified":[]}}"#
            }
            Self::Debugger => {
                r#"{"contract":"debugger","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"debugger","reproduction":"...","root_cause":"...","fix_summary":"...","regression_test":"...","files_modified":[]}}"#
            }
            Self::Reviewer => {
                r#"{"contract":"reviewer","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"reviewer","verdict":"pass|changes_requested|blocked","findings":[{"severity":"blocking|should_fix|note","location":"...","issue":"...","recommendation":"..."}],"coverage_gaps":[],"standards_vs_spec":"..."}}"#
            }
            Self::Verifier => {
                r#"{"contract":"verifier","status":"completed|partial|blocked|failed","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"verifier","checks":[{"command":"...","exit_code":0,"outcome":"pass|fail|inconclusive|blocked","evidence":"..."}],"criteria_status":[{"criterion":"...","status":"pass|fail|unverified"}],"gaps":[]}}"#
            }
            Self::Judge => {
                r#"{"contract":"judge","status":"completed|partial|blocked|failed|abstained","summary":"...","evidence":[...],"blockers":[],"artifacts":[...],"next_actions":[],"result":{"kind":"judge","verdict":"approve|reject|request_changes|abstain","confidence":0.0,"abstained":false,"criteria_scores":[{"id":"...","score":0.0,"confidence":0.0}],"winning_candidate":null,"rationale":"...","recommendation":"..."}}"#
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStatus {
    Completed,
    Partial,
    Blocked,
    Failed,
    Abstained,
}

impl OutputStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Partial => "partial",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Abstained => "abstained",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceItem {
    pub kind: String,
    pub reference: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub path: String,
    pub kind: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedTaskItem {
    pub key: String,
    pub title: String,
    pub scope: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub acceptance_criterion: String,
    pub suggested_role: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchFinding {
    pub claim: String,
    pub source: String,
    pub confidence: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TestRunRecord {
    pub command: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub outcome: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFinding {
    pub severity: String,
    pub location: String,
    pub issue: String,
    pub recommendation: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationCheck {
    pub command: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub outcome: String,
    pub evidence: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CriterionStatus {
    pub criterion: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeScoreSummary {
    pub id: String,
    pub score: f64,
    pub confidence: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleSpecificOutput {
    General {
        approach: String,
        #[serde(default)]
        key_outputs: Vec<String>,
        #[serde(default)]
        open_questions: Vec<String>,
    },
    Planner {
        #[serde(default)]
        goals: Vec<String>,
        #[serde(default)]
        tasks: Vec<PlannedTaskItem>,
        #[serde(default)]
        dependencies: Vec<String>,
        #[serde(default)]
        risks: Vec<String>,
        #[serde(default)]
        open_questions: Vec<String>,
    },
    Architect {
        decision_summary: String,
        #[serde(default)]
        boundaries: Vec<String>,
        #[serde(default)]
        interfaces: Vec<String>,
        #[serde(default)]
        tradeoffs: Vec<String>,
        #[serde(default)]
        risks: Vec<String>,
        #[serde(default)]
        migration_notes: Vec<String>,
    },
    Researcher {
        #[serde(default)]
        questions: Vec<String>,
        #[serde(default)]
        findings: Vec<ResearchFinding>,
        #[serde(default)]
        alternatives: Vec<String>,
        #[serde(default)]
        unknowns: Vec<String>,
    },
    Coder {
        #[serde(default)]
        changes: Vec<String>,
        #[serde(default)]
        files_modified: Vec<String>,
        #[serde(default)]
        tests_run: Vec<TestRunRecord>,
        #[serde(default)]
        candidate_oid: Option<String>,
    },
    Designer {
        design_summary: String,
        #[serde(default)]
        design_tokens: Vec<String>,
        #[serde(default)]
        interaction_states: Vec<String>,
        #[serde(default)]
        accessibility_checks: Vec<String>,
        #[serde(default)]
        files_modified: Vec<String>,
    },
    Debugger {
        reproduction: String,
        root_cause: String,
        fix_summary: String,
        regression_test: String,
        #[serde(default)]
        files_modified: Vec<String>,
    },
    Reviewer {
        verdict: String,
        #[serde(default)]
        findings: Vec<ReviewFinding>,
        #[serde(default)]
        coverage_gaps: Vec<String>,
        standards_vs_spec: String,
    },
    Verifier {
        #[serde(default)]
        checks: Vec<VerificationCheck>,
        #[serde(default)]
        criteria_status: Vec<CriterionStatus>,
        #[serde(default)]
        gaps: Vec<String>,
    },
    Judge {
        verdict: String,
        confidence: f64,
        abstained: bool,
        #[serde(default)]
        criteria_scores: Vec<JudgeScoreSummary>,
        #[serde(default)]
        winning_candidate: Option<String>,
        rationale: String,
        recommendation: String,
    },
}

impl RoleSpecificOutput {
    pub fn kind(&self) -> OutputContractKind {
        match self {
            Self::General { .. } => OutputContractKind::General,
            Self::Planner { .. } => OutputContractKind::Planner,
            Self::Architect { .. } => OutputContractKind::Architect,
            Self::Researcher { .. } => OutputContractKind::Researcher,
            Self::Coder { .. } => OutputContractKind::Coder,
            Self::Designer { .. } => OutputContractKind::Designer,
            Self::Debugger { .. } => OutputContractKind::Debugger,
            Self::Reviewer { .. } => OutputContractKind::Reviewer,
            Self::Verifier { .. } => OutputContractKind::Verifier,
            Self::Judge { .. } => OutputContractKind::Judge,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoleOutput {
    pub contract: OutputContractKind,
    pub status: OutputStatus,
    pub summary: String,
    #[serde(default)]
    pub evidence: Vec<EvidenceItem>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactRef>,
    #[serde(default)]
    pub next_actions: Vec<String>,
    pub result: RoleSpecificOutput,
}

pub struct ValidatedOutput {
    pub contract: OutputContractKind,
    pub status: OutputStatus,
    pub payload_json: String,
}

const MAX_OUTPUT_BYTES: usize = 32 * 1024;

pub fn validate_role_output(
    expected: OutputContractKind,
    value: &Value,
    candidate_review_verdict: Option<&str>,
) -> Result<ValidatedOutput, Rejected> {
    let encoded = serde_json::to_string(value)
        .map_err(|_| Rejected("INVALID_OUTPUT_CONTRACT", "failed to serialize output"))?;
    require(
        encoded.len() <= MAX_OUTPUT_BYTES,
        "INVALID_OUTPUT_CONTRACT",
        "structured output exceeds 32 KiB",
    )?;
    let parsed: RoleOutput = serde_json::from_str(&encoded).map_err(|_| {
        Rejected(
            "INVALID_OUTPUT_CONTRACT",
            "structured output does not match the required role contract schema",
        )
    })?;
    require(
        parsed.contract == expected && parsed.result.kind() == expected,
        "INVALID_OUTPUT_CONTRACT",
        "structured output contract does not match the assigned role",
    )?;
    require(
        !parsed.summary.trim().is_empty(),
        "INVALID_OUTPUT_CONTRACT",
        "structured output summary must not be empty",
    )?;
    if parsed.status == OutputStatus::Completed && expected.requires_evidence_when_completed() {
        require(
            !parsed.evidence.is_empty(),
            "INVALID_OUTPUT_CONTRACT",
            "completed output for this role requires at least one evidence item",
        )?;
    }

    match &parsed.result {
        RoleSpecificOutput::Reviewer {
            verdict, findings, ..
        } => {
            require(
                matches!(verdict.as_str(), "pass" | "changes_requested" | "blocked"),
                "INVALID_OUTPUT_CONTRACT",
                "reviewer verdict must be pass, changes_requested, or blocked",
            )?;
            if let Some(expected_verdict) = candidate_review_verdict {
                require(
                    verdict == expected_verdict,
                    "INVALID_OUTPUT_CONTRACT",
                    "reviewer output verdict must match report review_verdict",
                )?;
            }
            if verdict == "changes_requested" && findings.is_empty() {
                return reject(
                    "INVALID_OUTPUT_CONTRACT",
                    "reviewer changes_requested verdict requires at least one finding",
                );
            }
            for finding in findings {
                require(
                    matches!(
                        finding.severity.as_str(),
                        "blocking" | "should_fix" | "note"
                    ),
                    "INVALID_OUTPUT_CONTRACT",
                    "review finding severity must be blocking, should_fix, or note",
                )?;
            }
        }
        RoleSpecificOutput::Verifier {
            checks,
            criteria_status,
            ..
        } => {
            if parsed.status == OutputStatus::Completed {
                require(
                    !checks.is_empty() && !criteria_status.is_empty(),
                    "INVALID_OUTPUT_CONTRACT",
                    "completed verifier output requires checks and criteria_status",
                )?;
            }
            for check in checks {
                require(
                    matches!(
                        check.outcome.as_str(),
                        "pass" | "fail" | "inconclusive" | "blocked"
                    ),
                    "INVALID_OUTPUT_CONTRACT",
                    "verifier check outcome must be pass, fail, inconclusive, or blocked",
                )?;
            }
            for item in criteria_status {
                require(
                    matches!(item.status.as_str(), "pass" | "fail" | "unverified"),
                    "INVALID_OUTPUT_CONTRACT",
                    "verifier criterion status must be pass, fail, or unverified",
                )?;
            }
        }
        RoleSpecificOutput::Judge {
            verdict,
            confidence,
            abstained,
            criteria_scores,
            ..
        } => {
            require(
                matches!(
                    verdict.as_str(),
                    "approve" | "reject" | "request_changes" | "abstain"
                ),
                "INVALID_OUTPUT_CONTRACT",
                "judge verdict must be approve, reject, request_changes, or abstain",
            )?;
            require(
                confidence.is_finite() && (0.0..=1.0).contains(confidence),
                "INVALID_OUTPUT_CONTRACT",
                "judge confidence must be between 0.0 and 1.0",
            )?;
            require(
                *abstained == (verdict == "abstain"),
                "INVALID_OUTPUT_CONTRACT",
                "judge abstained flag must match verdict 'abstain'",
            )?;
            for score in criteria_scores {
                require(
                    score.score.is_finite()
                        && score.confidence.is_finite()
                        && (0.0..=1.0).contains(&score.confidence),
                    "INVALID_OUTPUT_CONTRACT",
                    "judge criterion score and confidence must be finite values",
                )?;
            }
        }
        RoleSpecificOutput::Planner { tasks, .. } => {
            if parsed.status == OutputStatus::Completed {
                require(
                    !tasks.is_empty(),
                    "INVALID_OUTPUT_CONTRACT",
                    "completed planner output requires at least one planned task",
                )?;
            }
        }
        RoleSpecificOutput::Researcher { findings, .. } => {
            for finding in findings {
                require(
                    !finding.claim.trim().is_empty()
                        && !finding.source.trim().is_empty()
                        && matches!(finding.confidence.as_str(), "high" | "medium" | "low"),
                    "INVALID_OUTPUT_CONTRACT",
                    "researcher findings require claim, source, and confidence (high|medium|low)",
                )?;
            }
        }
        RoleSpecificOutput::Coder { tests_run, .. } => {
            for test in tests_run {
                require(
                    matches!(test.outcome.as_str(), "pass" | "fail" | "blocked"),
                    "INVALID_OUTPUT_CONTRACT",
                    "coder test outcome must be pass, fail, or blocked",
                )?;
            }
        }
        RoleSpecificOutput::General { .. }
        | RoleSpecificOutput::Architect { .. }
        | RoleSpecificOutput::Designer { .. }
        | RoleSpecificOutput::Debugger { .. } => {}
    }

    Ok(ValidatedOutput {
        contract: expected,
        status: parsed.status,
        payload_json: encoded,
    })
}
