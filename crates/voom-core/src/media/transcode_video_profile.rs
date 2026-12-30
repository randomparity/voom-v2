use serde::{Deserialize, Serialize};

use crate::encoder_caps::{
    EncoderDescriptor, PresetDomain, QualityDomain, VideoEncoderBackend, codec_level_tenths,
    encoder_descriptor, video_pixel_format_depth,
};
use crate::encoder_options::{EncoderOptionContext, EncoderOptions};
use crate::encoder_tuning::EncoderTuning;
use crate::quality_target::QualityTarget;

pub const TRANSCODE_VIDEO_CONTAINER: &str = "mkv";
pub const TRANSCODE_VIDEO_CONTAINER_MP4: &str = "mp4";
pub const TRANSCODE_VIDEO_CODEC: &str = "hevc";
pub const TRANSCODE_VIDEO_CODEC_ALIAS_H265: &str = "h265";
pub const TRANSCODE_VIDEO_CODEC_AV1: &str = "av1";
pub const TRANSCODE_VIDEO_CODEC_H264: &str = "h264";
pub const TRANSCODE_VIDEO_PROFILE: &str = "default-hevc";

#[must_use]
pub fn is_supported_transcode_video_container(container: &str) -> bool {
    container == TRANSCODE_VIDEO_CONTAINER || container == TRANSCODE_VIDEO_CONTAINER_MP4
}

#[must_use]
pub fn is_supported_transcode_video_codec(codec: &str) -> bool {
    codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC)
        || codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC_ALIAS_H265)
        || codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC_AV1)
        || codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC_H264)
}

/// Normalizes codec profile/level tokens for comparison. ffprobe reports e.g.
/// `"Main 10"` while a profile uses `"main10"`; collapse case and whitespace so
/// the two compare equal.
#[must_use]
pub fn normalize_codec_token(token: &str) -> String {
    token
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Returns the canonical codec token (`"hevc"` or `"av1"`) for a recognized
/// codec name or alias, or `None` when unrecognized.
#[must_use]
pub fn canonical_video_codec(codec: &str) -> Option<&'static str> {
    if codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC)
        || codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC_ALIAS_H265)
    {
        Some(TRANSCODE_VIDEO_CODEC)
    } else if codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC_AV1) {
        Some(TRANSCODE_VIDEO_CODEC_AV1)
    } else if codec.eq_ignore_ascii_case(TRANSCODE_VIDEO_CODEC_H264) {
        Some(TRANSCODE_VIDEO_CODEC_H264)
    } else {
        None
    }
}

