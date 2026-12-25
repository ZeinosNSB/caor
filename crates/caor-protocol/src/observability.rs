//! Domain types for Agent Activity Inspector and Structured Code Review Findings.

use serde::{Deserialize, Serialize};

/// Evidence tier for an observed, inferred, or verified agent activity record.
///
/// Only `Verified` changes (from Git / verification seals) may satisfy review
/// or delivery gates. `Observed` and `Inferred` records are strictly for
/// observability and never bypass verification evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityTier {
    Observed,
    Inferred,
    Verified,
}

impl ActivityTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Inferred => "inferred",
            Self::Verified => "verified",
        }
    }
}

/// Source subsystem that emitted an activity record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySource {
    WorkerBroker,
    ProviderNative,
    SessionLog,
    GitVerified,
}

impl ActivitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkerBroker => "worker_broker",
            Self::ProviderNative => "provider_native",
            Self::SessionLog => "session_log",
            Self::GitVerified => "git_verified",
        }
    }
}

/// File or tool operation category tracked per attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityOp {
    Read,
    Create,
    Modify,
    Delete,
    Revert,
    Test,
    Commit,
}

impl ActivityOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Create => "create",
            Self::Modify => "modify",
            Self::Delete => "delete",
            Self::Revert => "revert",
            Self::Test => "test",
            Self::Commit => "commit",
        }
    }
}

/// Outcome of a tracked tool or filesystem operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Ok,
    Error,
    Denied,
}

impl ActivityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Denied => "denied",
        }
    }
}

/// Severity of a structured code review finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Blocking,
    ShouldFix,
    Note,
}

impl FindingSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::ShouldFix => "should_fix",
            Self::Note => "note",
        }
    }
}

/// Resolution lifecycle status of a structured review finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingStatus {
    Open,
    Acknowledged,
    Resolved,
    Wontfix,
    Stale,
}

impl FindingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Acknowledged => "acknowledged",
            Self::Resolved => "resolved",
            Self::Wontfix => "wontfix",
            Self::Stale => "stale",
        }
    }
}

/// Who authored a structured review finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingAuthorKind {
    Operator,
    ReviewerAgent,
}

impl FindingAuthorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::ReviewerAgent => "reviewer_agent",
        }
    }
}
