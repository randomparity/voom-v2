use serde_json::Value;
use std::path::Path;
use voom_worker_protocol::{AudioDispositionFact, AudioOutputStreamFact, AudioStreamRef};

use super::audio_args::audio_probe_container;
use super::probe::probe_json;
use super::restated;
use super::{AudioOutputProbe, FfmpegConfig, FfmpegError, SourceAudioFact};

#[cfg(test)]
pub(super) async fn probe_audio_streams(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<Vec<SourceAudioFact>, FfmpegError> {
    let json = probe_json(config, path).await?;
    audio_facts_from_probe(&json)
}

pub(super) fn audio_facts_from_probe(json: &Value) -> Result<Vec<SourceAudioFact>, FfmpegError> {
    audio_stream_values(json)
        .enumerate()
        .filter_map(|(audio_ordinal, stream)| {
            let provider_stream_index = u32::try_from(stream.get("index")?.as_u64()?).ok()?;
            Some(
                voom_worker_protocol::AudioSampleFacts::from_ffprobe(stream)
                    .map_err(|error| FfmpegError::OutputFactsMismatch(error.to_string()))
                    .map(|facts| SourceAudioFact {
                        sample_rate: facts.sample_rate,
                        sample_format: facts.sample_format,
                        bits_per_sample: facts.bits_per_sample,
                        snapshot_stream_id: stream_tag(stream, "voom_compatibility_stream_id"),
                        provider_stream_index,
                        audio_ordinal,
                        codec: stream
                            .get("codec_name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        language: stream_tag(stream, "language"),
                        title: restated::title(stream),
                        default: disposition_bool(stream, "default"),
                        disposition: Some(AudioDispositionFact {
                            default: disposition_bool(stream, "default"),
                            forced: disposition_bool(stream, "forced"),
                            commentary: disposition_bool(stream, "comment"),
                        }),
                        channels: stream.get("channels").and_then(Value::as_u64),
                        channel_layout: stream
                            .get("channel_layout")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        statistics_tags: statistics_tags(stream),
                    }),
            )
        })
        .collect()
}

/// Names of the Matroska statistics tags of a stream, with or without a language suffix.
/// They describe the encoded data, so a new encode must not inherit them. The muxer
/// rewrites a plain `DURATION` itself.
pub(super) fn statistics_tags(stream: &Value) -> Vec<String> {
    stream
        .get("tags")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|tags| tags.keys())
        .filter(|key| {
            let upper = key.to_ascii_uppercase();
            let (name, suffix) = upper
                .split_once('-')
                .map_or((upper.as_str(), None), |(name, suffix)| {
                    (name, Some(suffix))
                });
            matches!(
                name,
                "BPS"
                    | "NUMBER_OF_FRAMES"
                    | "NUMBER_OF_BYTES"
                    | "_STATISTICS_WRITING_APP"
                    | "_STATISTICS_WRITING_DATE_UTC"
                    | "_STATISTICS_TAGS"
            ) || (name == "DURATION" && suffix.is_some())
        })
        .cloned()
        .collect()
}

pub(super) async fn probe_audio_output(
    config: &FfmpegConfig,
    path: &Path,
    expected_container: &str,
    selected_refs: &[AudioStreamRef],
    expected_codec: Option<&str>,
) -> Result<AudioOutputProbe, FfmpegError> {
    let json = probe_json(config, path).await?;
    let container = json
        .pointer("/format/format_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !container
        .split(',')
        .any(|name| name == audio_probe_container(expected_container))
    {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "expected {expected_container} output, got {container}"
        )));
    }
    let audio_streams: Vec<&Value> = audio_stream_values(&json).collect();
    let selected_output_streams =
        selected_output_streams(&audio_streams, selected_refs, expected_codec)?;
    let audio_codecs = selected_output_streams
        .iter()
        .map(|stream| stream.codec.clone())
        .collect();
    let first_selected = selected_output_streams.first();
    Ok(AudioOutputProbe {
        container: expected_container.to_owned(),
        audio_codecs,
        output_language: first_selected.and_then(|stream| stream.language.clone()),
        output_title: first_selected.and_then(|stream| stream.title.clone()),
        selected_output_streams,
    })
}

