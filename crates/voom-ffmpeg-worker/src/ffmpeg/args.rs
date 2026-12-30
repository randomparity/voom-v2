use std::ffi::OsString;
use voom_core::{
    DEFAULT_ADAPTIVE_QUANTIZATION_STRENGTH, DeinterlaceMode, EncoderTuning, VideoEncoderBackend,
};
use voom_worker_protocol::TranscodeVideoProfile;

use super::{FfmpegError, VAAPI_HEVC_ENCODER, VideoTranscodeInput, film};

/// Returns the video codec arguments for the given profile.
///
/// When `copy_video` is true, emits `-c:v copy` regardless of encoder. Otherwise
/// it dispatches on the encoder's declared backend, like every other hardware
/// branch in this file, so adding a backend fails to compile here rather than
/// falling into a catch-all. The encoder *name* still discriminates inside the
/// software arm, because three software encoders share one backend and take
/// different flags — but that arm's fallthrough can now only be reached by a
/// software encoder, which needs no device arguments at all.
///
/// # Errors
/// Returns `FfmpegError::RequestRejected` for an encoder with no descriptor,
/// and for a software encoder this function has no flags for. Both are defensive:
/// the handler's contract validation rejects unknown encoders first, and neither
/// may silently pass through.
pub fn video_codec_args(
    profile: &TranscodeVideoProfile,
    copy_video: bool,
) -> Result<Vec<OsString>, FfmpegError> {
    if copy_video {
        return Ok(vec![OsString::from("-c:v"), OsString::from("copy")]);
    }
    let descriptor = voom_core::encoder_descriptor(&profile.encoder).ok_or_else(|| {
        FfmpegError::RequestRejected(format!("unknown video encoder `{}`", profile.encoder))
    })?;
    match descriptor.backend {
        VideoEncoderBackend::Nvidia => video_codec_args_nvenc(profile),
        VideoEncoderBackend::Vaapi => video_codec_args_vaapi(profile),
        VideoEncoderBackend::VideoToolbox => video_codec_args_videotoolbox(profile),
        VideoEncoderBackend::Software => match profile.encoder.as_str() {
            "libx265" => video_codec_args_x265(profile),
            "libsvtav1" => video_codec_args_svtav1(profile),
            "libaom-av1" => video_codec_args_libaom(profile),
            other => Err(FfmpegError::RequestRejected(format!(
                "unknown video encoder `{other}`"
            ))),
        },
    }
}

fn video_codec_args_x265(profile: &TranscodeVideoProfile) -> Result<Vec<OsString>, FfmpegError> {
    let mut args = vec![
        OsString::from("-c:v"),
        OsString::from("libx265"),
        OsString::from("-crf"),
        required_quality(profile.crf, "crf", &profile.encoder)?,
        OsString::from("-preset"),
        required_preset(profile)?,
    ];
    if let Some(tune) = &profile.tune {
        args.push(OsString::from("-tune"));
        args.push(OsString::from(tune));
    }
    if let Some(codec_profile) = &profile.codec_profile {
        args.push(OsString::from("-profile:v"));
        args.push(OsString::from(codec_profile));
    }
    append_rate_and_frame_args(&mut args, &profile.tuning);
    let params = x265_params(profile);
    if !params.is_empty() {
        args.push(OsString::from("-x265-params"));
        args.push(OsString::from(params.join(":")));
    }
    append_pixel_format_arg(&mut args, profile);
    Ok(args)
}

fn video_codec_args_svtav1(profile: &TranscodeVideoProfile) -> Result<Vec<OsString>, FfmpegError> {
    let mut args = vec![
        OsString::from("-c:v"),
        OsString::from("libsvtav1"),
        OsString::from("-crf"),
        required_quality(profile.crf, "crf", &profile.encoder)?,
        OsString::from("-preset"),
        required_preset(profile)?,
    ];
    if let Some(codec_profile) = &profile.codec_profile {
        args.push(OsString::from("-profile:v"));
        args.push(OsString::from(codec_profile));
    }
    // tune and level go via -svtav1-params for libsvtav1
    let mut svt_params: Vec<String> = Vec::new();
    if let Some(tune) = &profile.tune {
        svt_params.push(format!("tune={}", svtav1_tune(tune)?));
    }
    if let Some(level) = &profile.codec_level {
        // SVT-AV1 takes 5.1 as 51 and ignores the dotted form.
        svt_params.push(format!("level={}", level.replace('.', "")));
    }
    svt_params.extend(option_params(profile));
    if !svt_params.is_empty() {
        args.push(OsString::from("-svtav1-params"));
        args.push(OsString::from(svt_params.join(":")));
    }
    append_rate_and_frame_args(&mut args, &profile.tuning);
    append_pixel_format_arg(&mut args, profile);
    Ok(args)
}

