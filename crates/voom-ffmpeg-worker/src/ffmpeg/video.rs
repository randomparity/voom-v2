use std::ffi::OsString;
use std::path::Path;
use tokio::process::Command;
use voom_core::{
    DeinterlaceMode, VideoDecodeMode, VideoEncoderBackend, nvidia_decoder_for_video_codec,
};
use voom_worker_protocol::{ToolRunPurpose, TranscodeVideoProfile, TranscodeVideoRequest};

use super::args::{
    KEEP_FILTERS, bit_rate_limit_args, container_args, cpu_filter_args, cpu_filters, keeps_filters,
    keyframe_args, video_codec_args,
};
use super::cover_art;
use super::options;
use super::probe::probe_output;
use super::restated;
use super::tag::{SourceTags, VideoOrigin, tag_args};
use super::webvtt::PreparedSubtitles;
use super::{FfmpegConfig, FfmpegError, OutputProbe, VAAPI_HEVC_ENCODER, VideoTranscodeInput};

pub async fn run_ffmpeg_transcode(
    config: &FfmpegConfig,
    request: &TranscodeVideoRequest,
    source: VideoTranscodeInput<'_>,
) -> Result<OutputProbe, FfmpegError> {
    let input = Path::new(&request.input.path);
    let output = Path::new(&request.output.path);
    let profile = &request.profile;
    let container = &request.output.container;
    let codec = &request.output.video_codec;

    cover_art::validate(source.cover_art, container, source.attachment_count)?;
    let prepared = if source.cover_art.is_empty() {
        None
    } else {
        Some(
            cover_art::PreparedCovers::prepare(
                config,
                input,
                Path::new(&request.output.staging_root),
                source.cover_art,
            )
            .await?,
        )
    };
    let subtitles = if source.has_unnamed_subtitles && container == "mkv" {
        let staging = Path::new(&request.output.staging_root);
        Some(PreparedSubtitles::prepare(config, input, staging).await?)
    } else {
        None
    };
    let scope_primary = container == "mp4" && !source.cover_art.is_empty();
    let mut command = Command::new(&config.ffmpeg_path);
    command.arg("-hide_banner").arg("-nostdin").arg("-n");
    append_hardware_input_args(
        &mut command,
        config,
        profile,
        source.codec,
        request.copy_video,
    )?;
    if !request.copy_video && keeps_filters(profile) {
        command.args(KEEP_FILTERS);
    }
    command.arg("-i").arg(input);
    if let Some(subtitles) = &subtitles {
        subtitles.append_inputs(&mut command);
    }
    append_maps(&mut command, subtitles.as_ref());

    let codec_args = codec_args(profile, source, request.copy_video)?;
    check_options(config, request, source, &codec_args).await?;
    append_video_options(&mut command, request, source, &codec_args, scope_primary)?;
    command.args([
        "-c:a",
        "copy",
        "-c:s",
        "copy",
        "-c:t",
        "copy",
        "-map_metadata",
        "0",
    ]);
    command.args(restated::track_args(source.restated_tracks, container)?);
    command.args(conversion_tag_args(request, source.tags, &codec_args));
    if !request.copy_video {
        for tag in source.statistics_tags {
            command.arg("-metadata:s:v:0").arg(format!("{tag}="));
        }
    }
    // FFmpeg marks the first sound and the first subtitle track as default when no track of that type
    // is marked. It leaves the marks alone when any is stated, and `+0` changes none (#1438).
    command.args(["-disposition:0", "+0"]);
    for ordinal in source.forced_subtitle_ordinals {
        command
            .arg(format!("-disposition:s:{ordinal}"))
            .arg("+forced");
    }
    if let Some(subtitles) = &subtitles {
        subtitles.append_options(&mut command);
    }
    append_primary_options(
        &mut command,
        container_args(container, codec)?,
        scope_primary,
    );
    if let Some(prepared) = &prepared {
        prepared.append(
            &mut command,
            source.cover_art,
            container,
            source.attachment_count,
        );
    }
    command.arg(output).kill_on_drop(true);

    options::encode(config, command, profile, ToolRunPurpose::Encode).await?;
    if let Some(subtitles) = subtitles {
        subtitles.close()?;
    }

    let result = probe_output(config, output, container, codec, profile).await?;
    if let Some(prepared) = prepared {
        prepared
            .verify(config, output, source.cover_art, container)
            .await?;
        prepared.close()?;
    }
    Ok(result)
}

