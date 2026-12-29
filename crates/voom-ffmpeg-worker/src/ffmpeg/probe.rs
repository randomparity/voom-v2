use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;
use voom_worker_protocol::{MediaTool, ToolRunPurpose, TranscodeVideoProfile};

use super::audio_probe::{disposition_bool, statistics_tags};
use super::cover_art;
use super::process::{classify_process_failure, error_lines, recorded_output};
use super::restated;
use super::webvtt::has_unnamed_subtitles;
use super::{FfmpegConfig, FfmpegError, InputProbe, OutputProbe, SourceTags};

pub(super) fn is_primary_video(stream: &Value) -> bool {
    stream.get("codec_type").and_then(Value::as_str) == Some("video")
        && disposition_bool(stream, "attached_pic") != Some(true)
}

fn unstated_colour(video_stream: &Value) -> Vec<&'static str> {
    [
        ("color_space", "colorspace"),
        ("color_primaries", "color_primaries"),
        ("color_transfer", "color_trc"),
    ]
    .into_iter()
    .filter(|(field, _)| {
        matches!(
            video_stream.get(field).and_then(Value::as_str),
            None | Some("unknown")
        )
    })
    .map(|(_, option)| option)
    .collect()
}

/// The field order of an interlaced source whose codec does not mark its frames, as a `setfield`
/// mode. In HEVC, AV1 and VP8/VP9 files usually only the file says that the video is interlaced.
/// Other codecs mark each frame, and their unmarked frames are progressive.
fn unmarked_field_order(video_stream: &Value) -> Option<&'static str> {
    let codec = video_stream.get("codec_name").and_then(Value::as_str)?;
    if !matches!(codec, "hevc" | "av1" | "vp8" | "vp9") {
        return None;
    }
    // The first letter is the field that is shown first. FFmpeg's header says so only for `tt` and
    // `bb`, but real `tb` files measured as top field first.
    match video_stream.get("field_order").and_then(Value::as_str)? {
        "tt" | "tb" => Some("tff"),
        "bb" | "bt" => Some("bff"),
        _ => None,
    }
}

/// A field that `FFprobe` writes as a fraction. An unknown value is `0/0`.
fn fraction(video_stream: &Value, field: &str) -> Option<(u64, u64)> {
    let (numerator, denominator) = video_stream
        .get(field)
        .and_then(Value::as_str)?
        .split_once('/')?;
    let value = (numerator.parse().ok()?, denominator.parse().ok()?);
    (value.0 > 0 && value.1 > 0).then_some(value)
}

/// The choice of `av_guess_frame_rate` in `FFmpeg`: the lowest rate that fits all frame times, unless
/// that is much higher than the average.
fn encoder_frame_rate(video_stream: &Value) -> Option<(u64, u64)> {
    let average = fraction(video_stream, "avg_frame_rate");
    let exact = fraction(video_stream, "r_frame_rate");
    match (average, exact) {
        (Some(average), Some(exact)) if average.0 < 70 * average.1 && exact.0 > 210 * exact.1 => {
            Some(average)
        }
        _ => exact.or(average),
    }
}

/// How long the whole file lasts.
pub(super) fn file_duration_ms(probe: &Value) -> Option<u64> {
    milliseconds(seconds(probe.pointer("/format/duration"))?)
}

fn seconds(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_str)?.parse().ok()
}

fn milliseconds(seconds: f64) -> Option<u64> {
    let milliseconds = Duration::try_from_secs_f64(seconds).ok()?.as_millis();
    u64::try_from(milliseconds).ok().filter(|ms| *ms > 0)
}

/// How long the video lasts. Other tracks can be longer.
fn video_duration_ms(probe: &Value, video_stream: &Value) -> Option<u64> {
    // Matroska states it in a tag, as hours, minutes and seconds.
    let tagged = || {
        let tag = video_stream.pointer("/tags/DURATION")?.as_str()?;
        tag.split(':').try_fold(0.0, |sum, part| {
            Some(sum * 60.0 + part.parse::<f64>().ok()?)
        })
    };
    let whole_file = seconds(probe.pointer("/format/duration"));
    let video = seconds(video_stream.get("duration")).or_else(tagged);
    let shortest = match (video, whole_file) {
        (Some(video), Some(whole)) => video.min(whole),
        (video, whole) => video.or(whole)?,
    };
    milliseconds(shortest)
}