/// SVT-AV1 takes a number and ignores the name.
fn svtav1_tune(tune: &str) -> Result<u8, FfmpegError> {
    match tune {
        "vq" => Ok(0),
        "psnr" => Ok(1),
        other => Err(FfmpegError::RequestRejected(format!(
            "unknown tune `{other}` for `libsvtav1`"
        ))),
    }
}

/// `codec_level` is not passed: libaom-av1 ignores it in every form, so the output check applies
/// it as an upper limit instead (ADR 0165).
fn video_codec_args_libaom(profile: &TranscodeVideoProfile) -> Result<Vec<OsString>, FfmpegError> {
    let mut args = vec![
        OsString::from("-c:v"),
        OsString::from("libaom-av1"),
        OsString::from("-crf"),
        required_quality(profile.crf, "crf", &profile.encoder)?,
        OsString::from("-b:v"),
        OsString::from("0"),
        OsString::from("-cpu-used"),
        required_preset(profile)?,
    ];
    if let Some(frames) = profile.tuning.lookahead_frames {
        push_option(&mut args, "-lag-in-frames", &frames);
    }
    if let Some(tune) = &profile.tune {
        args.push(OsString::from("-tune"));
        args.push(OsString::from(tune));
    }
    if let Some(codec_profile) = &profile.codec_profile {
        args.push(OsString::from("-profile:v"));
        args.push(OsString::from(codec_profile));
    }
    if !profile.encoder_options.is_empty() {
        push_option(
            &mut args,
            "-aom-params",
            &option_params(profile).collect::<Vec<_>>().join(":"),
        );
    }
    append_pixel_format_arg(&mut args, profile);
    Ok(args)
}

fn video_codec_args_nvenc(profile: &TranscodeVideoProfile) -> Result<Vec<OsString>, FfmpegError> {
    let mut args = vec![
        OsString::from("-c:v"),
        OsString::from("hevc_nvenc"),
        OsString::from("-rc"),
        OsString::from("vbr"),
        OsString::from("-cq"),
        required_quality(profile.cq, "cq", &profile.encoder)?,
        OsString::from("-b:v"),
        OsString::from("0"),
        OsString::from("-preset"),
        required_preset(profile)?,
    ];
    if let Some(tune) = &profile.tune {
        args.push(OsString::from("-tune"));
        args.push(OsString::from(tune));
    }
    if let Some(codec_profile) = &profile.codec_profile {
        args.push(OsString::from("-profile:v"));
        args.push(OsString::from(codec_profile));
    }
    if let Some(level) = &profile.codec_level {
        args.push(OsString::from("-level"));
        args.push(OsString::from(level));
    }
    append_rate_and_frame_args(&mut args, &profile.tuning);
    if let Some(frames) = profile.tuning.lookahead_frames {
        push_option(&mut args, "-rc-lookahead", &frames);
    }
    if let Some(mode) = profile.tuning.adaptive_quantization {
        push_option(&mut args, "-spatial-aq", &u8::from(mode.is_spatial()));
        push_option(&mut args, "-temporal-aq", &u8::from(mode.is_temporal()));
        if mode.is_spatial() {
            push_option(&mut args, "-aq-strength", &strength(&profile.tuning));
        }
    }
    for (name, value) in profile.encoder_options.iter() {
        push_option(&mut args, &format!("-{name}"), &value);
    }
    Ok(args)
}

/// libx265 ignores `-level`, `-rc-lookahead` and `-aq-strength`, so these go here.
fn x265_params(profile: &TranscodeVideoProfile) -> Vec<String> {
    let mut params = Vec::new();
    if let Some(level) = &profile.codec_level {
        params.push(format!("level-idc={level}"));
    }
    if let Some(frames) = profile.tuning.lookahead_frames {
        params.push(format!("rc-lookahead={frames}"));
    }
    match profile.tuning.adaptive_quantization {
        Some(mode) if mode.is_spatial() => {
            // The default strength of libx265 is 1.0. Some presets and tunes change it, so it is
            // always stated.
            let strength = f64::from(strength(&profile.tuning))
                / f64::from(DEFAULT_ADAPTIVE_QUANTIZATION_STRENGTH);
            params.push("aq-mode=2".to_owned());
            params.push(format!("aq-strength={strength}"));
        }
        Some(_) => params.push("aq-mode=0".to_owned()),
        None => {}
    }
    params.extend(option_params(profile));
    params
}

