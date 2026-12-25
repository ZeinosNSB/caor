//! Shared wire protocol primitives, error types, and framing for CAOR.
//!
//! This crate intentionally has zero database, OS, or HTTP dependencies so it
//! sits at the bottom of the workspace DAG.
use std::io::{self, BufRead, Read};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub mod error;
pub mod judgment;
pub mod observability;
pub mod output_contracts;

pub use error::{Rejected, RejectionCode, reject, require};

pub const MAX_COMMAND: usize = 64 * 1024;
pub const MAX_FRAME: usize = 1024 * 1024;

pub fn validate_text(text: &str) -> Result<(), Rejected> {
    require(
        !text.trim().is_empty()
            && text.len() <= 2048
            && !text.chars().any(|c| c.is_control() && c != '\n'),
        "INVALID_REQUEST",
        "text must be 1–2048 bytes and contain only printable text or newlines",
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    Operator,
    Supervisor,
    Worker,
}

impl Actor {
    pub fn name(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Supervisor => "supervisor",
            Self::Worker => "worker",
        }
    }

    pub fn peer(self) -> Option<Self> {
        match self {
            Self::Supervisor => Some(Self::Worker),
            Self::Worker => Some(Self::Supervisor),
            Self::Operator => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    Omp,
    Codex,
    Antigravity,
    Claude,
}

impl ProviderId {
    pub fn name(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Progress,
    Blocked,
    Final,
}

impl ReportKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Blocked => "blocked",
            Self::Final => "final",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HistoryId {
    pub state_id: String,
    pub lineage_id: String,
    pub generation: String,
}

pub fn failure(request_id: Option<&str>, code: &str, message: &str) -> Value {
    json!({"v":1, "request_id":request_id, "ok":false, "error":{"code":code,"message":message}})
}

pub fn read_line(reader: &mut impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (reader as &mut dyn BufRead)
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() > limit || bytes.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a bounded JSON line",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_text_enforces_bounds_and_control_chars() {
        assert!(validate_text("hello\nworld").is_ok());
        assert!(validate_text("   ").is_err());
        assert!(validate_text("bad\x00byte").is_err());
        assert!(validate_text(&"a".repeat(2049)).is_err());
    }

    #[test]
    fn read_line_enforces_limit_and_newline() {
        let mut ok = io::Cursor::new(b"{\"ok\":true}\n".as_slice());
        assert_eq!(read_line(&mut ok, 32).unwrap(), b"{\"ok\":true}");

        let mut no_nl = io::Cursor::new(b"abc".as_slice());
        assert!(read_line(&mut no_nl, 32).is_err());

        let mut too_long = io::Cursor::new(b"abcdef\n".as_slice());
        assert!(read_line(&mut too_long, 4).is_err());
    }
}