/// Validates a fully-typed profile against its encoder's capability descriptor.
/// Returns a stable, human-readable reason string on the first violation.
///
/// # Errors
/// Returns `Err` when the encoder is unknown, the target codec disagrees with
/// the encoder, or any field falls outside the encoder's vocabulary/range.
pub fn validate_profile_against_descriptor(profile: &TranscodeVideoProfile) -> Result<(), String> {
    let Some(descriptor) = encoder_descriptor(&profile.encoder) else {
        return Err(format!("unknown encoder `{}`", profile.encoder));
    };
    if descriptor.target_codec != profile.target_codec {
        return Err(format!(
            "encoder `{}` produces `{}`, not `{}`",
            profile.encoder, descriptor.target_codec, profile.target_codec
        ));
    }
    if let Some(target) = &profile.quality_target {
        if [profile.crf, profile.cq, profile.qp]
            .iter()
            .any(Option::is_some)
            || profile.bitrate_kbps.is_some()
        {
            return Err("quality_target replaces crf, cq, qp and bitrate_kbps".to_owned());
        }
        target.validate(
            descriptor,
            profile.max_size_percent,
            profile.tune.as_deref(),
            &profile.encoder_options,
        )?;
    } else {
        validate_quality_domain(descriptor, profile)?;
    }
    validate_decode_pairing(descriptor, profile)?;
    validate_deinterlace(profile.deinterlace, profile.decode)?;
    validate_preset(descriptor, profile)?;
    validate_max_size_percent(profile.max_size_percent)?;
    profile.tuning.validate(
        descriptor,
        profile.preset.as_deref(),
        profile.tune.as_deref(),
        profile.codec_level.as_deref(),
    )?;
    let context = EncoderOptionContext {
        preset: profile.preset.as_deref(),
        tune: profile.tune.as_deref(),
        tuning: profile.tuning,
    };
    profile
        .encoder_options
        .validate(&profile.encoder, context)?;
    if let Some(tune) = &profile.tune
        && !descriptor.accepts_tune(tune)
    {
        return Err(format!("tune `{tune}` invalid for `{}`", profile.encoder));
    }
    if let Some(codec_profile) = &profile.codec_profile
        && !descriptor.accepts_codec_profile(codec_profile)
    {
        return Err(format!(
            "codec_profile `{codec_profile}` invalid for `{}`",
            profile.encoder
        ));
    }
    if let Some(level) = &profile.codec_level
        && !descriptor.accepts_codec_level(level)
    {
        return Err(format!(
            "codec_level `{level}` invalid for `{}`",
            profile.encoder
        ));
    }
    if let Some(pixel_format) = &profile.pixel_format {
        if !descriptor.accepts_pixel_format(pixel_format) {
            return Err(format!(
                "pixel_format `{pixel_format}` invalid for `{}`",
                profile.encoder
            ));
        }
        if !descriptor
            .pixel_format_compatible_with_profile(pixel_format, profile.codec_profile.as_deref())
        {
            return Err(format!(
                "pixel_format `{pixel_format}` incompatible with codec_profile `{}`",
                profile.codec_profile.as_deref().unwrap_or("<none>")
            ));
        }
    }
    // Outside the `if let` above, deliberately: the ten-bit direction has to reject
    // an absent `pixel_format` too, because on a surface encoder absent follows
    // the source, and an eight-bit source then fails at execution rather than here.
    if !descriptor.profile_requires_ten_bit_pixel_format(
        profile.codec_profile.as_deref(),
        profile.pixel_format.as_deref(),
    ) {
        return Err(format!(
            "codec_profile `{}` requires a ten-bit pixel_format on `{}`, but the profile names \
             `{}`",
            profile.codec_profile.as_deref().unwrap_or("<none>"),
            profile.encoder,
            profile.pixel_format.as_deref().unwrap_or("<none>")
        ));
    }
    validate_videotoolbox_tuple(profile, descriptor.backend)?;
    Ok(())
}

/// The pixel format an output file conforming to `profile` must carry, or `None` when
/// the profile constrains no pixel format.
///
/// Every comparison of a profile's `pixel_format` against an *observed file* format —
/// planner compliance, the stream-copy decision, worker output-fact verification, and
/// worker copy preconditions — must go through this. A hardware profile's
/// `pixel_format` names the surface its encoder consumes, which the file never records
/// (issue #409 design §2.2), so comparing the two directly reports every conforming
/// hardware encode as non-conforming and never converges.
///
/// # Errors
/// Returns `Err` when the encoder is unknown, or when its `pixel_format` has no
/// recorded output format. Both are impossible for a profile that passed
/// [`validate_profile_against_descriptor`], so either is a loud signal that a surface
/// format was added without recording what it writes.
pub fn expected_output_pixel_format(
    profile: &TranscodeVideoProfile,
) -> Result<Option<&str>, String> {
    let Some(pixel_format) = profile.pixel_format.as_deref() else {
        return Ok(None);
    };
    let descriptor = encoder_descriptor(&profile.encoder)
        .ok_or_else(|| format!("unknown encoder `{}`", profile.encoder))?;
    descriptor
        .output_pixel_format(pixel_format)
        .map(Some)
        .ok_or_else(|| {
            format!(
                "`{}` records no output pixel format for `{pixel_format}`",
                profile.encoder
            )
        })
}

/// Whether a file in the `observed` pixel format carries the `expected` one.
///
/// `ffprobe` spells full-range 8-bit video `yuvj420p` instead of `yuv420p`. The samples have the
/// same layout and depth, and encoders keep the range of the source, so the two are equal here.
#[must_use]
pub fn pixel_format_conforms(expected: &str, observed: &str) -> bool {
    observed
        .replacen("yuvj", "yuv", 1)
        .eq_ignore_ascii_case(expected)
}

