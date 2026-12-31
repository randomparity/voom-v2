#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        reason = "tests favor unwrap over plumbing Result<()> through every assertion"
    )
)]
//! Core domain types shared by every voom-* crate.

mod media;
mod runtime;
mod taxonomy;

pub mod clock {
    pub use crate::runtime::clock::{Clock, SystemClock, format_iso8601};
}

pub mod artifact_access_declaration {
    pub use crate::taxonomy::artifact_access_declaration::{
        ArtifactAccessDeclaration, ArtifactAccessEntry, ArtifactAccessRight, ArtifactAccessTarget,
        ExistingArtifactAccess, FileLocationAccess, PlannedArtifactAccess, StorageRootAccess,
    };
}

pub mod owner_access_evidence {
    pub use crate::taxonomy::owner_access_evidence::{
        AccessReferenceReason, AccessReferenceRejection, AccessRejectionEvidence,
        DecisionAccessEvidence, OwnerAccessEvidence, RootEpoch,
    };
}

pub mod artifact_access_mode {
    pub use crate::taxonomy::artifact_access_mode::ArtifactAccessMode;
}

#[cfg(any(test, feature = "test"))]
pub mod clock_test_support {
    pub use crate::runtime::clock_test_support::{FrozenClock, ManualClock};
}

pub mod config {
    pub use crate::runtime::config::{Config, EnvSource, LogFormat, MapEnv, ProcessEnv};
}

pub mod encoder_options {
    pub use crate::media::encoder_options::{EncoderOptionContext, EncoderOptions};
}

pub mod quality_score {
    pub use crate::media::quality_score::{
        Better, BuiltInScorer, Hundredths, MeasureDescription, QualityLimit, QualityVerdict,
        ScorerDescription, check_scorer_name,
    };
}

pub mod quality_target {
    pub use crate::media::quality_target::{
        DEFAULT_TARGET_MAX_SIZE_PERCENT, OnConflict, QualityGoal, QualityMetric, QualityTarget,
    };
}

pub mod encoder_tuning {
    pub use crate::media::encoder_tuning::{
        AdaptiveQuantization, DEFAULT_ADAPTIVE_QUANTIZATION_STRENGTH, EncoderTuning, TuningSupport,
    };
}

pub mod encoder_caps {
    pub use crate::media::encoder_caps::{
        EncoderDescriptor, NVIDIA_VIDEO_DECODERS, PresetDomain, QualityDomain,
        VAAPI_VIDEO_DECODERS, VideoEncoderBackend, codec_level_tenths, encoder_descriptor,
        nvidia_decoder_for_video_codec, pixel_format_bit_depth, vaapi_video_decode_codec,
        video_pixel_format_depth,
    };
}

pub mod error;

pub mod failure {
    pub use crate::taxonomy::failure::{FailureClass, FailureRetryClass};
}

pub mod ids {
    pub use crate::taxonomy::ids::{
        ArtifactCommitIntentId, ArtifactCommitRecordId, ArtifactHandleId, ArtifactLocationId,
        ArtifactVerificationId, AudioExtractDispatchAttemptId, AudioExtractOperationId,
        AudioSynthesisDispatchAttemptId, AudioSynthesisOperationId, BackupId, BundleId, EventId,
        EvidenceId, ExternalPathMappingId, ExternalSystemId, ExternalSystemLinkId, FileAssetId,
        FileLocationId, FileVersionId, InventoryEntryId, IssueId, JobId, LeaseId, LibraryId,
        MediaSnapshotId, MediaVariantId, MediaWorkId, NodeId, NodeIncarnationId, OriginalSwapId,
        PolicyDocumentId, PolicyInputSetId, PolicySyntheticTargetId, PolicyVersionId,
        ScanRequestId, ScanSessionId, StorageRootId, TicketId, UseLeaseId, WorkerId,
    };
}

pub mod issue {
    pub use crate::taxonomy::issue::{IssuePriority, IssueSeverity};
}