pub(super) fn selected_source_streams(
    source_streams: &[SourceAudioFact],
    selected_refs: &[AudioStreamRef],
) -> Result<Vec<SourceAudioFact>, FfmpegError> {
    selected_refs
        .iter()
        .map(|selected| {
            let mut source = source_streams
                .iter()
                .find(|stream| stream.provider_stream_index == selected.provider_stream_index)
                .cloned()
                .ok_or_else(|| {
                    FfmpegError::OutputFactsMismatch(format!(
                        "selected audio stream {} was not present in input probe",
                        selected.provider_stream_index
                    ))
                })?;
            source.snapshot_stream_id = Some(selected.snapshot_stream_id.clone());
            Ok(source)
        })
        .collect()
}

pub(super) fn selected_output_streams(
    audio_streams: &[&Value],
    selected_refs: &[AudioStreamRef],
    expected_codec: Option<&str>,
) -> Result<Vec<AudioOutputStreamFact>, FfmpegError> {
    let has_snapshot_tags = audio_streams
        .iter()
        .any(|stream| stream_tag(stream, "snapshot_stream_id").is_some());
    if has_snapshot_tags {
        return audio_streams
            .iter()
            .filter_map(|stream| {
                let snapshot_stream_id = stream_tag(stream, "snapshot_stream_id")?;
                if !selected_refs
                    .iter()
                    .any(|selected| selected.snapshot_stream_id == snapshot_stream_id)
                {
                    return None;
                }
                audio_output_stream_fact(stream, snapshot_stream_id, expected_codec).transpose()
            })
            .collect();
    }
    selected_refs
        .iter()
        .filter_map(|selected| {
            let stream = audio_streams.iter().find(|stream| {
                stream
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|index| u32::try_from(index).ok())
                    == Some(selected.provider_stream_index)
            })?;
            audio_output_stream_fact(stream, selected.snapshot_stream_id.clone(), expected_codec)
                .transpose()
        })
        .collect()
}

pub(super) fn audio_output_stream_fact(
    stream: &Value,
    snapshot_stream_id: String,
    expected_codec: Option<&str>,
) -> Result<Option<AudioOutputStreamFact>, FfmpegError> {
    let codec = stream
        .get("codec_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if expected_codec.is_some_and(|expected| codec != expected) {
        return Ok(None);
    }
    let facts = voom_worker_protocol::AudioSampleFacts::from_ffprobe(stream)
        .map_err(|error| FfmpegError::OutputFactsMismatch(error.to_string()))?;
    Ok(Some(AudioOutputStreamFact {
        sample_rate: facts.sample_rate,
        sample_format: facts.sample_format,
        bits_per_sample: facts.bits_per_sample,
        channel_layout: stream
            .get("channel_layout")
            .and_then(Value::as_str)
            .map(str::to_owned),
        snapshot_stream_id,
        output_provider_stream_index: stream
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or_default(),
        codec,
        language: stream_tag(stream, "language"),
        title: restated::title(stream),
        default: disposition_bool(stream, "default"),
        disposition: Some(AudioDispositionFact {
            default: disposition_bool(stream, "default"),
            forced: disposition_bool(stream, "forced"),
            commentary: disposition_bool(stream, "comment"),
        }),
        channels: stream.get("channels").and_then(Value::as_u64),
    }))
}

pub(super) fn audio_stream_values(json: &Value) -> impl Iterator<Item = &Value> {
    json.get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("audio"))
}

pub(super) fn stream_tag(stream: &Value, tag: &str) -> Option<String> {
    stream
        .get("tags")
        .and_then(Value::as_object)
        .and_then(|tags| {
            tags.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(tag))
                .map(|(_, value)| value)
        })
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(super) fn disposition_bool(stream: &Value, key: &str) -> Option<bool> {
    stream
        .get("disposition")
        .and_then(|disposition| disposition.get(key))
        .and_then(Value::as_i64)
        .map(|value| value != 0)
}

#[cfg(test)]
#[path = "audio_probe_test.rs"]
mod tests;
