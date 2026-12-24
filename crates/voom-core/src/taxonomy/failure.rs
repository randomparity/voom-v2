//! `FailureClass` — single source of truth for retriability decisions
//! across `SqliteLeaseRepo::fail`, `SqliteLeaseRepo::expire_due`, and the
//! `ticket.failed_*` event payloads. Mirrors the architectural spec's
//! Failure taxonomy (Error Handling And Recovery → Failure taxonomy)
//! exactly so the `retry_class` partition cannot drift
//! from the spec without a compile error somewhere downstream.

use crate::error::ErrorCode;
use crate::issue::{IssuePriority, IssueSeverity};

/// Failure categories defined by the architectural spec's Failure
/// taxonomy: ten retriable, eight non-retriable, five operator-required,
/// plus the two supervisor-introduced classes noted below (twenty-five in
/// total). The retriability partition is enforced by
/// `retry_class` below; any new variant requires extending all five
/// methods or the compiler flags the missing arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    // Retriable — a fresh attempt against the same input could
    // plausibly succeed without operator intervention.
    WorkerTimeout,
    // The worker process went away during the step, or a signal ended the
    // tool it ran.
    WorkerCrash,
    NoEligibleWorker,
    ArtifactUnavailable,
    ArtifactChecksumMismatch,
    ExternalSystemUnavailable,
    ExternalSystemRateLimited,
    VerificationFailure,
    BackupFailure,
    CommitFailure,
    // Non-retriable — the input itself is wrong; retrying without a
    // change cannot succeed.
    PolicyParseError,
    PolicyValidationError,
    MissingCapability,
    MalformedWorkerResult,
    UserCancellation,
    // The source media itself is structurally corrupt: the provider
    // tool rejected the input bytes (as opposed to the tool failing
    // transiently). Retrying the same file cannot succeed. Distinct
    // from `MalformedWorkerResult`, which means the worker's *own
    // result* was malformed, not the source. (#248.)
    MalformedMedia,
    // A stored ticket payload the control plane cannot decode, so the
    // ticket can never lease. Retrying the same row cannot succeed. (#956.)
    MalformedTicketPayload,
    // The worker is set up in a way, or was asked for something, that it
    // cannot carry out: no usable tool, a missing hardware assignment, an
    // unsupported request. `MalformedWorkerResult` covers facts that
    // disagree: a result with its request, or a source with what the
    // request recorded about it. (#1189, ADR 0160.)
    WorkerConfigInvalid,
    // Operator-required — execution cannot proceed until an operator
    // takes some action (re-evaluate evidence, resolve a closure,
    // approve a privileged step, etc.).
    StaleIdentityEvidence,
    ClosureResolutionIncomplete,
    BlockedByActiveUseLease,
    ApprovalRequired,
    PriorityPolicyConflict,
    // Sprint 2 Phase 2 — supervisor-introduced classes. A worker that
    // keeps heartbeating but stops emitting progress for the lease's
    // progress_idle_deadline is `ProgressTimeout` (distinct from
    // `WorkerTimeout`, which fires on missed heartbeats).
    ProgressTimeout,
    AmbiguousWorkerSelection,
}

/// Coarse-grained retriability class. Used by the terminal-failure
/// auto-open path (§10.2) to derive issue priority and severity, and
/// by the lease-fail path to decide whether to requeue vs. transition
/// to terminal failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureRetryClass {
    Retriable,
    NonRetriable,
    OperatorRequired,
}