/// Tries the encoder options of the job before its long encode.
pub(super) async fn check_options(
    config: &FfmpegConfig,
    request: &TranscodeVideoRequest,
    source: VideoTranscodeInput<'_>,
    codec_args: &[OsString],
) -> Result<(), FfmpegError> {
    let profile = &request.profile;
    if request.copy_video || profile.encoder_options.is_empty() {
        return Ok(());
    }
    let command = settings_check_command(config, profile, source, codec_args)?;
    options::check(config, command, profile).await
}

/// Encodes ten frames of a test picture with the encoder arguments of the job.
fn settings_check_command(
    config: &FfmpegConfig,
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
    codec_args: &[OsString],
) -> Result<Command, FfmpegError> {
    // The test picture is neither decoded by hardware nor scaled nor deinterlaced.
    let profile = TranscodeVideoProfile {
        decode: VideoDecodeMode::default(),
        deinterlace: DeinterlaceMode::Off,
        max_width: None,
        max_height: None,
        ..profile.clone()
    };
    let mut command = Command::new(&config.ffmpeg_path);
    command.args(["-hide_banner", "-nostdin"]);
    append_hardware_input_args(&mut command, config, &profile, source.codec, false)?;
    command.args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25"]);
    command.args(codec_args);
    command.args(video_filter_args(&profile, source, false)?);
    command.args(["-frames:v", "10", "-f", "null", "-"]);
    command.kill_on_drop(true);
    Ok(command)
}

/// Encodes only the video, from `sample` or from the whole input, as the job would encode it.
pub(super) fn sample_command(
    config: &FfmpegConfig,
    request: &TranscodeVideoRequest,
    source: VideoTranscodeInput<'_>,
    sample: &[OsString],
    output: &Path,
) -> Result<Command, FfmpegError> {
    // The decoder does not change the picture, and only software decoders give exactly the frames
    // that the score is calculated from.
    let request = TranscodeVideoRequest {
        profile: TranscodeVideoProfile {
            decode: VideoDecodeMode::default(),
            ..request.profile.clone()
        },
        ..request.clone()
    };
    let mut command = Command::new(&config.ffmpeg_path);
    command.args(["-hide_banner", "-nostdin", "-n"]);
    append_hardware_input_args(&mut command, config, &request.profile, source.codec, false)?;
    if keeps_filters(&request.profile) {
        command.args(KEEP_FILTERS);
    }
    command.args(sample).arg("-i").arg(&request.input.path);
    command.args(["-map", "0:V:0"]);
    let codec_args = codec_args(&request.profile, source, false)?;
    append_video_options(&mut command, &request, source, &codec_args, false)?;
    command.args(["-map_metadata", "-1", "-map_chapters", "-1"]);
    command
        .args(["-f", "matroska"])
        .arg(output)
        .kill_on_drop(true);
    Ok(command)
}

fn conversion_tag_args(
    request: &TranscodeVideoRequest,
    source: &SourceTags,
    codec_args: &[OsString],
) -> Vec<String> {
    let video = if request.copy_video {
        VideoOrigin::Copied
    } else {
        VideoOrigin::Encoded(codec_args)
    };
    tag_args(
        request.tag.as_ref(),
        source,
        &video,
        &request.output.container,
    )
}

fn append_maps(command: &mut Command, subtitles: Option<&PreparedSubtitles>) {
    command.args(["-map", "0:V:0", "-map", "0:a?"]);
    match subtitles {
        Some(subtitles) => subtitles.append_maps(command),
        None => {
            command.args(["-map", "0:s?"]);
        }
    }
    command.args(["-map", "0:t?"]);
}

pub(super) fn codec_args(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
    copy_video: bool,
) -> Result<Vec<OsString>, FfmpegError> {
    let mut args = video_codec_args(profile, copy_video)?;
    if !copy_video {
        let picture = voom_core::capped_video_size(
            (source.width, source.height),
            profile.max_width,
            profile.max_height,
        );
        args.extend(bit_rate_limit_args(
            profile,
            picture,
            source.encoder_frame_rate,
        ));
        args.extend(keyframe_args(profile, source.frame_rate)?);
    }
    Ok(args)
}

fn append_video_options(
    command: &mut Command,
    request: &TranscodeVideoRequest,
    source: VideoTranscodeInput<'_>,
    codec_args: &[OsString],
    scoped: bool,
) -> Result<(), FfmpegError> {
    append_primary_options(command, codec_args.to_vec(), scoped);
    if !request.copy_video {
        command.args(frame_time_args(source.time_base));
        command.args(frame_pass_args(request));
    }
    let filters = video_filter_args(&request.profile, source, request.copy_video)?;
    append_primary_options(command, filters, scoped);
    Ok(())
}