/// `profile` with the `pixel_format` an encode of a source in `source_pixel_format` uses.
///
/// An explicit setting is obeyed. Otherwise the output keeps the source's bit depth, except that
/// an 8-bit-only `codec_profile` asks for 8-bit (ADR 0165). It stays unset when a software encoder
/// has no listed format for the source; that encoder then picks one itself.
///
/// # Errors
/// Returns `Err` when a hardware encoder cannot keep the source's format.
pub fn resolve_output_pixel_format(
    profile: &TranscodeVideoProfile,
    source_pixel_format: &str,
) -> Result<TranscodeVideoProfile, String> {
    let mut resolved = profile.clone();
    if profile.pixel_format.is_some() {
        return Ok(resolved);
    }
    let descriptor = encoder_descriptor(&profile.encoder)
        .ok_or_else(|| format!("unknown encoder `{}`", profile.encoder))?;
    let source_depth = match source_pixel_format {
        // The same 8-bit 4:2:0 samples as `yuv420p`, in full range.
        "yuvj420p" => Some(8),
        other => video_pixel_format_depth(other),
    };
    let eight_bit_only = profile
        .codec_profile
        .as_deref()
        .is_some_and(|name| descriptor.eight_bit_only_profiles.contains(&name));
    let output_depth = source_depth.map(|depth| if eight_bit_only { 8 } else { depth });
    let software = descriptor.backend == VideoEncoderBackend::Software;
    let format = descriptor.pixel_formats.iter().find(|format| {
        if software && output_depth == source_depth {
            **format == source_pixel_format
        } else {
            output_depth.is_some() && video_pixel_format_depth(format) == output_depth
        }
    });
    if format.is_none() && !software {
        return Err(format!(
            "`{}` cannot keep source pixel format `{source_pixel_format}`; set pixel_format to \
             convert it, or use a software encoder",
            profile.encoder
        ));
    }
    resolved.pixel_format = format.map(|format| (*format).to_owned());
    Ok(resolved)
}

/// Whether a stream whose level `ffprobe` reports as `observed` meets the profile's
/// `codec_level`. A profile that sets no level accepts any.
#[must_use]
pub fn codec_level_conforms(profile: &TranscodeVideoProfile, observed: &str) -> bool {
    let Some(requested) = profile.codec_level.as_deref() else {
        return true;
    };
    let codec = &profile.target_codec;
    let (Some(requested), Some(observed)) = (
        codec_level_tenths(codec, requested),
        codec_level_tenths(codec, observed),
    ) else {
        return false;
    };
    let exact = encoder_descriptor(&profile.encoder)
        .is_none_or(|descriptor| descriptor.writes_requested_level);
    if exact {
        observed == requested
    } else {
        observed <= requested
    }
}

/// Reads `max_size_percent`; `none` stands for no limit.
///
/// # Errors
/// Returns a descriptive error for a value that is neither `none` nor a percentage in range.
pub fn parse_max_size_percent(value: &str) -> Result<Option<u32>, String> {
    if value == "none" {
        return Ok(None);
    }
    let limit = value
        .parse()
        .map_err(|_| format!("max_size_percent `{value}` must be a whole number or none"))?;
    validate_max_size_percent(Some(limit))?;
    Ok(Some(limit))
}

fn validate_max_size_percent(limit: Option<u32>) -> Result<(), String> {
    match limit {
        Some(limit) if !(1..=1000).contains(&limit) => {
            Err(format!("max_size_percent {limit} must be from 1 to 1000"))
        }
        _ => Ok(()),
    }
}