pub mod operation_kind {
    pub use crate::taxonomy::operation_kind::OperationKind;
}

pub mod remux {
    pub use crate::media::remux::{
        REMUX_CONTAINER_MKV, RemuxTrackGroup, is_font_attachment_mime_type,
        is_supported_remux_container,
    };
}

pub mod storage {
    pub use crate::taxonomy::storage::{
        ProviderLocator, ProviderRelativeLocator, ScanScope, StorageProviderKind, StorageRootState,
    };
}

#[cfg(any(test, feature = "test"))]
pub mod rng_test_support {
    pub use crate::runtime::rng_test_support::{FrozenRng, SeededRng};
}

pub mod ticket_operation {
    pub use crate::taxonomy::ticket_operation::{
        NormalizedTicketOperation, TicketOperation, WORKFLOW_OPERATION_NAMESPACE,
    };
}

pub mod transcode_video_profile {
    pub use crate::media::transcode_video_profile::{
        DeinterlaceMode, NvidiaVideoDecode, SoftwareVideoDecode, TRANSCODE_VIDEO_CODEC,
        TRANSCODE_VIDEO_CODEC_ALIAS_H265, TRANSCODE_VIDEO_CODEC_AV1, TRANSCODE_VIDEO_CODEC_H264,
        TRANSCODE_VIDEO_CONTAINER, TRANSCODE_VIDEO_CONTAINER_MP4, TRANSCODE_VIDEO_PROFILE,
        TranscodeVideoProfile, VaapiVideoDecode, VideoDecodeMode, VideoToolboxVideoDecode,
        canonical_video_codec, capped_video_size, codec_level_conforms,
        expected_output_pixel_format, is_supported_transcode_video_codec,
        is_supported_transcode_video_container, normalize_codec_token, parse_max_size_percent,
        pixel_format_conforms, resolve_output_pixel_format, validate_deinterlace,
        validate_profile_against_descriptor,
    };
}

pub mod version {
    pub use crate::runtime::version::VersionInfo;
}