/// Lets the encoder count time in the unit of the source. By default `FFmpeg` uses one tick per
/// frame of the average rate, and drops frames that share a tick when the rate changes (#1268).
fn frame_time_args(time_base: Option<(u64, u64)>) -> Vec<String> {
    /// libaom fails with a unit of a nanosecond. This one still places a frame to 0.1 µs.
    const FINEST_TICKS_PER_SECOND: u64 = 10_000_000;
    let Some((numerator, denominator)) = time_base else {
        return Vec::new();
    };
    let unit = if denominator / numerator > FINEST_TICKS_PER_SECOND {
        format!("1:{FINEST_TICKS_PER_SECOND}")
    } else {
        format!("{numerator}:{denominator}")
    };
    vec!["-enc_time_base:v:0".to_owned(), unit]
}

/// A score pairs the frames of both videos by their position, so none may be dropped or repeated.
fn frame_pass_args(request: &TranscodeVideoRequest) -> &'static [&'static str] {
    if request.keep_every_frame || request.profile.quality_target.is_some() {
        &["-fps_mode:v:0", "passthrough"]
    } else {
        &[]
    }
}

fn append_primary_options(command: &mut Command, args: Vec<OsString>, scoped: bool) {
    for (index, arg) in args.into_iter().enumerate() {
        if scoped && index % 2 == 0 && arg != "-f" {
            let option = arg.to_string_lossy();
            let option = match option.as_ref() {
                "-vf" => "-filter:v:0".to_owned(),
                "-c:v" | "-b:v" | "-profile:v" | "-tag:v" => format!("{option}:0"),
                _ => format!("{option}:v:0"),
            };
            command.arg(option);
        } else {
            command.arg(arg);
        }
    }
}

/// Pre-input arguments that bind the command to a device. A `copy_video` request
/// emits `-c:v copy` and touches no encoder, so it needs no device at all.
fn append_hardware_input_args(
    command: &mut Command,
    config: &FfmpegConfig,
    profile: &TranscodeVideoProfile,
    source_codec: &str,
    copy_video: bool,
) -> Result<(), FfmpegError> {
    if copy_video {
        return Ok(());
    }
    // Dispatch on the encoder's declared backend, never on its name: a name match
    // needs a wildcard the compiler cannot check, and a new hardware encoder falling
    // into it would silently get no device arguments at all.
    let descriptor = voom_core::encoder_descriptor(&profile.encoder).ok_or_else(|| {
        FfmpegError::RequestRejected(format!("unknown video encoder `{}`", profile.encoder))
    })?;
    match descriptor.backend {
        VideoEncoderBackend::Software => Ok(()),
        VideoEncoderBackend::Nvidia => {
            append_nvidia_input_args(command, config, profile, source_codec)
        }
        VideoEncoderBackend::Vaapi => {
            append_vaapi_input_args(command, config, profile, source_codec)
        }
        VideoEncoderBackend::VideoToolbox => {
            append_videotoolbox_input_args(command, config, profile)
        }
    }
}

/// VAAPI pre-input arguments (spec §7).
///
/// The bound render node is named at open time either way — that naming, not the
/// PCI readback, is where VAAPI binding strength comes from (ADR 0052 §1). A
/// software-decoded source only needs the device (`-vaapi_device`); a VAAPI-decoded
/// one additionally pins the decode hardware and demands hardware output frames,
/// which makes `FFmpeg` error rather than silently decode in software (spec §2.2).
/// Unlike `CUVID` there is no per-codec decoder name to select: `-hwaccel vaapi`
/// plus the codec's own decoder is the whole selection (spec §3).
fn append_vaapi_input_args(
    command: &mut Command,
    config: &FfmpegConfig,
    profile: &TranscodeVideoProfile,
    source_codec: &str,
) -> Result<(), FfmpegError> {
    let Some(binding) = config.vaapi() else {
        return Err(FfmpegError::RequestRejected(format!(
            "`{VAAPI_HEVC_ENCODER}` request reached an ffmpeg worker with no bound VAAPI device"
        )));
    };
    if !profile.decode.is_vaapi() {
        command.arg("-vaapi_device").arg(&binding.render_node);
        return Ok(());
    }
    // Through the shared helper, not a raw membership test: it folds the `h265`
    // alias onto `hevc` and compares case-insensitively, which is what the planner
    // and the scheduler already do for the same source codec.
    if voom_core::vaapi_video_decode_codec(source_codec).is_none() {
        return Err(FfmpegError::UnsupportedInput(format!(
            "VAAPI decode does not support source codec `{source_codec}`"
        )));
    }
    command
        .arg("-hwaccel:V:0")
        .arg("vaapi")
        .arg("-hwaccel_device:V:0")
        .arg(&binding.render_node)
        .arg("-hwaccel_output_format:V:0")
        .arg("vaapi");
    Ok(())
}