/// Exactly one quality field is legal per encoder — the one its `QualityDomain` names.
/// The match is exhaustive over `(quality_domain, crf, cq, qp, bitrate_kbps)` with no
/// wildcard arm, so a new domain or a new quality field cannot be added without deciding
/// this rule.
fn validate_quality_domain(
    descriptor: &EncoderDescriptor,
    profile: &TranscodeVideoProfile,
) -> Result<(), String> {
    match (
        descriptor.quality_domain,
        profile.crf,
        profile.cq,
        profile.qp,
        profile.bitrate_kbps,
    ) {
        (QualityDomain::Crf { min, max }, Some(crf), None, None, None)
            if crf >= min && crf <= max =>
        {
            Ok(())
        }
        (QualityDomain::Cq { min, max }, None, Some(cq), None, None) if cq >= min && cq <= max => {
            Ok(())
        }
        (QualityDomain::Qp { min, max }, None, None, Some(qp), None) if qp >= min && qp <= max => {
            Ok(())
        }
        (QualityDomain::BitrateKbps { min, max }, None, None, None, Some(bitrate))
            if bitrate >= min && bitrate <= max =>
        {
            Ok(())
        }
        (QualityDomain::Crf { min, max }, crf, cq, qp, bitrate) => Err(format!(
            "`{}` requires only crf {min}..={max}; got crf={crf:?}, cq={cq:?}, qp={qp:?}, \
             bitrate_kbps={bitrate:?}",
            profile.encoder
        )),
        (QualityDomain::Cq { min, max }, crf, cq, qp, bitrate) => Err(format!(
            "`{}` requires only cq {min}..={max}; got crf={crf:?}, cq={cq:?}, qp={qp:?}, \
             bitrate_kbps={bitrate:?}",
            profile.encoder
        )),
        (QualityDomain::Qp { min, max }, crf, cq, qp, bitrate) => Err(format!(
            "`{}` requires only qp {min}..={max}; got crf={crf:?}, cq={cq:?}, qp={qp:?}, \
             bitrate_kbps={bitrate:?}",
            profile.encoder
        )),
        (QualityDomain::BitrateKbps { min, max }, crf, cq, qp, bitrate) => Err(format!(
            "`{}` requires only bitrate_kbps {min}..={max}; got crf={crf:?}, cq={cq:?}, \
             qp={qp:?}, bitrate_kbps={bitrate:?}",
            profile.encoder
        )),
    }
}

/// A hardware decode backend and the encoder must name the same accelerator: hardware
/// frames produced by one backend cannot enter the other's encoder. Software decode into
/// a hardware encoder stays legal — that is the explicit upload path.
fn validate_decode_pairing(
    descriptor: &EncoderDescriptor,
    profile: &TranscodeVideoProfile,
) -> Result<(), String> {
    if profile.decode.is_nvidia() && descriptor.backend != VideoEncoderBackend::Nvidia {
        return Err(format!(
            "NVIDIA decode requires an NVIDIA encoder, not `{}`",
            profile.encoder
        ));
    }
    if profile.decode.is_vaapi() && descriptor.backend != VideoEncoderBackend::Vaapi {
        return Err(format!(
            "VAAPI decode requires a VAAPI encoder, not `{}`",
            profile.encoder
        ));
    }
    if profile.decode.is_video_toolbox() && descriptor.backend != VideoEncoderBackend::VideoToolbox
    {
        return Err(format!(
            "VideoToolbox decode requires a VideoToolbox encoder, not `{}`",
            profile.encoder
        ));
    }
    Ok(())
}

/// Preset presence is driven by the encoder's `PresetDomain`. `None` means the encoder
/// has no speed knob at all, so a preset would be an operator setting mapping to no
/// `FFmpeg` flag; every other domain still requires one.
fn validate_preset(
    descriptor: &EncoderDescriptor,
    profile: &TranscodeVideoProfile,
) -> Result<(), String> {
    match (descriptor.preset_domain, profile.preset.as_deref()) {
        (PresetDomain::None, None) => Ok(()),
        (PresetDomain::None, Some(preset)) => Err(format!(
            "`{}` accepts no preset; got `{preset}`",
            profile.encoder
        )),
        (PresetDomain::Named(_) | PresetDomain::NumericRange { .. }, None) => {
            Err(format!("`{}` requires a preset", profile.encoder))
        }
        (PresetDomain::Named(_) | PresetDomain::NumericRange { .. }, Some(preset)) => {
            if descriptor.accepts_preset(preset) {
                Ok(())
            } else {
                Err(format!(
                    "preset `{preset}` invalid for `{}`",
                    profile.encoder
                ))
            }
        }
    }
}