pub use artifact_access_declaration::{
    ArtifactAccessDeclaration, ArtifactAccessEntry, ArtifactAccessRight, ArtifactAccessTarget,
    ExistingArtifactAccess, FileLocationAccess, PlannedArtifactAccess, StorageRootAccess,
};
pub use artifact_access_mode::ArtifactAccessMode;
pub use clock::{Clock, SystemClock, format_iso8601};
pub use config::{Config, EnvSource, LogFormat, MapEnv, ProcessEnv};
pub use encoder_caps::{
    EncoderDescriptor, NVIDIA_VIDEO_DECODERS, PresetDomain, QualityDomain, VAAPI_VIDEO_DECODERS,
    VideoEncoderBackend, codec_level_tenths, encoder_descriptor, nvidia_decoder_for_video_codec,
    pixel_format_bit_depth, vaapi_video_decode_codec, video_pixel_format_depth,
};
pub use encoder_options::{EncoderOptionContext, EncoderOptions};
pub use encoder_tuning::{
    AdaptiveQuantization, DEFAULT_ADAPTIVE_QUANTIZATION_STRENGTH, EncoderTuning, TuningSupport,
};
pub use error::{ErrorCode, VoomError};
pub use failure::{FailureClass, FailureRetryClass};
pub use ids::{
    ArtifactHandleId, ArtifactLocationId, AudioExtractDispatchAttemptId, AudioExtractOperationId,
    AudioSynthesisDispatchAttemptId, AudioSynthesisOperationId, BackupId, BundleId, EventId,
    EvidenceId, ExternalPathMappingId, ExternalSystemId, ExternalSystemLinkId, FileAssetId,
    FileLocationId, FileVersionId, InventoryEntryId, IssueId, JobId, LeaseId, LibraryId,
    MediaSnapshotId, MediaVariantId, MediaWorkId, NodeId, NodeIncarnationId, PolicyDocumentId,
    PolicyInputSetId, PolicySyntheticTargetId, PolicyVersionId, ScanRequestId, ScanSessionId,
    StorageRootId, TicketId, UseLeaseId, WorkerId,
};
pub use issue::{IssuePriority, IssueSeverity};
pub use operation_kind::OperationKind;
pub use owner_access_evidence::{
    AccessReferenceReason, AccessReferenceRejection, AccessRejectionEvidence,
    DecisionAccessEvidence, OwnerAccessEvidence, RootEpoch,
};
pub use quality_target::{
    DEFAULT_TARGET_MAX_SIZE_PERCENT, OnConflict, QualityGoal, QualityMetric, QualityTarget,
};
pub use remux::{
    REMUX_CONTAINER_MKV, RemuxTrackGroup, is_font_attachment_mime_type,
    is_supported_remux_container,
};
pub use storage::{
    ProviderLocator, ProviderRelativeLocator, ScanScope, StorageProviderKind, StorageRootState,
};
pub use taxonomy::execution_vocab::{
    NodeIncarnationEndReason, NodeIncarnationStatus, NodeKind, NodeStatus, WorkerKind,
    WorkerReadiness, WorkerStatus,
};
pub use taxonomy::scan::{ScanRequestStatus, ScanSessionStatus, ScanTerminalReason};
pub use taxonomy::scan_evidence::{
    FileKeyFacts, HashSource, InventoryGroup, InventoryMember, MAX_EVIDENCE_BYTES,
    MAX_EVIDENCE_SIDECARS, ScanObservationEvidence, ScanSidecarEvidence,
};
pub use taxonomy::scan_patterns::{ScanPatterns, validate_scan_pattern};
pub use ticket_operation::{
    NormalizedTicketOperation, TicketOperation, WORKFLOW_OPERATION_NAMESPACE,
};
pub use transcode_video_profile::{
    DeinterlaceMode, NvidiaVideoDecode, SoftwareVideoDecode, TRANSCODE_VIDEO_CODEC,
    TRANSCODE_VIDEO_CODEC_ALIAS_H265, TRANSCODE_VIDEO_CODEC_AV1, TRANSCODE_VIDEO_CODEC_H264,
    TRANSCODE_VIDEO_CONTAINER, TRANSCODE_VIDEO_CONTAINER_MP4, TRANSCODE_VIDEO_PROFILE,
    TranscodeVideoProfile, VaapiVideoDecode, VideoDecodeMode, VideoToolboxVideoDecode,
    canonical_video_codec, capped_video_size, codec_level_conforms, expected_output_pixel_format,
    is_supported_transcode_video_codec, is_supported_transcode_video_container,
    normalize_codec_token, parse_max_size_percent, pixel_format_conforms,
    resolve_output_pixel_format, validate_deinterlace, validate_profile_against_descriptor,
};
pub use version::VersionInfo;

/// Protocol version shared by the worker wire and control-plane/node-agent requests.
///
/// Workers are bundled, co-deployed, and version-locked with the
/// control-plane build (ADR-0002), so the contract is an **exact match**:
/// a worker whose offered version is not equal to `PROTOCOL_VERSION` is
/// rejected at the `/v1/handshake` negotiation — and again by the
/// operations-path middleware — with
/// `ProtocolError::UnsupportedProtocolVersion`. There is no supported
/// version range; skew is rejected by design. Bumping this constant is a
/// flag day: every worker, node agent, and the control plane move together
/// because they are the same release. See ADR-0016
/// (`docs/adr/0016-worker-protocol-exact-version-match.md`).
///
/// The control plane also requires this exact version in the
/// `x-voom-protocol-version` header on node-agent requests, and node agents
/// check the header on successful control-plane responses. See ADR-0123
/// (`docs/adr/0123-control-plane-node-agent-protocol-match.md`).
pub const PROTOCOL_VERSION: u32 = 24;