fn append_nvidia_input_args(
    command: &mut Command,
    config: &FfmpegConfig,
    profile: &TranscodeVideoProfile,
    source_codec: &str,
) -> Result<(), FfmpegError> {
    let Some(accelerator) = config.nvidia() else {
        return Err(FfmpegError::RequestRejected(
            "hevc_nvenc request reached an unbound ffmpeg worker".to_owned(),
        ));
    };
    command.env("CUDA_VISIBLE_DEVICES", &accelerator.device_uuid);
    if profile.decode.is_software() {
        return Ok(());
    }
    let decoder = nvidia_decoder_for_video_codec(source_codec).ok_or_else(|| {
        FfmpegError::UnsupportedInput(format!(
            "NVIDIA decode does not support source codec `{source_codec}`"
        ))
    })?;
    command
        .arg("-hwaccel:V:0")
        .arg("cuda")
        .arg("-hwaccel_device:V:0")
        .arg("0")
        .arg("-c:V:0")
        .arg(decoder);
    Ok(())
}

fn append_videotoolbox_input_args(
    command: &mut Command,
    config: &FfmpegConfig,
    profile: &TranscodeVideoProfile,
) -> Result<(), FfmpegError> {
    if config.videotoolbox().is_none() {
        return Err(FfmpegError::RequestRejected(format!(
            "{} request reached an unbound ffmpeg worker",
            profile.encoder
        )));
    }
    if profile.decode.is_video_toolbox() {
        command
            .arg("-hwaccel:V:0")
            .arg("videotoolbox")
            .arg("-hwaccel_output_format:V:0")
            .arg("videotoolbox_vld");
    }
    Ok(())
}

fn video_filter_args(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
    copy_video: bool,
) -> Result<Vec<OsString>, FfmpegError> {
    if copy_video {
        return Ok(Vec::new());
    }
    let descriptor = voom_core::encoder_descriptor(&profile.encoder).ok_or_else(|| {
        FfmpegError::RequestRejected(format!("unknown video encoder `{}`", profile.encoder))
    })?;
    match descriptor.backend {
        VideoEncoderBackend::Software => Ok(cpu_filter_args(profile, source)),
        VideoEncoderBackend::Nvidia => nvenc_filter_args(profile, source),
        VideoEncoderBackend::Vaapi => vaapi_filter_args(profile, source),
        VideoEncoderBackend::VideoToolbox => videotoolbox_filter_args(profile, source),
    }
}

/// VAAPI frame transfers are explicit in both directions (spec §7).
///
/// A software-decoded source uploads with `format=<surface>,hwupload`. A
/// VAAPI-decoded source is already in hardware frames and takes **no** filter:
/// inserting one would download and re-upload every frame, and restating the
/// surface format the decoder chose is not this layer's call.
fn vaapi_filter_args(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
) -> Result<Vec<OsString>, FfmpegError> {
    let (src_width, src_height) = (source.width, source.height);
    let surface_format = vaapi_surface_format(profile)?;
    if exceeds_dimension_caps(profile, src_width, src_height) {
        return Err(FfmpegError::RequestRejected(format!(
            "profile `{}` caps output at {}x{} but the source is {src_width}x{src_height}, and \
             `{VAAPI_HEVC_ENCODER}` has no verified scale filter in this slice",
            profile.name,
            profile.max_width.unwrap_or(u32::MAX),
            profile.max_height.unwrap_or(u32::MAX),
        )));
    }
    if profile.decode.is_vaapi() {
        return Ok(Vec::new());
    }
    let mut filters: Vec<String> = cpu_filters(profile, source).into_iter().collect();
    filters.push(format!("format={surface_format},hwupload"));
    Ok(vec![
        OsString::from("-vf"),
        OsString::from(filters.join(",")),
    ])
}

/// A VAAPI `pixel_format` names a hardware **surface** format, not the software
/// format the other encoders take. `nv12` and `p010` are the two the `HEVC_VAAPI`
/// descriptor allows and the two spec §2.2 verified end to end. The planner always names one.
fn vaapi_surface_format(profile: &TranscodeVideoProfile) -> Result<&str, FfmpegError> {
    match profile.pixel_format.as_deref() {
        Some("nv12") => Ok("nv12"),
        Some("p010") => Ok("p010"),
        Some(other) => Err(FfmpegError::RequestRejected(format!(
            "unsupported VAAPI surface format `{other}` (nv12 or p010)"
        ))),
        None => Err(missing_pixel_format(profile)),
    }
}