impl FailureClass {
    pub const ALL: &'static [Self] = &[
        Self::WorkerTimeout,
        Self::WorkerCrash,
        Self::NoEligibleWorker,
        Self::ArtifactUnavailable,
        Self::ArtifactChecksumMismatch,
        Self::ExternalSystemUnavailable,
        Self::ExternalSystemRateLimited,
        Self::VerificationFailure,
        Self::BackupFailure,
        Self::CommitFailure,
        Self::PolicyParseError,
        Self::PolicyValidationError,
        Self::MissingCapability,
        Self::MalformedWorkerResult,
        Self::UserCancellation,
        Self::MalformedMedia,
        Self::MalformedTicketPayload,
        Self::WorkerConfigInvalid,
        Self::StaleIdentityEvidence,
        Self::ClosureResolutionIncomplete,
        Self::BlockedByActiveUseLease,
        Self::ApprovalRequired,
        Self::PriorityPolicyConflict,
        Self::ProgressTimeout,
        Self::AmbiguousWorkerSelection,
    ];

    /// Stable snake-case value used by durable records and JSON payloads.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkerTimeout => "worker_timeout",
            Self::WorkerCrash => "worker_crash",
            Self::NoEligibleWorker => "no_eligible_worker",
            Self::ArtifactUnavailable => "artifact_unavailable",
            Self::ArtifactChecksumMismatch => "artifact_checksum_mismatch",
            Self::ExternalSystemUnavailable => "external_system_unavailable",
            Self::ExternalSystemRateLimited => "external_system_rate_limited",
            Self::VerificationFailure => "verification_failure",
            Self::BackupFailure => "backup_failure",
            Self::CommitFailure => "commit_failure",
            Self::PolicyParseError => "policy_parse_error",
            Self::PolicyValidationError => "policy_validation_error",
            Self::MissingCapability => "missing_capability",
            Self::MalformedWorkerResult => "malformed_worker_result",
            Self::UserCancellation => "user_cancellation",
            Self::MalformedMedia => "malformed_media",
            Self::MalformedTicketPayload => "malformed_ticket_payload",
            Self::WorkerConfigInvalid => "worker_config_invalid",
            Self::StaleIdentityEvidence => "stale_identity_evidence",
            Self::ClosureResolutionIncomplete => "closure_resolution_incomplete",
            Self::BlockedByActiveUseLease => "blocked_by_active_use_lease",
            Self::ApprovalRequired => "approval_required",
            Self::PriorityPolicyConflict => "priority_policy_conflict",
            Self::ProgressTimeout => "progress_timeout",
            Self::AmbiguousWorkerSelection => "ambiguous_worker_selection",
        }
    }

    /// Parse the stable snake-case representation.
    #[must_use]
    pub fn from_wire_str(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|candidate| candidate.as_str() == value)
    }

    /// Coarse-grained retry class — the single source of truth for the
    /// retriability partition. All other classifier methods derive from
    /// this match.
    #[must_use]
    pub const fn retry_class(self) -> FailureRetryClass {
        match self {
            Self::WorkerTimeout
            | Self::WorkerCrash
            | Self::NoEligibleWorker
            | Self::ArtifactUnavailable
            | Self::ArtifactChecksumMismatch
            | Self::ExternalSystemUnavailable
            | Self::ExternalSystemRateLimited
            | Self::VerificationFailure
            | Self::BackupFailure
            | Self::CommitFailure
            | Self::ProgressTimeout => FailureRetryClass::Retriable,
            Self::PolicyParseError
            | Self::PolicyValidationError
            | Self::MissingCapability
            | Self::MalformedWorkerResult
            | Self::UserCancellation
            | Self::MalformedMedia
            | Self::MalformedTicketPayload
            | Self::WorkerConfigInvalid => FailureRetryClass::NonRetriable,
            Self::StaleIdentityEvidence
            | Self::ClosureResolutionIncomplete
            | Self::BlockedByActiveUseLease
            | Self::ApprovalRequired
            | Self::PriorityPolicyConflict
            | Self::AmbiguousWorkerSelection => FailureRetryClass::OperatorRequired,
        }
    }

    /// Whether VOOM tries the step again by itself while attempts remain
    /// (ADR 0172). [`Self::retry_class`] only says whether a new attempt could
    /// help at all.
    #[must_use]
    pub const fn is_retried_automatically(self) -> bool {
        matches!(self, Self::WorkerCrash)
    }

    /// Severity to stamp on the `terminal_failure` issue opened by the
    /// auto-open path (§10.2 / S3). `OperatorRequired` and
    /// `NonRetriable` default to `High`; `Retriable` (always reached
    /// only with retries exhausted) defaults to `Medium`.
    #[must_use]
    pub const fn issue_severity(self) -> IssueSeverity {
        match self.retry_class() {
            FailureRetryClass::OperatorRequired | FailureRetryClass::NonRetriable => {
                IssueSeverity::High
            }
            FailureRetryClass::Retriable => IssueSeverity::Medium,
        }
    }

    /// Priority to stamp on the `terminal_failure` issue opened by the
    /// auto-open path (§10.2 / S3). `OperatorRequired` and
    /// `NonRetriable` default to `High`; `Retriable` (retries
    /// exhausted) defaults to `Normal`.
    #[must_use]
    pub const fn issue_priority(self) -> IssuePriority {
        match self.retry_class() {
            FailureRetryClass::OperatorRequired | FailureRetryClass::NonRetriable => {
                IssuePriority::High
            }
            FailureRetryClass::Retriable => IssuePriority::Normal,
        }
    }

    /// Maps to the `ErrorCode` the CLI envelope surfaces on a
    /// `ticket.failed_terminal` path (§12.1). Most variants map 1:1 to a
    /// dedicated `ErrorCode`, so [`Self::from_error_code`] recovers them
    /// exactly. The one intentional exception is [`Self::ProgressTimeout`]:
    /// it has no dedicated `ErrorCode` and aliases [`ErrorCode::WorkerTimeout`]
    /// on the wire, so a `ProgressTimeout` failure round-trips back as
    /// [`Self::WorkerTimeout`] (lossy by design — see
    /// `from_error_code_worker_timeout_returns_worker_timeout_not_progress_timeout`).
    #[must_use]
    pub const fn into_error_code(self) -> ErrorCode {
        match self {
            Self::WorkerTimeout | Self::ProgressTimeout => ErrorCode::WorkerTimeout,
            Self::WorkerCrash => ErrorCode::WorkerCrash,
            Self::NoEligibleWorker => ErrorCode::NoEligibleWorker,
            Self::ArtifactUnavailable => ErrorCode::ArtifactUnavailable,
            Self::ArtifactChecksumMismatch => ErrorCode::ArtifactChecksumMismatch,
            Self::ExternalSystemUnavailable => ErrorCode::ExternalSystemUnavailable,
            Self::ExternalSystemRateLimited => ErrorCode::ExternalSystemRateLimited,
            Self::VerificationFailure => ErrorCode::VerificationFailure,
            Self::BackupFailure => ErrorCode::BackupFailure,
            Self::CommitFailure => ErrorCode::CommitFailure,
            Self::PolicyParseError => ErrorCode::PolicyParseError,
            Self::PolicyValidationError => ErrorCode::PolicyValidationError,
            Self::MissingCapability => ErrorCode::MissingCapability,
            Self::MalformedWorkerResult => ErrorCode::MalformedWorkerResult,
            Self::UserCancellation => ErrorCode::UserCancellation,
            Self::MalformedMedia => ErrorCode::MalformedMedia,
            Self::MalformedTicketPayload => ErrorCode::MalformedTicketPayload,
            Self::WorkerConfigInvalid => ErrorCode::WorkerConfigInvalid,
            // Operator-required classes each carry their own ErrorCode.
            // Names diverge where the FailureClass predates the code:
            // `BlockedByActiveUseLease` maps to `ErrorCode::BlockedByUseLease`.
            Self::StaleIdentityEvidence => ErrorCode::StaleIdentityEvidence,
            Self::ClosureResolutionIncomplete => ErrorCode::ClosureResolutionIncomplete,
            Self::BlockedByActiveUseLease => ErrorCode::BlockedByUseLease,
            Self::ApprovalRequired => ErrorCode::ApprovalRequired,
            Self::PriorityPolicyConflict => ErrorCode::PriorityPolicyConflict,
            Self::AmbiguousWorkerSelection => ErrorCode::AmbiguousWorkerSelection,
        }
    }

    #[must_use]
    pub const fn from_error_code(code: ErrorCode) -> Option<Self> {
        match code {
            ErrorCode::WorkerTimeout => Some(Self::WorkerTimeout),
            ErrorCode::WorkerCrash => Some(Self::WorkerCrash),
            ErrorCode::NoEligibleWorker => Some(Self::NoEligibleWorker),
            ErrorCode::ArtifactUnavailable => Some(Self::ArtifactUnavailable),
            ErrorCode::ArtifactChecksumMismatch => Some(Self::ArtifactChecksumMismatch),
            ErrorCode::ExternalSystemUnavailable => Some(Self::ExternalSystemUnavailable),
            ErrorCode::ExternalSystemRateLimited => Some(Self::ExternalSystemRateLimited),
            ErrorCode::VerificationFailure => Some(Self::VerificationFailure),
            ErrorCode::BackupFailure => Some(Self::BackupFailure),
            ErrorCode::CommitFailure => Some(Self::CommitFailure),
            ErrorCode::PolicyParseError => Some(Self::PolicyParseError),
            ErrorCode::PolicyValidationError => Some(Self::PolicyValidationError),
            ErrorCode::MissingCapability => Some(Self::MissingCapability),
            ErrorCode::MalformedWorkerResult => Some(Self::MalformedWorkerResult),
            ErrorCode::UserCancellation => Some(Self::UserCancellation),
            ErrorCode::MalformedMedia => Some(Self::MalformedMedia),
            ErrorCode::MalformedTicketPayload => Some(Self::MalformedTicketPayload),
            ErrorCode::WorkerConfigInvalid => Some(Self::WorkerConfigInvalid),
            ErrorCode::StaleIdentityEvidence => Some(Self::StaleIdentityEvidence),
            ErrorCode::ClosureResolutionIncomplete => Some(Self::ClosureResolutionIncomplete),
            ErrorCode::BlockedByUseLease => Some(Self::BlockedByActiveUseLease),
            ErrorCode::ApprovalRequired => Some(Self::ApprovalRequired),
            ErrorCode::PriorityPolicyConflict => Some(Self::PriorityPolicyConflict),
            ErrorCode::AmbiguousWorkerSelection => Some(Self::AmbiguousWorkerSelection),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "failure_test.rs"]
mod tests;