/// The size of every track but the video.
pub(super) async fn other_bytes(
    config: &FfmpegConfig,
    path: &Path,
    input: &InputProbe,
    source_bytes: u64,
) -> Result<u64, FfmpegError> {
    let mut command = Command::new(&config.ffprobe_path);
    command
        .args(["-v", "error", "-show_entries", "packet=stream_index,size"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .kill_on_drop(true);
    let output = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::MeasureBitrate,
        MediaTool::Ffprobe,
        FfmpegError::FfprobeFailed,
    )
    .await?;
    if !output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffprobe,
            &output,
            FfmpegError::FfprobeFailed,
        ));
    }
    let (video, other) = packet_bytes(
        &String::from_utf8_lossy(&output.stdout),
        input.video_stream_index,
    )
    .ok_or_else(|| FfmpegError::FfprobeFailed("ffprobe gave no packet sizes".to_owned()))?;
    // Attachments have no packets. Only Matroska has them, and it adds little to its tracks.
    Ok(if input.attachment_count > 0 {
        source_bytes.saturating_sub(video)
    } else {
        other
    })
}

/// Adds up the packets of the video, and those of all other tracks.
fn packet_bytes(packets: &str, video_stream_index: u64) -> Option<(u64, u64)> {
    packets
        .lines()
        .filter(|line| !line.is_empty())
        .try_fold((0, 0), |(video, other), line| {
            let mut fields = line.split(',');
            let index = fields.next()?.parse::<u64>().ok()?;
            let size = fields.next()?.parse::<u64>().ok()?;
            Some(if index == video_stream_index {
                (video + size, other)
            } else {
                (video, other + size)
            })
        })
}

/// Probes the input file and returns key video stream facts needed for
/// downscale and copy-video revalidation.
pub async fn probe_input(config: &FfmpegConfig, path: &Path) -> Result<InputProbe, FfmpegError> {
    let json = probe_json(config, path).await?;
    let video_stream = json
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| streams.iter().find(|stream| is_primary_video(stream)))
        .ok_or_else(|| FfmpegError::FfprobeFailed("no video stream in input".to_owned()))?;

    let width = video_stream
        .get("width")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let height = video_stream
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let codec = video_stream
        .get("codec_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let pixel_format = video_stream
        .get("pix_fmt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let codec_profile = video_stream
        .get("profile")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let codec_level = video_stream
        .get("level")
        .and_then(Value::as_u64)
        .map(|level| level.to_string());

    let video_stream_count = json
        .get("streams")
        .and_then(Value::as_array)
        .map(|streams| {
            streams
                .iter()
                .filter(|stream| is_primary_video(stream))
                .count()
        })
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let forced_subtitle_ordinals = json
        .get("streams")
        .and_then(Value::as_array)
        .map(|streams| {
            streams
                .iter()
                .filter(|stream| {
                    stream.get("codec_type").and_then(Value::as_str) == Some("subtitle")
                })
                .enumerate()
                .filter_map(|(ordinal, stream)| {
                    (disposition_bool(stream, "forced") == Some(true)).then_some(ordinal)
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(InputProbe {
        video_stream_index: video_stream["index"].as_u64().unwrap_or(0),
        width,
        height,
        codec,
        pixel_format,
        codec_profile,
        codec_level,
        video_stream_count,
        cover_art: cover_art::from_probe(&json)?,
        statistics_tags: statistics_tags(video_stream),
        unstated_colour: unstated_colour(video_stream),
        unmarked_field_order: unmarked_field_order(video_stream),
        frame_rate: fraction(video_stream, "avg_frame_rate"),
        encoder_frame_rate: encoder_frame_rate(video_stream),
        time_base: fraction(video_stream, "time_base"),
        is_hdr: matches!(
            video_stream.get("color_transfer").and_then(Value::as_str),
            Some("smpte2084" | "arib-std-b67")
        ),
        duration_ms: video_duration_ms(&json, video_stream),
        tags: SourceTags::from_probe(&json),
        attachment_count: cover_art::attachment_count(&json),
        forced_subtitle_ordinals,
        has_unnamed_subtitles: has_unnamed_subtitles(&json),
        restated_tracks: restated::tracks(&json),
    })
}

/// The pixel format `ffprobe` must report for an output conforming to `profile`.
///
/// Delegates to the encoder descriptor, which is where the measured surface-to-file
/// pairings live. The mapping is deliberately not duplicated here: the control plane
/// verifies the same fact about the same result, and two tables would let the worker and
/// the control plane disagree about whether an encode conformed.
fn expected_output_pixel_format(
    profile: &TranscodeVideoProfile,
) -> Result<Option<&str>, FfmpegError> {
    voom_core::expected_output_pixel_format(profile).map_err(FfmpegError::OutputFactsMismatch)
}

pub(super) async fn probe_output(
    config: &FfmpegConfig,
    path: &Path,
    expected_container: &str,
    expected_codec: &str,
    profile: &TranscodeVideoProfile,
) -> Result<OutputProbe, FfmpegError> {
    let json = probe_json(config, path).await?;
    let container = json
        .pointer("/format/format_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let video_stream = json
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| streams.iter().find(|stream| is_primary_video(stream)));

    let actual_codec = video_stream
        .and_then(|s| s.get("codec_name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let width = video_stream
        .and_then(|s| s.get("width"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let height = video_stream
        .and_then(|s| s.get("height"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let pixel_format = video_stream
        .and_then(|s| s.get("pix_fmt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let probe_container = match expected_container {
        "mkv" => "matroska",
        "mp4" => "mp4",
        other => other,
    };
    if !container.split(',').any(|name| name == probe_container) {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "expected {expected_container} output, got container={container}"
        )));
    }
    // Map ffprobe codec names to canonical forms for comparison
    let canonical_actual = canonical_output_codec(actual_codec);
    if canonical_actual != expected_codec {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "expected {expected_codec} codec, got {actual_codec}"
        )));
    }
    // Validate dimension caps when set
    if let Some(max_w) = profile.max_width
        && width > max_w
    {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "output width {width} exceeds cap {max_w}"
        )));
    }
    if let Some(max_h) = profile.max_height
        && height > max_h
    {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "output height {height} exceeds cap {max_h}"
        )));
    }
    if !profile.deinterlace.is_off() {
        check_progressive(video_stream)?;
    }
    // Validate pixel format when constrained. An unknown (empty) output
    // pixel_format under a constraint is non-conforming — fail fast, matching
    // validate_copy_video_preconditions.
    if let Some(expected_pf) = expected_output_pixel_format(profile)? {
        if pixel_format.is_empty() {
            return Err(FfmpegError::OutputFactsMismatch(format!(
                "expected pixel_format {expected_pf}, but output pixel_format is unknown"
            )));
        }
        if !voom_core::pixel_format_conforms(expected_pf, &pixel_format) {
            return Err(FfmpegError::OutputFactsMismatch(format!(
                "expected pixel_format {expected_pf}, got {pixel_format}"
            )));
        }
    }

    let level = video_stream
        .and_then(|s| s.get("level"))
        .and_then(Value::as_u64);
    let level = level.map_or_else(|| "unknown".to_owned(), |level| level.to_string());
    if !voom_core::codec_level_conforms(profile, &level) {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "expected codec_level {}, but ffprobe reports level {level}",
            profile.codec_level.as_deref().unwrap_or("unset")
        )));
    }

    Ok(OutputProbe {
        container: expected_container.to_owned(),
        video_codec: expected_codec.to_owned(),
        width,
        height,
        pixel_format,
    })
}