/// Choosing a depth here could silently turn a 10-bit source into 8-bit (ADR 0165).
fn missing_pixel_format(profile: &TranscodeVideoProfile) -> FfmpegError {
    FfmpegError::RequestRejected(format!(
        "`{}` job names no pixel format, which planning always sets; plan the file again",
        profile.encoder
    ))
}

/// NVENC takes system-memory frames and uploads them itself. Frames already in CUDA
/// memory cannot pass through the software scaler `FFmpeg` inserts when a source's colour
/// tags or size change mid-stream (ADR 0162).
fn nvenc_filter_args(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
) -> Result<Vec<OsString>, FfmpegError> {
    let pixel_format = match profile.pixel_format.as_deref() {
        Some("yuv420p") => "nv12",
        Some("yuv420p10le") => "p010le",
        Some(other) => {
            return Err(FfmpegError::RequestRejected(format!(
                "unsupported NVENC pixel format `{other}`"
            )));
        }
        None => return Err(missing_pixel_format(profile)),
    };
    let mut filters = Vec::new();
    if profile.decode.is_nvidia() && !source.unstated_colour.is_empty() {
        // CUVID gives a source without colour information a false label, e.g. `gbr` for MPEG-2.
        let unknown: Vec<String> = source
            .unstated_colour
            .iter()
            .map(|option| format!("{option}=unknown"))
            .collect();
        filters.push(format!("setparams={}", unknown.join(":")));
    }
    filters.extend(cpu_filters(profile, source));
    filters.push(format!("format={pixel_format}"));
    Ok(vec![
        OsString::from("-vf"),
        OsString::from(filters.join(",")),
        // `CUDA_VISIBLE_DEVICES` leaves only the assigned device, at index 0.
        OsString::from("-gpu"),
        OsString::from("0"),
    ])
}

/// True when the source exceeds either dimension cap the profile sets. A missing
/// cap is unbounded, so a single-dimension cap is honored independently — matching
/// `cpu_filter_args` and the planner.
fn exceeds_dimension_caps(
    profile: &TranscodeVideoProfile,
    src_width: u32,
    src_height: u32,
) -> bool {
    src_width > profile.max_width.unwrap_or(u32::MAX)
        || src_height > profile.max_height.unwrap_or(u32::MAX)
}

fn videotoolbox_filter_args(
    profile: &TranscodeVideoProfile,
    source: VideoTranscodeInput<'_>,
) -> Result<Vec<OsString>, FfmpegError> {
    let (src_width, src_height) = (source.width, source.height);
    if profile.decode.is_video_toolbox() {
        let Some((width, height)) = downscale_dimensions(profile, src_width, src_height) else {
            return Ok(Vec::new());
        };
        return Ok(vec![
            OsString::from("-vf"),
            OsString::from(format!("scale_vt=w={width}:h={height}")),
        ]);
    }
    let format = match profile.pixel_format.as_deref() {
        Some("yuv420p") => "nv12",
        Some("yuv420p10le") => "p010le",
        Some(other) => {
            return Err(FfmpegError::RequestRejected(format!(
                "unsupported VideoToolbox pixel format `{other}`"
            )));
        }
        None => return Err(missing_pixel_format(profile)),
    };
    let filter = cpu_filters(profile, source).map_or_else(
        || format!("format={format}"),
        |scale| format!("{scale},format={format}"),
    );
    Ok(vec![OsString::from("-vf"), OsString::from(filter)])
}

fn downscale_dimensions(
    profile: &TranscodeVideoProfile,
    src_width: u32,
    src_height: u32,
) -> Option<(u32, u32)> {
    let cap_width = profile.max_width.unwrap_or(u32::MAX);
    let cap_height = profile.max_height.unwrap_or(u32::MAX);
    if src_width <= cap_width && src_height <= cap_height {
        return None;
    }
    let width_limited = u64::from(cap_width) * u64::from(src_height)
        <= u64::from(cap_height) * u64::from(src_width);
    let (width, height) = if width_limited {
        let height = u64::from(src_height) * u64::from(cap_width) / u64::from(src_width);
        (cap_width, u32::try_from(height).unwrap_or(cap_height))
    } else {
        let width = u64::from(src_width) * u64::from(cap_height) / u64::from(src_height);
        (u32::try_from(width).unwrap_or(cap_width), cap_height)
    };
    Some((even_dimension(width), even_dimension(height)))
}

fn even_dimension(value: u32) -> u32 {
    (value & !1).max(2)
}

#[cfg(test)]
#[path = "video_test.rs"]
mod tests;