/// The encoder options (ADR 0171) as `name=value`, for the encoders that take them in one argument.
fn option_params(profile: &TranscodeVideoProfile) -> impl Iterator<Item = String> {
    profile
        .encoder_options
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
}

fn strength(tuning: &EncoderTuning) -> u32 {
    tuning
        .adaptive_quantization_strength
        .unwrap_or(DEFAULT_ADAPTIVE_QUANTIZATION_STRENGTH)
}

/// The options that every supporting encoder reads under the same name.
fn append_rate_and_frame_args(args: &mut Vec<OsString>, tuning: &EncoderTuning) {
    if let Some(frames) = tuning.b_frames {
        push_option(args, "-bf", &frames);
    }
    if let Some(kbps) = tuning.maxrate_kbps {
        push_option(args, "-maxrate", &format!("{kbps}k"));
    }
    if let Some(kbps) = tuning.bufsize_kbps {
        push_option(args, "-bufsize", &format!("{kbps}k"));
    }
}

fn push_option(args: &mut Vec<OsString>, option: &str, value: &impl ToString) {
    args.push(OsString::from(option));
    args.push(OsString::from(value.to_string()));
}

/// The highest bit rate that NVENC may use, for a picture of `width` by `height`. An unknown frame
/// rate counts as an ordinary one.
///
/// Without one, NVENC picks the lowest level that fits the picture and keeps to the bit rate of
/// that level, whatever quality is asked for (ADR 0180). A lossless encode has no limit.
#[must_use]
pub fn bit_rate_limit_args(
    profile: &TranscodeVideoProfile,
    (width, height): (u32, u32),
    frame_rate: Option<(u64, u64)>,
) -> Vec<OsString> {
    /// The largest picture of HEVC level 4, and the most pixels per second of level 5.0. Up to there
    /// NVENC itself allows at most 25 Mbit/s.
    const SMALL: (u64, u128) = (2_228_224, 267_386_880);
    /// The same for the levels 5 and 5.2, and 60 Mbit/s.
    const LARGE: (u64, u128) = (8_912_896, 1_069_547_520);
    let mut args = Vec::new();
    if profile.encoder != "hevc_nvenc"
        || profile.codec_level.is_some()
        || profile.tuning.maxrate_kbps.is_some()
        || profile.tune.as_deref() == Some("lossless")
    {
        return args;
    }
    let pixels = u64::from(width) * u64::from(height);
    let (frames, seconds) = frame_rate.unwrap_or((0, 1));
    let within = |(size, per_second): (u64, u128)| {
        pixels <= size
            && u128::from(pixels) * u128::from(frames) <= per_second * u128::from(seconds)
    };
    let limit = if within(SMALL) {
        "30M"
    } else if within(LARGE) {
        "100M"
    } else {
        "240M"
    };
    push_option(&mut args, "-maxrate", &limit);
    args
}

/// The longest keyframe distance in frames of this source.
///
/// # Errors
/// Returns `FfmpegError::RequestRejected` when the frame rate of the source is unknown.
pub fn keyframe_args(
    profile: &TranscodeVideoProfile,
    frame_rate: Option<(u64, u64)>,
) -> Result<Vec<OsString>, FfmpegError> {
    if profile.tuning.keyframe_seconds.is_none() {
        return Ok(Vec::new());
    }
    let frames = frame_rate
        .and_then(|rate| profile.tuning.keyframe_frames(rate))
        .ok_or_else(|| {
            FfmpegError::RequestRejected(
                "keyframe_seconds needs the frame rate, which the input does not state".to_owned(),
            )
        })?;
    // NVENC stops when the distance is not longer than its B-frames, at most five in a row. Only
    // sources of a few frames per second come this low.
    let frames = if profile.encoder == "hevc_nvenc" {
        frames.max(6)
    } else {
        frames
    };
    let mut args = Vec::new();
    push_option(&mut args, "-g", &frames);
    Ok(args)
}

