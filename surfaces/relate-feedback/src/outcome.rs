//! The submit pipeline's vocabulary (ADR-0588 §1): the coarse outcome, the
//! reason a submit ended as it did, and the one mapping between them.
//!
//! A leaf module: [`crate::submit`] produces the pair, `crate::receipt`
//! records it, and neither owns the vocabulary the other reads.

use serde::{Serialize, Serializer};

/// The coarse result of a submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The sink confirmed the report.
    Sent,
    /// Nothing was attempted: no live grant.
    Skipped,
    /// The report was refused locally or by the sink.
    Rejected,
    /// The send failed and is safe to retry with a fresh id.
    Failed,
    /// No answer: the send may or may not have landed.
    Unknown,
}

impl Outcome {
    /// Only `sent` is a success: a report that did not go out never exits
    /// 0. The CLI's exit code derives from this one predicate.
    pub fn is_success(self) -> bool {
        matches!(self, Outcome::Sent)
    }
}

/// Why the outcome is what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Sent,
    NotEnabled,
    AuthorizationExpired,
    InvalidInput,
    PolicyViolation,
    ServerRejected,
    ServerError,
    NotConfigured,
    Unreachable,
    Timeout,
}

/// The wire spelling is [`Reason::as_str`]'s: one author for the document, the
/// receipt and the CLI's refusal line.
impl Serialize for Reason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Reason {
    /// The snake_case word this reason carries on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Sent => "sent",
            Reason::NotEnabled => "not_enabled",
            Reason::AuthorizationExpired => "authorization_expired",
            Reason::InvalidInput => "invalid_input",
            Reason::PolicyViolation => "policy_violation",
            Reason::ServerRejected => "server_rejected",
            Reason::ServerError => "server_error",
            Reason::NotConfigured => "not_configured",
            Reason::Unreachable => "unreachable",
            Reason::Timeout => "timeout",
        }
    }

    /// One plain sentence for the person or agent reading the outcome: what
    /// happened, whether the report went out, and the next step.
    pub fn message(self) -> &'static str {
        match self {
            Reason::Sent => {
                "Feedback sent: the sink confirmed the report. It can take a few minutes to \
                 appear in the maintainers' dashboard."
            }
            Reason::NotEnabled => {
                "Not sent: agent feedback is not enabled. Only the person can grant it, at a \
                 terminal."
            }
            Reason::AuthorizationExpired => {
                "Not sent: the feedback grant has expired. Only the person can renew it, at a \
                 terminal."
            }
            Reason::InvalidInput => {
                "Not sent: the report was refused locally as invalid input; see violations."
            }
            Reason::PolicyViolation => {
                "Not sent: the report was refused locally by the content policy; see violations."
            }
            Reason::ServerRejected => "Not sent: the sink refused the report.",
            Reason::ServerError => {
                "Not sent: the sink failed. Resending with the same request id is safe."
            }
            Reason::NotConfigured => "Not sent: no feedback destination is configured.",
            Reason::Unreachable => {
                "Not sent: the sink could not be reached. Check the network and resend with \
                 the same request id."
            }
            Reason::Timeout => {
                "Unknown: the sink did not answer in time, so the report may or may not have \
                 arrived. Resending with the same request id is safe."
            }
        }
    }

    /// The coarse outcome this reason reports — the one mapping, so the
    /// pair never drifts apart.
    pub(crate) fn outcome(self) -> Outcome {
        match self {
            Reason::Sent => Outcome::Sent,
            Reason::NotEnabled | Reason::AuthorizationExpired => Outcome::Skipped,
            Reason::InvalidInput | Reason::PolicyViolation | Reason::ServerRejected => {
                Outcome::Rejected
            }
            Reason::ServerError | Reason::NotConfigured | Reason::Unreachable => Outcome::Failed,
            Reason::Timeout => Outcome::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one test-side record of the vocabulary: every reason with its
    /// class and wire word, pinned by value — a consent gap is skipped, a
    /// local refusal or sink verdict is rejected, a sink or transport fault
    /// is failed, a missing answer is unknown. The production matches
    /// (`as_str`, `outcome`, `message`) are exhaustive, so a new variant
    /// fails to compile there before it can miss this table.
    const TABLE: [(Reason, Outcome, &str); 10] = [
        (Reason::Sent, Outcome::Sent, "sent"),
        (Reason::NotEnabled, Outcome::Skipped, "not_enabled"),
        (
            Reason::AuthorizationExpired,
            Outcome::Skipped,
            "authorization_expired",
        ),
        (Reason::InvalidInput, Outcome::Rejected, "invalid_input"),
        (
            Reason::PolicyViolation,
            Outcome::Rejected,
            "policy_violation",
        ),
        (Reason::ServerRejected, Outcome::Rejected, "server_rejected"),
        (Reason::ServerError, Outcome::Failed, "server_error"),
        (Reason::NotConfigured, Outcome::Failed, "not_configured"),
        (Reason::Unreachable, Outcome::Failed, "unreachable"),
        (Reason::Timeout, Outcome::Unknown, "timeout"),
    ];

    /// What a reader of an outcome acts on: every reason has its one
    /// sentence, and only `sent` counts as success (so only `sent` exits 0).
    #[test]
    fn every_reason_says_what_happened_and_only_sent_succeeds() {
        for (reason, outcome, _) in TABLE {
            assert!(
                !reason.message().trim().is_empty(),
                "{reason:?} has no message"
            );
            assert_eq!(outcome.is_success(), reason == Reason::Sent, "{reason:?}");
        }
    }

    #[test]
    fn every_reason_has_its_class_and_wire_word() {
        for (reason, outcome, word) in TABLE {
            assert_eq!(reason.outcome(), outcome, "{reason:?}");
            assert_eq!(reason.as_str(), word, "{reason:?}");
            assert_eq!(serde_json::to_value(reason).unwrap(), word, "{reason:?}");
        }
    }
}
