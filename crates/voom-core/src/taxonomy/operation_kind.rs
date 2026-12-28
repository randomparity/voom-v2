//! The fixed operation vocabulary every Sprint 2 worker speaks.
//!
//! Mirrors the architectural-spec list verbatim
//! (`docs/specs/voom-control-plane-design.md` → Policy Compiler).
//! `serde` representation is `snake_case` so the wire JSON matches
//! the spec's vocabulary tokens exactly.

use serde::{Deserialize, Serialize};

/// One variant per architectural-spec fixed-operation. Plugin-defined
/// operations are out of Sprint 2 scope (Sprint 8 plugin SDK).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    ScanLibrary,
    ProbeFile,
    HashFile,
    IdentifyMedia,
    ScoreQuality,
    /// Take pictures of a weak scene out of a converted file and its original (ADR 0189).
    TakePictures,
    SyncExternalSystem,
    BackUpFile,
    /// Remux / containerize.
    Remux,
    TranscodeVideo,
    TranscodeAudio,
    EditTracks,
    ExtractAudio,
    VerifyArtifact,
    /// Compare a finished file with its original (ADR 0183).
    CheckFinishedFile,
    CommitArtifact,
    DeleteArtifact,
}

impl OperationKind {
    pub const ALL: &'static [Self] = &[
        Self::ScanLibrary,
        Self::ProbeFile,
        Self::HashFile,
        Self::IdentifyMedia,
        Self::ScoreQuality,
        Self::TakePictures,
        Self::SyncExternalSystem,
        Self::BackUpFile,
        Self::Remux,
        Self::TranscodeVideo,
        Self::TranscodeAudio,
        Self::EditTracks,
        Self::ExtractAudio,
        Self::VerifyArtifact,
        Self::CheckFinishedFile,
        Self::CommitArtifact,
        Self::DeleteArtifact,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ScanLibrary => "scan_library",
            Self::ProbeFile => "probe_file",
            Self::HashFile => "hash_file",
            Self::IdentifyMedia => "identify_media",
            Self::ScoreQuality => "score_quality",
            Self::TakePictures => "take_pictures",
            Self::SyncExternalSystem => "sync_external_system",
            Self::BackUpFile => "back_up_file",
            Self::Remux => "remux",
            Self::TranscodeVideo => "transcode_video",
            Self::TranscodeAudio => "transcode_audio",
            Self::EditTracks => "edit_tracks",
            Self::ExtractAudio => "extract_audio",
            Self::VerifyArtifact => "verify_artifact",
            Self::CheckFinishedFile => "check_finished_file",
            Self::CommitArtifact => "commit_artifact",
            Self::DeleteArtifact => "delete_artifact",
        }
    }

    /// Whether this operation opens an artifact's bytes.
    ///
    /// A byte-touching operation must declare the storage it intends to access
    /// (ADR 0069). The two excluded operations derive from facts an earlier
    /// operation already recorded, or talk to an external system; none opens an
    /// artifact. `ScanLibrary` is included because it enumerates a root's
    /// contents.
    ///
    /// The match is exhaustive with no wildcard arm, so adding a variant without
    /// classifying it is a compile error rather than a silently unguarded ticket.
    #[must_use]
    pub const fn is_byte_touching(self) -> bool {
        match self {
            Self::ScanLibrary
            | Self::ProbeFile
            | Self::HashFile
            | Self::BackUpFile
            | Self::Remux
            | Self::TranscodeVideo
            | Self::TranscodeAudio
            | Self::EditTracks
            | Self::ExtractAudio
            | Self::VerifyArtifact
            | Self::CheckFinishedFile
            | Self::ScoreQuality
            | Self::TakePictures
            | Self::CommitArtifact
            | Self::DeleteArtifact => true,
            Self::IdentifyMedia | Self::SyncExternalSystem => false,
        }
    }

    /// Whether this operation dispatches through the owner node's agent as a
    /// handle-shaped `MediaDispatch` envelope (ADR 0075) rather than a
    /// control-plane-side worker session.
    /// Exactly the byte-touching operations whose payloads carry the
    /// nested `media_dispatch` envelope and whose leases the node agent
    /// executes; `ScanLibrary` keeps its dedicated scan-session pump and the
    /// remaining byte-touching operations never touch media bytes.
    ///
    /// The match is exhaustive with no wildcard arm, so adding a variant
    /// without classifying it is a compile error rather than a silently
    /// misrouted ticket.
    #[must_use]
    pub const fn is_node_local_media_dispatch(self) -> bool {
        match self {
            Self::ProbeFile
            | Self::BackUpFile
            | Self::Remux
            | Self::TranscodeVideo
            | Self::TranscodeAudio
            | Self::ExtractAudio
            | Self::VerifyArtifact
            | Self::CheckFinishedFile
            | Self::ScoreQuality
            | Self::TakePictures => true,
            Self::ScanLibrary
            | Self::HashFile
            | Self::EditTracks
            | Self::CommitArtifact
            | Self::DeleteArtifact
            | Self::IdentifyMedia
            | Self::SyncExternalSystem => false,
        }
    }

    /// Parse a wire string (the `snake_case` token produced by [`Self::as_str`])
    /// back into a variant, or `None` for an unknown token. Symmetric with
    /// [`Self::as_str`]; callers that need to validate an externally supplied
    /// operation name (CLI arguments, durable safety-policy rows) use this
    /// rather than round-tripping through `serde_json`.
    #[must_use]
    pub fn from_wire(token: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.as_str() == token)
    }
}

#[cfg(test)]
#[path = "operation_kind_test.rs"]
mod tests;