/// `ffprobe` names a field order only for interlaced video. This catches a filter that did not
/// run, not a poor result.
fn check_progressive(video_stream: Option<&Value>) -> Result<(), FfmpegError> {
    let field_order = video_stream
        .and_then(|stream| stream.get("field_order"))
        .and_then(Value::as_str);
    match field_order {
        Some(order @ ("tt" | "bb" | "tb" | "bt")) => Err(FfmpegError::OutputFactsMismatch(
            format!("expected deinterlaced output, but it is still marked interlaced ({order})"),
        )),
        _ => Ok(()),
    }
}

/// Maps ffprobe codec names to canonical voom-worker-protocol forms.
fn canonical_output_codec(codec: &str) -> &str {
    match codec {
        "hevc" | "h265" => "hevc",
        "av1" => "av1",
        other => other,
    }
}

pub(super) async fn probe_json(config: &FfmpegConfig, path: &Path) -> Result<Value, FfmpegError> {
    probe_json_with(config, path, &["-show_streams"], ToolRunPurpose::Probe).await
}

/// Runs `ffprobe` with `sections` in addition to the container facts.
pub(super) async fn probe_json_with(
    config: &FfmpegConfig,
    path: &Path,
    sections: &[&str],
    purpose: ToolRunPurpose,
) -> Result<Value, FfmpegError> {
    let mut command = Command::new(&config.ffprobe_path);
    command
        .arg("-v")
        .arg("error")
        .arg("-print_format")
        .arg("json")
        .arg("-show_format")
        .args(sections)
        .arg(path)
        .kill_on_drop(true);
    let output = recorded_output(
        config,
        &mut command,
        purpose,
        MediaTool::Ffprobe,
        FfmpegError::FfprobeFailed,
    )
    .await?;
    if !output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffprobe,
            &output,
            FfmpegError::FfprobeFailed,
        ));
    }
    let messages = String::from_utf8_lossy(&output.stderr);
    let version = config.ffprobe_version.as_deref();
    let failed = if sections.contains(&"-show_packets") {
        !error_lines(config, &messages, version, path)
            .await
            .is_empty()
    } else {
        !messages.is_empty()
    };
    if failed {
        return Err(FfmpegError::FfprobeFailed(
            "ffprobe reported errors; check media integrity and configured ffprobe".to_owned(),
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|err| FfmpegError::FfprobeFailed(format!("invalid ffprobe JSON: {err}")))
}

#[cfg(test)]
#[path = "probe_test.rs"]
mod tests;