/// `hevc_vaapi` encoder arguments (spec §7).
///
/// `-rc_mode CQP` is always stated: `auto` is `FFmpeg`'s default, so relying on it
/// would let rate control move with an `FFmpeg` or driver upgrade (ADR 0052 §5).
/// `-profile:v` carries the operator's `codec_profile` **by name** — the option is
/// int-typed but has named constants, so `FFmpeg` resolves `main10` and rejects an
/// unknown name, which is exactly the behavior we want and needs no mapping table
/// here. It is emitted only when set, because the uploaded surface format already
/// selects the profile (spec §2.2) and inventing one would state a choice the
/// operator did not make. There is no `-preset` (the encoder has none), no
/// `-b:v 0` (CQP needs none), and no `-pix_fmt`: a VAAPI pixel format names a
/// hardware surface and is carried by the upload filter.
fn video_codec_args_vaapi(profile: &TranscodeVideoProfile) -> Result<Vec<OsString>, FfmpegError> {
    if let Some(level) = &profile.codec_level {
        return Err(FfmpegError::RequestRejected(format!(
            "encoder `{VAAPI_HEVC_ENCODER}` accepts no codec_level; got `{level}`"
        )));
    }
    let mut args = vec![
        OsString::from("-c:v"),
        OsString::from(VAAPI_HEVC_ENCODER),
        OsString::from("-rc_mode"),
        OsString::from("CQP"),
        OsString::from("-qp"),
        required_quality(profile.qp, "qp", &profile.encoder)?,
    ];
    if let Some(codec_profile) = &profile.codec_profile {
        args.push(OsString::from("-profile:v"));
        args.push(OsString::from(codec_profile));
    }
    Ok(args)
}

fn video_codec_args_videotoolbox(
    profile: &TranscodeVideoProfile,
) -> Result<Vec<OsString>, FfmpegError> {
    let bitrate_kbps = profile.bitrate_kbps.ok_or_else(|| {
        FfmpegError::RequestRejected(format!(
            "encoder `{}` requires `bitrate_kbps`",
            profile.encoder
        ))
    })?;
    let mut args = vec![
        OsString::from("-c:v"),
        OsString::from(&profile.encoder),
        OsString::from("-allow_sw"),
        OsString::from("0"),
        OsString::from("-b:v"),
        OsString::from(format!("{bitrate_kbps}k")),
    ];
    if let Some(codec_profile) = &profile.codec_profile {
        args.push(OsString::from("-profile:v"));
        args.push(OsString::from(codec_profile));
    }
    if let Some(level) = &profile.codec_level {
        args.push(OsString::from("-level"));
        args.push(OsString::from(level));
    }
    Ok(args)
}

/// Every encoder reaching this module has a speed knob, so a missing `preset` is a
/// contract violation to report — never a value to substitute.
fn required_preset(profile: &TranscodeVideoProfile) -> Result<OsString, FfmpegError> {
    let Some(preset) = &profile.preset else {
        return Err(FfmpegError::RequestRejected(format!(
            "encoder `{}` requires `preset`",
            profile.encoder
        )));
    };
    Ok(OsString::from(preset))
}

fn required_quality(
    value: Option<u8>,
    field: &str,
    encoder: &str,
) -> Result<OsString, FfmpegError> {
    let Some(value) = value else {
        return Err(FfmpegError::RequestRejected(format!(
            "encoder `{encoder}` requires `{field}`"
        )));
    };
    Ok(OsString::from(value.to_string()))
}

fn append_pixel_format_arg(args: &mut Vec<OsString>, profile: &TranscodeVideoProfile) {
    if let Some(pixel_format) = &profile.pixel_format {
        args.push(OsString::from("-pix_fmt"));
        args.push(OsString::from(pixel_format));
    }
}

/// Returns container/format arguments for the given container and video codec.
///
/// - `mkv` → `-f matroska`
/// - `mp4` + `h264` → `-f mp4 -tag:v avc1`
/// - `mp4` + `hevc` → `-f mp4 -tag:v hvc1`
/// - `mp4` + `av1` → `-f mp4 -tag:v av01`
///
/// # Errors
/// Returns `FfmpegError::RequestRejected` for an mp4 container with a video
/// codec that has no defined mp4 tag, or for any container other than mkv/mp4.
/// `validate_request_contract` already gates the container to mkv/mp4, so an
/// unsupported container here means an upstream contract was bypassed; we fail
/// loud rather than pass an unvalidated `-f <container>` to ffmpeg.
pub fn container_args(container: &str, codec: &str) -> Result<Vec<OsString>, FfmpegError> {
    match container {
        "mkv" => Ok(vec![OsString::from("-f"), OsString::from("matroska")]),
        "mp4" => {
            let tag = match codec {
                "h264" => "avc1",
                "hevc" => "hvc1",
                "av1" => "av01",
                other => {
                    return Err(FfmpegError::RequestRejected(format!(
                        "unsupported mp4 video codec {other}"
                    )));
                }
            };
            Ok(vec![
                OsString::from("-f"),
                OsString::from("mp4"),
                OsString::from("-tag:v"),
                OsString::from(tag),
            ])
        }
        other => Err(FfmpegError::RequestRejected(format!(
            "unsupported transcode_video output container `{other}` (mkv or mp4)"
        ))),
    }
}

