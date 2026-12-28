use serde::{Deserialize, Serialize};

use super::probe_file::ObservedFileFacts;
use super::quality_report::{QualityReport, Score};
use crate::conversion_tag::ConversionTag;

use crate::VideoHardwareAssignment;

pub use voom_core::{
    TRANSCODE_VIDEO_CODEC, TRANSCODE_VIDEO_CODEC_ALIAS_H265, TRANSCODE_VIDEO_CODEC_AV1,
    TRANSCODE_VIDEO_CONTAINER, TRANSCODE_VIDEO_CONTAINER_MP4, TRANSCODE_VIDEO_PROFILE,
    TranscodeVideoProfile, canonical_video_codec, is_supported_transcode_video_codec,
    is_supported_transcode_video_container, normalize_codec_token,
    validate_profile_against_descriptor,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscodeVideoExpectedFacts {
    pub size_bytes: u64,
    pub content_hash: String,
    pub modified_at: Option<String>,
    pub local_file_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscodeVideoInput {
    pub path: String,
    pub expected: TranscodeVideoExpectedFacts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_pixel_format: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscodeVideoOutput {
    pub staging_root: String,
    pub path: String,
    pub container: String,
    pub video_codec: String,
    pub overwrite: bool,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if signature"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Worker request schema for `transcode_video`.
///
/// ffmpeg workers are co-deployed bundled binaries launched by the control
/// plane (ADR-0002 / `VOOM_FFMPEG_WORKER_BIN`), so this schema is lock-stepped
/// with the control-plane build. The required fields and `deny_unknown_fields`
/// are a deliberate fail-loud choice for an in-build contract — NOT a
/// cross-version durable-replay contract. There is no version skew to tolerate:
/// the wire protocol enforces an exact version match (ADR-0016), consistent with
/// this lock-stepped schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscodeVideoRequest {
    pub input: TranscodeVideoInput,
    pub output: TranscodeVideoOutput,
    pub profile: TranscodeVideoProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_assignment: Option<VideoHardwareAssignment>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub copy_video: bool,
    /// Keeps each frame of a video with a changing frame rate, so that it can be scored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub keep_every_frame: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<ConversionTag>,
}

/// Worker result schema for `transcode_video`.
///
/// Like [`TranscodeVideoRequest`], this schema is lock-stepped with the
/// control-plane build (bundled co-deployed worker, ADR-0002). The strict
/// fields are a fail-loud in-build contract, not a durable-replay format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TranscodeVideoResult {
    Transcoded(TranscodedVideo),
    /// The step ended without a new file, and the original stays (ADR 0174).
    OriginalKept(KeptOriginal),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeptOriginal {
    pub provider: String,
    pub provider_version: String,
    pub input_pre: ObservedFileFacts,
    pub input_post: ObservedFileFacts,
    pub kept: OriginalKeptReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_assignment: Option<VideoHardwareAssignment>,
}

/// Why a video step kept the original, with the numbers it decided on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum OriginalKeptReason {
    /// The finished file was larger than the policy allows.
    OverSizeLimit(OverSizeLimit),
    /// The samples showed that a file with the wanted quality would be larger than allowed.
    EstimateOverSizeLimit(EstimateOverSizeLimit),
    /// No setting of the encoder reached the wanted quality.
    TargetOutOfReach(TargetOutOfReach),
    /// The finished file did not have the wanted quality.
    MissedTarget(MissedTarget),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstimateOverSizeLimit {
    pub source_bytes: u64,
    pub estimated_bytes: u64,
    pub max_size_percent: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetOutOfReach {
    pub best_average: Score,
    pub wanted_average: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissedTarget {
    pub average: Score,
    pub wanted_average: u8,
    pub worst_scenes: Score,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted_worst_scenes: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverSizeLimit {
    pub source_bytes: u64,
    pub result_bytes: u64,
    pub max_size_percent: u32,
}

impl std::fmt::Display for OriginalKeptReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OverSizeLimit(OverSizeLimit {
                source_bytes,
                result_bytes,
                max_size_percent,
            }) => write!(
                f,
                "the new file had {result_bytes} bytes and the original {source_bytes}; the limit \
                 is {max_size_percent} %"
            ),
            Self::EstimateOverSizeLimit(EstimateOverSizeLimit {
                source_bytes,
                estimated_bytes,
                max_size_percent,
            }) => write!(
                f,
                "the new file would have had about {estimated_bytes} bytes and the original has \
                 {source_bytes}; the limit is {max_size_percent} %"
            ),
            Self::TargetOutOfReach(TargetOutOfReach {
                best_average,
                wanted_average,
            }) => write!(
                f,
                "no setting reached the wanted average of {wanted_average}; the best was \
                 {best_average}"
            ),
            Self::MissedTarget(MissedTarget {
                average,
                wanted_average,
                worst_scenes,
                wanted_worst_scenes,
            }) => {
                write!(
                    f,
                    "the new file scored {average} of the wanted {wanted_average} on average and \
                     {worst_scenes}"
                )?;
                if let Some(wanted) = wanted_worst_scenes {
                    write!(f, " of the wanted {wanted}")?;
                }
                f.write_str(" in its worst scenes")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscodedVideo {
    pub provider: String,
    pub provider_version: String,
    pub input_pre: ObservedFileFacts,
    pub input_post: ObservedFileFacts,
    pub output: ObservedFileFacts,
    pub output_container: String,
    pub output_video_codec: String,
    pub output_width: u32,
    pub output_height: u32,
    pub output_pixel_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_assignment: Option<VideoHardwareAssignment>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub copied_video: bool,
}

#[cfg(test)]
#[path = "transcode_video_test.rs"]
mod tests;