fn validate_videotoolbox_tuple(
    profile: &TranscodeVideoProfile,
    backend: VideoEncoderBackend,
) -> Result<(), String> {
    if backend != VideoEncoderBackend::VideoToolbox {
        return Ok(());
    }
    let tuple = (
        profile.encoder.as_str(),
        profile.codec_profile.as_deref(),
        profile.codec_level.as_deref(),
        profile.pixel_format.as_deref(),
    );
    let valid = tuple
        == (
            "h264_videotoolbox",
            Some("high"),
            Some("4.1"),
            Some("yuv420p"),
        )
        || tuple == ("hevc_videotoolbox", Some("main"), None, Some("yuv420p"))
        || tuple
            == (
                "hevc_videotoolbox",
                Some("main10"),
                None,
                Some("yuv420p10le"),
            );
    if valid {
        Ok(())
    } else {
        Err(format!(
            "incomplete or incompatible VideoToolbox output tuple for `{}`",
            profile.encoder
        ))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoftwareVideoDecode {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NvidiaVideoDecode {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaapiVideoDecode {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoToolboxVideoDecode {}

/// Whether interlaced video is made progressive (ADR 0169).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeinterlaceMode {
    #[default]
    Off,
    /// Deinterlace a file that is marked interlaced; leave any other file alone.
    Auto,
    /// Give film that was spread over 29.97 frames per second its own pictures back, at 23.976
    /// frames per second (ADR 0191).
    Film,
}

impl DeinterlaceMode {
    #[must_use]
    pub const fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }

    #[must_use]
    pub const fn is_film(&self) -> bool {
        matches!(self, Self::Film)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Film => "film",
        }
    }

    /// Parses the vocabulary that policies and stored profiles share.
    ///
    /// # Errors
    /// Returns a descriptive error for a value outside the closed vocabulary.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "film" => Ok(Self::Film),
            _ => Err(format!(
                "deinterlace must be `auto`, `film` or `off`, not `{value}`"
            )),
        }
    }
}

/// The deinterlacing filter runs on the CPU. Frames that VAAPI or `VideoToolbox` decoded stay on
/// the GPU, so it cannot see them; NVIDIA decoding returns frames to system memory (ADR 0162).
///
/// # Errors
/// Returns `Err` when `deinterlace` cannot work with `decode`.
pub fn validate_deinterlace(
    deinterlace: DeinterlaceMode,
    decode: VideoDecodeMode,
) -> Result<(), String> {
    if deinterlace.is_off() || decode.is_software() || decode.is_nvidia() {
        return Ok(());
    }
    Err(format!(
        "deinterlace `{}` does not work with decode `{}`; use `decode: software`",
        deinterlace.as_str(),
        decode.as_str()
    ))
}

/// Where video frames are decoded before entering the encoder graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum VideoDecodeMode {
    Software(SoftwareVideoDecode),
    Nvidia(NvidiaVideoDecode),
    Vaapi(VaapiVideoDecode),
    VideoToolbox(VideoToolboxVideoDecode),
}

impl Default for VideoDecodeMode {
    fn default() -> Self {
        Self::Software(SoftwareVideoDecode {})
    }
}

impl VideoDecodeMode {
    #[must_use]
    pub const fn nvidia() -> Self {
        Self::Nvidia(NvidiaVideoDecode {})
    }

    #[must_use]
    pub const fn vaapi() -> Self {
        Self::Vaapi(VaapiVideoDecode {})
    }

    #[must_use]
    pub const fn video_toolbox() -> Self {
        Self::VideoToolbox(VideoToolboxVideoDecode {})
    }

    #[must_use]
    pub const fn is_software(&self) -> bool {
        match self {
            Self::Software(_) => true,
            Self::Nvidia(_) | Self::Vaapi(_) | Self::VideoToolbox(_) => false,
        }
    }

    #[must_use]
    pub const fn is_nvidia(&self) -> bool {
        match self {
            Self::Nvidia(_) => true,
            Self::Software(_) | Self::Vaapi(_) | Self::VideoToolbox(_) => false,
        }
    }

    #[must_use]
    pub const fn is_vaapi(&self) -> bool {
        match self {
            Self::Vaapi(_) => true,
            Self::Software(_) | Self::Nvidia(_) | Self::VideoToolbox(_) => false,
        }
    }

