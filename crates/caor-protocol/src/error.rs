//! Typed rejection codes and wire error helpers shared across CAOR crates.

/// Structured classification of domain rejection codes matched by engine logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionCode {
    VerificationBusy,
    Capacity,
    RecoveryHold,
    PlanInvalid,
    InvalidRequest,
    Conflict,
    RequestConflict,
    ReceiptExpired,
    Denied,
    NotFound,
    Other(&'static str),
}

impl RejectionCode {
    pub fn from_wire(code: &'static str) -> Self {
        match code {
            "VERIFICATION_BUSY" => Self::VerificationBusy,
            "CAPACITY" => Self::Capacity,
            "RECOVERY_HOLD" => Self::RecoveryHold,
            "PLAN_INVALID" => Self::PlanInvalid,
            "INVALID_REQUEST" => Self::InvalidRequest,
            "CONFLICT" => Self::Conflict,
            "REQUEST_CONFLICT" => Self::RequestConflict,
            "RECEIPT_EXPIRED" => Self::ReceiptExpired,
            "DENIED" => Self::Denied,
            "NOT_FOUND" => Self::NotFound,
            other => Self::Other(other),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerificationBusy => "VERIFICATION_BUSY",
            Self::Capacity => "CAPACITY",
            Self::RecoveryHold => "RECOVERY_HOLD",
            Self::PlanInvalid => "PLAN_INVALID",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::Conflict => "CONFLICT",
            Self::RequestConflict => "REQUEST_CONFLICT",
            Self::ReceiptExpired => "RECEIPT_EXPIRED",
            Self::Denied => "DENIED",
            Self::NotFound => "NOT_FOUND",
            Self::Other(code) => code,
        }
    }

    /// Whether an automatic admission check should defer instead of failing hard.
    pub fn is_deferrable_admission(self) -> bool {
        matches!(
            self,
            Self::VerificationBusy | Self::Capacity | Self::RecoveryHold
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{1}")]
pub struct Rejected(pub &'static str, pub &'static str);

impl Rejected {
    pub fn code(&self) -> &'static str {
        self.0
    }

    pub fn message(&self) -> &'static str {
        self.1
    }

    pub fn typed_code(&self) -> RejectionCode {
        RejectionCode::from_wire(self.0)
    }
}

pub fn reject<T>(code: &'static str, reason: &'static str) -> Result<T, Rejected> {
    Err(Rejected(code, reason))
}

pub fn require(condition: bool, code: &'static str, why: &'static str) -> Result<(), Rejected> {
    if condition { Ok(()) } else { reject(code, why) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejection_code_roundtrips_and_classifies_deferrable() {
        for code in [
            "VERIFICATION_BUSY",
            "CAPACITY",
            "RECOVERY_HOLD",
            "PLAN_INVALID",
            "INVALID_REQUEST",
            "CONFLICT",
            "REQUEST_CONFLICT",
            "RECEIPT_EXPIRED",
            "DENIED",
            "NOT_FOUND",
            "CUSTOM_CODE",
        ] {
            let parsed = RejectionCode::from_wire(code);
            assert_eq!(parsed.as_str(), code);
        }
        assert!(RejectionCode::VerificationBusy.is_deferrable_admission());
        assert!(RejectionCode::Capacity.is_deferrable_admission());
        assert!(RejectionCode::RecoveryHold.is_deferrable_admission());
        assert!(!RejectionCode::PlanInvalid.is_deferrable_admission());
        assert!(!RejectionCode::Other("X").is_deferrable_admission());
    }
}
