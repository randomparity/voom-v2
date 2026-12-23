//! Facts about the primary video stream that `ffprobe` does not state directly.

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::process::Command;
use voom_worker_protocol::ToolRunPurpose;

use crate::ffprobe::{FfprobeConfig, FfprobeError, recorded_output, run_ffprobe_json};
use crate::normalize::normalize_with_measured_bitrate;

/// The scan has just hashed the file, so its data is usually still in memory. The limit stays
/// well below the time a scan session may wait for its next results.
const PACKET_SCAN_TIMEOUT: Duration = Duration::from_mins(2);

/// Probe a file and return its normalized snapshot. The video bitrate is measured from
/// packet sizes when the file states none that can be used.
pub(crate) async fn probe_snapshot(
    path: &Path,
    config: &FfprobeConfig,
    probed_at: &str,
) -> Result<Value, FfprobeError> {
    let raw = run_ffprobe_json(path, config).await?;
    let measured = match unstated_bitrate_duration(&raw) {
        Some(seconds) => measure_bitrate(path, config, seconds).await,
        None => None,
    };
    normalize_with_measured_bitrate(raw, config.provider_version(), probed_at, measured)
        .map_err(FfprobeError::from)
}

/// The HDR signal of a video stream. `none` is an observation, not a missing fact.
pub(crate) fn hdr_format(stream: &Map<String, Value>) -> &'static str {
    let text = |key: &str| stream.get(key).and_then(Value::as_str).unwrap_or_default();
    let dolby_vision = matches!(text("codec_tag_string"), "dvhe" | "dvh1" | "dvav" | "dva1")
        || stream
            .get("side_data_list")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|entry| {
                entry.get("side_data_type").and_then(Value::as_str)
                    == Some("DOVI configuration record")
            });
    if dolby_vision {
        return "dolby_vision";
    }
    match text("color_transfer") {
        "smpte2084" => "hdr10",
        "arib-std-b67" => "hlg",
        _ => "none",
    }
}

pub(crate) fn is_interlaced(stream: &Map<String, Value>) -> bool {
    matches!(
        stream.get("field_order").and_then(Value::as_str),
        Some("tt" | "bb" | "tb" | "bt")
    )
}

/// The bitrate the file states for one stream: the stream's own value, or its Matroska
/// statistics tag when `trust_tags` allows it.
pub(crate) fn stated_bitrate(stream: &Map<String, Value>, trust_tags: bool) -> Option<u64> {
    stream
        .get("bit_rate")
        .and_then(unsigned)
        .or_else(|| trust_tags.then(|| tagged_bitrate(stream)).flatten())
}

/// An encode by an earlier version kept the statistics tags of its source. Such a tag is
/// recognised only by not fitting the file: the tags count if every media stream states a
/// bitrate and together they do not exceed the bitrate of the whole file.
pub(crate) fn statistics_tags_fit(root: &Map<String, Value>) -> bool {
    let Some(total) = root
        .get("format")
        .and_then(|format| format.get("bit_rate"))
        .and_then(unsigned)
    else {
        return false;
    };
    root.get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|stream| {
            matches!(
                stream.get("codec_type").and_then(Value::as_str),
                Some("video" | "audio" | "subtitle")
            ) && !is_attached_picture(stream)
        })
        .try_fold(0_u64, |sum, stream| {
            sum.checked_add(stated_bitrate(stream, true)?)
        })
        .is_some_and(|sum| sum <= total)
}

pub(crate) fn is_primary_video(stream: &Map<String, Value>) -> bool {
    stream.get("codec_type").and_then(Value::as_str) == Some("video")
        && !is_attached_picture(stream)
}

fn is_attached_picture(stream: &Map<String, Value>) -> bool {
    stream
        .get("disposition")
        .and_then(|disposition| disposition.get("attached_pic"))
        .and_then(unsigned)
        == Some(1)
}

fn tagged_bitrate(stream: &Map<String, Value>) -> Option<u64> {
    stream
        .get("tags")?
        .as_object()?
        .iter()
        .find(|(key, _)| {
            let key = key.to_ascii_uppercase();
            key == "BPS" || key.starts_with("BPS-")
        })
        .and_then(|(_, value)| unsigned(value))
}

fn unsigned(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .filter(|number| *number > 0)
}

/// The duration to measure over, when the first video stream states no usable bitrate.
fn unstated_bitrate_duration(raw: &Value) -> Option<f64> {
    let root = raw.as_object()?;
    let video = root
        .get("streams")?
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .find(|stream| is_primary_video(stream))?;
    if stated_bitrate(video, statistics_tags_fit(root)).is_some() {
        return None;
    }
    root.get("format")?
        .get("duration")?
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
}

/// A failed measurement leaves the bitrate unknown; it does not fail the probe.
#[expect(
    clippy::print_stderr,
    reason = "the worker has no tracing; the node agent keeps its stderr"
)]
async fn measure_bitrate(path: &Path, config: &FfprobeConfig, seconds: f64) -> Option<u64> {
    let mut command = Command::new(config.ffprobe_bin());
    command
        .args(["-v", "error", "-select_streams", "V:0"])
        .args(["-show_entries", "packet=size", "-of", "csv=p=0"])
        .arg(path)
        .kill_on_drop(true);
    let scan = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::MeasureBitrate,
        PACKET_SCAN_TIMEOUT,
    );
    let failure = match scan.await {
        Ok(Ok(output)) if output.status.success() => {
            return bitrate_from_packet_sizes(&String::from_utf8_lossy(&output.stdout), seconds);
        }
        Ok(Ok(output)) => format!("ffprobe ended with {}", output.status),
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!("no result within {} seconds", PACKET_SCAN_TIMEOUT.as_secs()),
    };
    eprintln!("video bitrate not measured: {failure}");
    None
}

/// Lines hold one packet size each, with a trailing comma when the packet has side data.
fn bitrate_from_packet_sizes(lines: &str, seconds: f64) -> Option<u64> {
    let bytes = lines
        .lines()
        .filter_map(|line| line.split(',').next()?.trim().parse::<u64>().ok())
        .try_fold(0_u64, u64::checked_add)?;
    let duration = Duration::try_from_secs_f64(seconds).ok()?;
    let rate = u128::from(bytes)
        .checked_mul(8 * 1_000_000)?
        .checked_div(duration.as_micros())?;
    u64::try_from(rate).ok().filter(|rate| *rate > 0)
}

#[cfg(test)]
#[path = "video_facts_test.rs"]
mod tests;