/// Returns the arguments of the filters that run on the CPU.
///
/// Scaling keeps the aspect ratio and only makes the picture smaller, so it is
/// emitted only when the source dimensions exceed the profile's caps. A missing cap is treated as unbounded so a single-dimension cap is
/// honored independently (matching policy validation and the planner, which
/// treat `max_width` and `max_height` as independent). The filter forces even
/// dimensions (required by most codecs).
#[must_use]
pub fn cpu_filter_args(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
) -> Vec<OsString> {
    cpu_filters(profile, source)
        .map(|filter| vec![OsString::from("-vf"), OsString::from(filter)])
        .unwrap_or_default()
}

/// Deinterlaces only frames that are themselves marked interlaced, and keeps the frame rate
/// (ADR 0169).
const DEINTERLACE_FILTER: &str = "bwdif=mode=send_frame:parity=auto:deint=interlaced";

/// Brings each picture to the colour tags of the first one. It leaves the others unchanged, and
/// treats the two fields of an interlaced frame apart.
///
/// `FFmpeg` would take BT.601 for unstated colours, and convert a later part that states BT.709. The
/// new video states no colours either, so its pictures must stay as they are. The pixel format is
/// that of the source, so that it changes only after the other filters.
pub(super) fn same_as_first(source: VideoTranscodeInput<'_>) -> String {
    let unstated = if source.unstated_colour.contains(&"colorspace") {
        "setparams=colorspace=unknown,"
    } else {
        ""
    };
    format!("{unstated}scale=interl=-1,format={}", source.pixel_format)
}

/// Lets the filters stay when the size or the colour tags of the pictures change midway. By default
/// `FFmpeg` sets up new ones: they count frames from zero, a score file starts again, and
/// `bwdif` loses a frame. A score pairs frames by their position (#1299).
pub(super) const KEEP_FILTERS: [&str; 2] = ["-reinit_filter:V:0", "0"];

/// Whether the filters must stay for the whole video. Frames in the memory of a GPU cannot pass
/// through [`same_as_first`].
pub(super) fn keeps_filters(profile: &TranscodeVideoProfile) -> bool {
    let on_gpu = profile.decode.is_vaapi() || profile.decode.is_video_toolbox();
    profile.quality_target.is_some() && !on_gpu
}

/// The deinterlacer would skip every frame of an interlaced source whose codec does not mark them,
/// so they get their field order here.
pub(super) fn deinterlace_filter(source: VideoTranscodeInput<'_>) -> String {
    source.unmarked_field_order.map_or_else(
        || DEINTERLACE_FILTER.to_owned(),
        |order| format!("setfield={order},{DEINTERLACE_FILTER}"),
    )
}

/// Deinterlacing comes before the size limit: scaling down would mix the two fields of a frame.
pub(super) fn cpu_filters(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
) -> Option<String> {
    let deinterlace = match profile.deinterlace {
        DeinterlaceMode::Off => None,
        DeinterlaceMode::Auto => Some(deinterlace_filter(source)),
        DeinterlaceMode::Film => Some(film::filters(source, film::Start::First)),
    };
    let filters: Vec<String> = profile
        .quality_target
        .map(|_| same_as_first(source))
        .into_iter()
        .chain(deinterlace)
        .chain(software_scale_filter(profile, source.width, source.height))
        .collect();
    (!filters.is_empty()).then(|| filters.join(","))
}

fn software_scale_filter(
    profile: &TranscodeVideoProfile,
    src_w: u32,
    src_h: u32,
) -> Option<String> {
    if profile.max_width.is_none() && profile.max_height.is_none() {
        return None;
    }
    let cap_w = profile.max_width.unwrap_or(u32::MAX);
    let cap_h = profile.max_height.unwrap_or(u32::MAX);
    if src_w <= cap_w && src_h <= cap_h {
        return None;
    }
    // Downscale-only, preserve aspect, force even dims.
    // See also: voom-plan/src/planner.rs for the dimension-cap logic.
    Some(format!(
        "scale='min({cap_w},iw)':'min({cap_h},ih)':force_original_aspect_ratio=decrease,\
         scale=trunc(iw/2)*2:trunc(ih/2)*2"
    ))
}

#[cfg(test)]
#[path = "args_test.rs"]
mod tests;