    #[must_use]
    pub const fn is_video_toolbox(&self) -> bool {
        match self {
            Self::VideoToolbox(_) => true,
            Self::Software(_) | Self::Nvidia(_) | Self::Vaapi(_) => false,
        }
    }

    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Software(_) => "software",
            Self::Nvidia(_) => "nvidia",
            Self::Vaapi(_) => "vaapi",
            Self::VideoToolbox(_) => "video_toolbox",
        }
    }

    /// Parses the durable `SQLite` vocabulary.
    ///
    /// # Errors
    /// Returns a descriptive error for a value outside the closed vocabulary.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "software" => Ok(Self::default()),
            "nvidia" => Ok(Self::nvidia()),
            "vaapi" => Ok(Self::vaapi()),
            "video_toolbox" => Ok(Self::video_toolbox()),
            _ => Err(format!("unknown video decode backend `{value}`")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscodeVideoProfile {
    pub name: String,
    pub target_codec: String,
    pub encoder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crf: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cq: Option<u8>,
    /// VAAPI's constant quantization parameter, used with `-rc_mode CQP`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qp: Option<u8>,
    /// `VideoToolbox`'s target bitrate in kilobits per second.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    /// Encoder-specific speed token: named x265 preset, SVT-AV1 `-preset N`, or libaom-av1 `-cpu-used N`.
    /// `None` for an encoder with no speed knob, e.g. `hevc_vaapi`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tune: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    #[serde(default, skip_serializing_if = "VideoDecodeMode::is_software")]
    pub decode: VideoDecodeMode,
    #[serde(default, skip_serializing_if = "DeinterlaceMode::is_off")]
    pub deinterlace: DeinterlaceMode,
    #[serde(default, skip_serializing_if = "EncoderTuning::is_empty")]
    pub tuning: EncoderTuning,
    #[serde(default, skip_serializing_if = "EncoderOptions::is_empty")]
    pub encoder_options: EncoderOptions,
    /// Largest size of the new file in percent of the file it replaces; `None` for no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size_percent: Option<u32>,
    /// A wanted quality in place of `crf`, `cq`, `qp` and `bitrate_kbps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_target: Option<QualityTarget>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub copy_compatible: bool,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if signature"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

impl TranscodeVideoProfile {
    /// This profile with a quality number for its encoder, found for its target.
    #[must_use]
    pub fn with_fixed_quality(&self, quality: u8) -> Self {
        let mut fixed = self.clone();
        match encoder_descriptor(&self.encoder).map(|descriptor| descriptor.quality_domain) {
            Some(QualityDomain::Crf { .. }) => fixed.crf = Some(quality),
            Some(QualityDomain::Cq { .. }) => fixed.cq = Some(quality),
            Some(QualityDomain::Qp { .. }) => fixed.qp = Some(quality),
            // A profile that passed validation has no target with such an encoder.
            Some(QualityDomain::BitrateKbps { .. }) | None => {}
        }
        fixed
    }

    #[must_use]
    pub fn default_hevc() -> Self {
        Self {
            name: TRANSCODE_VIDEO_PROFILE.to_owned(),
            target_codec: TRANSCODE_VIDEO_CODEC.to_owned(),
            encoder: "libx265".to_owned(),
            crf: Some(23),
            cq: None,
            qp: None,
            bitrate_kbps: None,
            preset: Some("medium".to_owned()),
            tune: None,
            codec_profile: None,
            codec_level: None,
            pixel_format: None,
            max_width: None,
            max_height: None,
            decode: VideoDecodeMode::default(),
            deinterlace: DeinterlaceMode::Off,
            tuning: EncoderTuning::default(),
            encoder_options: EncoderOptions::default(),
            max_size_percent: None,
            quality_target: None,
            copy_compatible: false,
        }
    }
}

/// The size of a picture after `max_width` and `max_height`, as the ffmpeg worker scales it.
#[must_use]
pub fn capped_video_size(
    (width, height): (u32, u32),
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> (u32, u32) {
    let capped_width = width.min(max_width.unwrap_or(u32::MAX));
    let capped_height = height.min(max_height.unwrap_or(u32::MAX));
    if (capped_width, capped_height) == (width, height) {
        return (width, height);
    }
    // The scale filter rounds to the nearest pixel, and then down to an even number.
    let scaled = |side: u32, by: u32, of: u32| {
        let of = u64::from(of.max(1));
        let rounded = (u64::from(side) * u64::from(by) + of / 2) / of;
        u32::try_from(rounded).unwrap_or(u32::MAX)
    };
    (
        capped_width.min(scaled(width, capped_height, height)) / 2 * 2,
        capped_height.min(scaled(height, capped_width, width)) / 2 * 2,
    )
}

#[cfg(test)]
#[path = "transcode_video_profile_test.rs"]
mod tests;
