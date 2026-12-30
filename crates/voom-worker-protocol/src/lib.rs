#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        reason = "tests favor unwrap over plumbing Result<()> through every assertion"
    )
)]
//! Versioned HTTP/JSON worker protocol for VOOM.
//!
//! This crate owns the typed operation payloads, authentication and identity
//! handshakes, HTTP/NDJSON transport, worker startup contract, and accelerator
//! capability descriptors shared across the process boundary. Worker execution
//! and control-plane scheduling remain in their respective crates.

mod audio_facts;
mod bootstrap;
pub mod container_extent;
pub mod conversion_tag;
pub mod encoder_caps;
pub mod file_observation;
pub mod http;
pub mod low_level;
mod operations;
pub mod startup;
pub mod tool_run;
pub mod transport;
pub mod video_acceleration;
mod wire;

pub use audio_facts::{
    AudioSampleFacts, AudioSampleFactsError, LosslessAudioSettings, ResolvedLosslessAudioSettings,
};

pub use bootstrap::{run_worker_main, wait_for_stdin_eof_and_shutdown};
pub use conversion_tag::ConversionTag;
pub use encoder_caps::{EncoderDescriptor, PresetDomain, encoder_descriptor};
pub use http::{
    HttpClient, HttpServer, OperationDispatch, OperationFuture, OperationHandler, RoutePolicy,
    route_policy,
};
pub use operations::audio::{
    AUDIO_PROFILE_DEFAULT, AudioCompatibilitySettings, AudioDispositionFact, AudioExpectedFacts,
    AudioOutputStreamFact, AudioStreamRef, CompatibilityStreamIdentity, EXTRACT_AUDIO_CODEC,
    EXTRACT_AUDIO_CONTAINER, ExtractAudioContractError, ExtractAudioInput, ExtractAudioOutput,
    ExtractAudioOutputDescriptor, ExtractAudioOutputResult, ExtractAudioRequest,
    ExtractAudioResult, ExtractAudioStatus, TRANSCODE_AUDIO_CODEC_AAC, TRANSCODE_AUDIO_CODEC_AC3,
    TRANSCODE_AUDIO_CODEC_ALAC, TRANSCODE_AUDIO_CODEC_EAC3, TRANSCODE_AUDIO_CODEC_FLAC,
    TRANSCODE_AUDIO_CODEC_OPUS, TRANSCODE_AUDIO_CONTAINER, TranscodeAudioInput,
    TranscodeAudioOutput, TranscodeAudioRequest, TranscodeAudioResult, TranscodeAudioSelection,
    TranscodeAudioSettings, TranscodeAudioStatus, audio_target_bitrate_kbps_per_channel,
    is_supported_transcode_audio_codec, validate_extract_audio_request,
    validate_extract_audio_result,
};
pub use operations::backup::{BackUpFileRequest, BackUpFileResult, BackUpFileStatus};
pub use operations::check_finished_file::{
    CheckFinishedFileRequest, CheckFinishedFileResult, FileContent, StreamContent, StreamKind,
};
pub use operations::dispatch::{
    MediaBackUpFileDispatch, MediaCheckFinishedFileDispatch, MediaDispatch,
    MediaExtractAudioDispatch, MediaExtractOutput, MediaPlannedOutput, MediaProbeDispatch,
    MediaRemuxDispatch, MediaScoreQualityDispatch, MediaSourceRef, MediaTakePicturesDispatch,
    MediaTranscodeAudioDispatch, MediaTranscodeVideoDispatch, MediaVerifyArtifactDispatch,
    decode_media_dispatch,
};
pub use operations::hash_file::{HashFileRequest, HashFileResult, HashedSidecar};
pub use operations::original_swap::{
    HeldFileDeletion, LocatedFile, OriginalSwapAction, OriginalSwapReport,
    OriginalSwapReportOutcome, OriginalSwapResult, OriginalSwapTask, OriginalSwapsOpenOutcome,
    OriginalSwapsOpenRequest, StorageSpaceReport, SwappedFile,
};
pub use operations::probe_file::{
    ExpectedFileFacts, MAX_PROBE_SNAPSHOT_BYTES, ObservedFileFacts, ProbeFileRequest,
    ProbeFileResult, ProbeFileStatus, ProbeGuard,
};
pub use operations::publication::{
    CommitGroupCompleteOutcome, CommitGroupIdentity, CommitGroupMemberProof, CommitGroupProof,
    CommitGroupResult, MAX_COMMIT_GROUP_OUTPUTS, OpenCommitGroupMember, OwnerObservedEvidence,
    OwnerObservedOutput, OwnerProbeEvidence, owner_dispatch_idempotency_key,
};
pub use operations::quality_report::{
    QUALITY_FOLDER_PREFIX, QualityEncode, QualityReport, QualitySamples, QualityScores, QualityTry,
    Score,
};
pub use operations::remux::{
    REMUX_CONTAINER_MKV, RemuxExpectedFacts, RemuxInput, RemuxOutput, RemuxRequest, RemuxResult,
    RemuxSelection, RemuxStatus, RemuxStreamRef, RemuxTrackGroup, is_supported_remux_container,
};
pub use operations::scan_library::{
    MAX_PROGRESS_CANDIDATES, MAX_PROGRESS_PAYLOAD_BYTES, ScanCandidate, ScanCandidateFile,
    ScanLibraryRequest, ScanLibraryResult, ScanProgressDecodeError, decode_candidate_progress,
    encode_candidate_progress,
};
pub use operations::score_quality::{
    Better, Hundredths, MeasureDescription, PictureChanges, PictureSize, ScoreQualityRequest,
    ScoreQualityResult, ScorerDescription, ScorerFailure, ScorerResult, WeakScene, check_scores,
};
pub use operations::take_pictures::{
    JpegPicture, MOST_PICTURE_BYTES, TakePicturesRequest, TakePicturesResult,
};
pub use operations::transcode_video::{
    EstimateOverSizeLimit, FilmCheck, KeptOriginal, MissedTarget, OriginalKeptReason,
    OverSizeLimit, TRANSCODE_VIDEO_CODEC, TRANSCODE_VIDEO_CODEC_ALIAS_H265,
    TRANSCODE_VIDEO_CODEC_AV1, TRANSCODE_VIDEO_CONTAINER, TRANSCODE_VIDEO_CONTAINER_MP4,
    TRANSCODE_VIDEO_PROFILE, TargetOutOfReach, TranscodeVideoExpectedFacts, TranscodeVideoInput,
    TranscodeVideoOutput, TranscodeVideoProfile, TranscodeVideoRequest, TranscodeVideoResult,
    TranscodedVideo, canonical_video_codec, is_supported_transcode_video_codec,
    is_supported_transcode_video_container, normalize_codec_token,
    validate_profile_against_descriptor,
};
pub use operations::verify_artifact::{
    VerifyArtifactExpectedFacts, VerifyArtifactRequest, VerifyArtifactResult, VerifyArtifactStatus,
};
pub use startup::{
    DEFAULT_WORKER_BIND, FFPROBE_STARTUP_COORDINATION_SECONDS, FFPROBE_STARTUP_TIMEOUT,
    FFPROBE_VERSION_TIMEOUT, PARALLEL_JOBS_ENV, WORKER_BIND_ENV, WORKER_EPOCH_ENV, WORKER_ID_ENV,
    WORKER_SECRET_ENV, WorkerStartupError, load_worker_bind_addr_from_env,
    load_worker_credentials_from_env, serve_worker_http,
};
pub use tool_run::{
    ActiveToolRun, MAX_TOOL_RUN_LOG_BYTES, MediaTool, NodeToolRun, STARTUP_REPORTS_ENV,
    ToolRunBatch, ToolRunBatchOutcome, ToolRunEnd, ToolRunPurpose, ToolRunRecorder, ToolRunReport,
    ToolRunReports, ToolRunStart, parse_startup_report, startup_recorder, tool_run_frame,
};
pub use transport::{ClientHandle, DispatchStream, NdjsonStream, ServerHandle, ServerRunning};
pub use video_acceleration::{
    LocalWorkerBound, MAX_ACCELERATOR_DESCRIPTOR_COLLECTION_ITEMS,
    MAX_ACCELERATOR_DESCRIPTOR_ENCODED_BYTES, MAX_ACCELERATOR_DESCRIPTOR_STRING_BYTES,
    NvidiaVideoAcceleratorDescriptor, NvidiaVideoHardwareAssignment,
    NvidiaVideoHardwareRequirement, SoftwareVideoHardwareRequirement, VAAPI_PREFLIGHT_BUDGET,
    VAAPI_PREFLIGHT_COORDINATION_SECONDS, VAAPI_READINESS_DEADLINE, VIDEOTOOLBOX_PREFLIGHT_BUDGET,
    VIDEOTOOLBOX_PREFLIGHT_COORDINATION_SECONDS, VIDEOTOOLBOX_PREFLIGHT_MAX_STAGES,
    VIDEOTOOLBOX_PROBE_TIMEOUT, VaapiVideoAcceleratorDescriptor, VaapiVideoHardwareAssignment,
    VaapiVideoHardwareRequirement, VideoAcceleratorDescriptor, VideoHardwareAssignment,
    VideoHardwareRequirement, VideoToolboxDecodeCapability, VideoToolboxDecodeRequirement,
    VideoToolboxVideoAcceleratorDescriptor, VideoToolboxVideoHardwareAssignment,
    VideoToolboxVideoHardwareRequirement, vaapi_hardware_token,
};
pub use voom_core::OperationKind;
pub use wire::credentials::{PresentedCredentials, WorkerCredentials, validate_credentials};
pub use wire::envelope::{
    OperationRequest, OperationResponse, PercentBps, ProgressFrame, ProtocolError,
};
pub use wire::handshake::{HandshakeRequest, HandshakeResponse, negotiate};
pub use wire::identity::{
    WorkerIdentityRequest, WorkerIdentityResponse, generate_identity_challenge, identity_response,
    verify_identity_response,
};
pub use wire::ndjson::{
    MAX_FRAME_BYTES, NdjsonOutcome, NdjsonReader, NdjsonWriter, bounded_error_diagnostic,
};
