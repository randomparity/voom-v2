use serde_json::Value;
use std::path::Path;
use tokio::process::Command;
use voom_worker_protocol::{ExtractAudioRequest, ToolRunPurpose, TranscodeAudioRequest};

use super::audio_args::{
    append_audio_encoding, append_audio_metadata, audio_container_format, audio_encoder,
    pcm_precision, validate_ac3_source_facts, validate_eac3_source_facts,
};
use super::audio_probe::{
    audio_facts_from_probe, disposition_bool, probe_audio_output, selected_source_streams,
    stream_tag,
};
use super::audio_verify::{
    same_language, verify_extract_audio_probe, verify_synthesize_audio_probe,
    verify_transcode_audio_probe,
};
use super::copied_audio;
use super::cover_art::AudioStepCovers;
use super::probe::{file_duration_ms, is_primary_video, probe_json};
use super::process::run_ffmpeg_command;
use super::restated;
use super::tag::{SourceTags, VideoOrigin, tag_args};
use super::{AudioOutputProbe, FfmpegConfig, FfmpegError, SourceAudioFact};

pub async fn run_ffmpeg_transcode_audio(
    config: &FfmpegConfig,
    input: &Path,
    output: &Path,
    request: &TranscodeAudioRequest,
) -> Result<AudioOutputProbe, FfmpegError> {
    if request.audio.add_track {
        return run_ffmpeg_synthesize_audio(config, input, output, request).await;
    }
    let input_probe = probe_json(config, input).await?;
    refuse_unsteady_times(&input_probe)?;
    let config = &config.for_length(file_duration_ms(&input_probe));
    let source_streams = audio_facts_from_probe(&input_probe)?;
    let selected = selected_source_streams(&source_streams, &request.selection.selected_streams)?;
    validate_ac3_source_facts(request, &selected)?;
    validate_eac3_source_facts(request, &selected)?;
    let covers = AudioStepCovers::prepare(config, input, &input_probe, &request.output).await?;
    let mut command = Command::new(&config.ffmpeg_path);
    command.args(["-copyts"]).args(fill_times(&input_probe));
    if pcm_precision(&request.audio.target_codec).is_some() {
        // Copied PCM with unknown layout must not acquire a channel-count guess.
        command.args(["-guess_layout_max", "0"]);
    }
    command
        .args(["-hide_banner", "-nostdin", "-n", "-i"])
        .arg(input)
        // Matroska cannot hold data streams, such as the chapter track of MP4. FFmpeg copies the
        // chapters themselves.
        .args(["-map", "0", "-map", "-0:d?"]);
    covers.append_exclusions(&mut command);
    command.arg("-c").arg("copy").args(restated::track_args(
        &restated::tracks(&input_probe),
        &request.output.container,
    )?);

    for source in &selected {
        command
            .arg(format!("-c:a:{}", source.audio_ordinal))
            .arg(audio_encoder(&request.audio.target_codec)?);
        append_audio_encoding(&mut command, source.audio_ordinal, source, request)?;
        append_audio_metadata(&mut command, source.audio_ordinal, source);
    }
    if pcm_precision(&request.audio.target_codec).is_some() {
        command.args(["-pcm_wavex", "1"]);
    }
    command.args(["-avoid_negative_ts", "disabled"]);
    if config.has_audio_duration() {
        command.args(["-preserve_audio_duration", "1"]);
    }
    covers.append(&mut command, &request.output.container);
    command
        .arg("-map_metadata")
        .arg("0")
        .args(tag_args(
            request.tag.as_ref(),
            &SourceTags::from_probe(&input_probe),
            &VideoOrigin::Copied,
            &request.output.container,
        ))
        .arg("-f")
        .arg(audio_container_format(&request.output.container)?)
        .arg(output)
        .kill_on_drop(true);

    run_ffmpeg_command(config, command, ToolRunPurpose::Encode).await?;
    let probe = probe_audio_output(
        config,
        output,
        &request.output.container,
        &request.selection.selected_streams,
        Some(&request.audio.target_codec),
    )
    .await?;
    verify_transcode_audio_probe(
        &selected,
        &request.selection.selected_streams,
        request,
        &probe,
    )?;
    covers
        .verify(config, output, &request.output.container)
        .await?;
    copied_audio::verify(
        config,
        input,
        output,
        &request.selection.selected_streams,
        false,
    )
    .await?;
    Ok(probe)
}

/// These steps copy the pictures with their times. AVI and MPEG program streams state no time for some
/// pictures, `FFmpeg` guesses wrong ones, and the times of a joined recording jump. `mkvmerge` and a
/// new encode of the video handle all of that.
fn refuse_unsteady_times(probe: &Value) -> Result<(), FfmpegError> {
    let format = probe["format"]["format_name"].as_str().unwrap_or_default();
    if matches!(format, "avi" | "mpeg" | "mpegts") {
        return Err(FfmpegError::UnsupportedInput(format!(
            "an audio step cannot copy the picture times of a file of the type `{format}`; a \
             policy phase with `container mkv` or `transcode video` before this one makes an MKV \
             file, which it can use"
        )));
    }
    Ok(())
}

/// Options of the input that find the times of the pictures. `mkvmerge` keeps such video of an AVI
/// file without them, and Matroska needs one for each. `FFmpeg` finds the right ones for these
/// codecs, but not for H.264.
fn fill_times(probe: &Value) -> &'static [&'static str] {
    let videos = probe["streams"].as_array().into_iter().flatten();
    let mut videos = videos.filter(|stream| is_primary_video(stream));
    let has_fixed_order = |codec: &str| matches!(codec, "mpeg1video" | "mpeg2video" | "mpeg4");
    if videos.any(|stream| stream["codec_name"].as_str().is_some_and(has_fixed_order)) {
        &["-fflags", "+genpts"]
    } else {
        &[]
    }
}

/// `synthesize audio` (ADR 0026, #276): copy every source stream and add a downmixed
/// companion (`-ac <target_channels>`) per selected source, directly after the last
/// source audio stream. Attachments stay last. Each companion is tagged with the request's (new) snapshot
/// stream id so the output probe and lineage can identify the derived track.
async fn run_ffmpeg_synthesize_audio(
    config: &FfmpegConfig,
    input: &Path,
    output: &Path,
    request: &TranscodeAudioRequest,
) -> Result<AudioOutputProbe, FfmpegError> {
    let target_channels = request.audio.target_channels.ok_or_else(|| {
        FfmpegError::RequestRejected("synthesize audio requires target_channels".to_owned())
    })?;
    if request.audio.target_codec == "ac3" && !matches!(target_channels, 1 | 2 | 6) {
        return Err(FfmpegError::RequestRejected(
            "AC-3 synthesis supports only mono/1, stereo/2 or 5.1/6 target channels".to_owned(),
        ));
    }
    let input_probe = probe_json(config, input).await?;
    refuse_unsteady_times(&input_probe)?;
    let config = &config.for_length(file_duration_ms(&input_probe));
    let source_streams = audio_facts_from_probe(&input_probe)?;
    if request.audio.compatibility.is_some() {
        validate_compatibility_source(request, &source_streams)?;
    } else {
        validate_strict_downmix(request, &source_streams, target_channels)?;
    }
    let selected = selected_source_streams(&source_streams, &request.selection.selected_streams)?;
    validate_ac3_source_facts(request, &selected)?;
    let covers = AudioStepCovers::prepare(config, input, &input_probe, &request.output).await?;
    let mut command = Command::new(&config.ffmpeg_path);
    command.args(["-copyts"]).args(fill_times(&input_probe));
    if pcm_precision(&request.audio.target_codec).is_some() {
        // Copied PCM with unknown layout must not acquire a channel-count guess.
        command.args(["-guess_layout_max", "0"]);
    }
    command
        .args(["-hide_banner", "-nostdin", "-n", "-i"])
        .arg(input)
        .args(["-c", "copy"])
        .args(restated::track_args(
            &restated::tracks(&input_probe),
            &request.output.container,
        )?);
    let (through_audio, after_audio) = split_after_last_audio(&input_probe, &covers)?;
    map_source_streams(&mut command, &through_audio);
    append_synthesis_tracks(
        &mut command,
        request,
        &selected,
        &source_streams,
        target_channels,
    )?;
    map_source_streams(&mut command, &after_audio);
    if let Some(compatibility) = &request.audio.compatibility {
        append_compatibility_identities(&mut command, &input_probe, compatibility, request)?;
    }
    if pcm_precision(&request.audio.target_codec).is_some() {
        command.args(["-pcm_wavex", "1"]);
    }
    command.args(["-avoid_negative_ts", "disabled"]);
    if config.has_audio_duration() {
        command.args(["-preserve_audio_duration", "1"]);
    }
    command.arg("-map").arg("0:t?");
    covers.append(&mut command, &request.output.container);
    command
        .arg("-map_metadata")
        .arg("0")
        .args(tag_args(
            request.tag.as_ref(),
            &SourceTags::from_probe(&input_probe),
            &VideoOrigin::Copied,
            &request.output.container,
        ))
        .arg("-f")
        .arg(audio_container_format(&request.output.container)?)
        .arg(output)
        .kill_on_drop(true);

    run_ffmpeg_command(config, command, ToolRunPurpose::Encode).await?;
    let probe = probe_audio_output(
        config,
        output,
        &request.output.container,
        &request.selection.selected_streams,
        Some(&request.audio.target_codec),
    )
    .await?;
    verify_synthesize_audio_probe(&selected, request, target_channels, &probe)?;
    if let Some(compatibility) = &request.audio.compatibility {
        let actual = probe_json(config, output).await?;
        verify_compatibility_identities(&input_probe, &actual, compatibility, request)?;
    }
    covers
        .verify(config, output, &request.output.container)
        .await?;
    copied_audio::verify(
        config,
        input,
        output,
        &request.selection.selected_streams,
        true,
    )
    .await?;
    Ok(probe)
}

fn validate_strict_downmix(
    request: &TranscodeAudioRequest,
    source_streams: &[SourceAudioFact],
    target_channels: u64,
) -> Result<(), FfmpegError> {
    let selected = &request.selection.selected_streams;
    let not_a_downmix = source_streams
        .iter()
        .filter(|source| {
            selected
                .iter()
                .any(|selected| selected.provider_stream_index == source.provider_stream_index)
        })
        .any(|source| {
            source
                .channels
                .is_none_or(|channels| target_channels >= channels)
        });
    if not_a_downmix {
        return Err(FfmpegError::RequestRejected(
            "ordinary synthesis requires a strict downmix".to_owned(),
        ));
    }
    Ok(())
}

/// The input indexes of all streams except data, attachments and covers, split after the last audio
/// one.
fn split_after_last_audio(
    probe: &Value,
    covers: &AudioStepCovers,
) -> Result<(Vec<u64>, Vec<u64>), FfmpegError> {
    let mut indexes = Vec::new();
    let mut through_audio = 0;
    for stream in probe
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = stream.get("codec_type").and_then(Value::as_str);
        if matches!(kind, Some("data" | "attachment")) {
            continue;
        }
        let index = stream.get("index").and_then(Value::as_u64).ok_or_else(|| {
            FfmpegError::OutputFactsMismatch("source stream has no index".to_owned())
        })?;
        if covers.is_cover(index) {
            continue;
        }
        indexes.push(index);
        if kind == Some("audio") {
            through_audio = indexes.len();
        }
    }
    let after_audio = indexes.split_off(through_audio);
    Ok((indexes, after_audio))
}

fn map_source_streams(command: &mut Command, indexes: &[u64]) {
    for index in indexes {
        command.arg("-map").arg(format!("0:{index}"));
    }
}

fn append_synthesis_tracks(
    command: &mut Command,
    request: &TranscodeAudioRequest,
    selected: &[SourceAudioFact],
    source_streams: &[SourceAudioFact],
    target_channels: u64,
) -> Result<(), FfmpegError> {
    // Explicit original defaults also prevent FFmpeg from choosing a default
    // automatically when the source has none. Relative flags retain other bits.
    for source in source_streams {
        command
            .arg(format!("-disposition:a:{}", source.audio_ordinal))
            .arg(if source.default == Some(true) {
                "+default"
            } else {
                "-default"
            });
    }
    // Companions follow the copied original audio, so their output audio ordinal
    // starts at the original audio-stream count.
    let original_audio_count = source_streams.len();

    let preserve_observed_ids = source_streams
        .iter()
        .any(|source| source.snapshot_stream_id.is_some());
    for (offset, (source, selected_ref)) in selected
        .iter()
        .zip(&request.selection.selected_streams)
        .enumerate()
    {
        let out_ordinal = original_audio_count + offset;
        command
            .arg("-map")
            .arg(format!("0:{}", source.provider_stream_index))
            .arg(format!("-c:a:{out_ordinal}"))
            .arg(audio_encoder(&request.audio.target_codec)?)
            .arg(format!("-ac:a:{out_ordinal}"))
            .arg(target_channels.to_string());
        append_audio_encoding(command, out_ordinal, source, request)?;
        append_audio_metadata(command, out_ordinal, source);
        if let Some(compatibility) = &request.audio.compatibility {
            command
                .arg(format!("-channel_layout:a:{out_ordinal}"))
                .arg(&compatibility.target_channel_layout)
                .arg(format!("-metadata:s:a:{out_ordinal}"))
                .arg(format!(
                    "voom_compatibility_source_stream_id={}",
                    compatibility.source_snapshot_stream_id
                ));
            command
                .arg(format!("-metadata:s:a:{}", source.audio_ordinal))
                .arg(format!(
                    "snapshot_stream_id={}",
                    compatibility.source_snapshot_stream_id
                ));
        } else if preserve_observed_ids {
            // Tagged inputs carry observed identities. A new ordinary companion
            // must neither duplicate its source ID nor impersonate its association.
            command
                .arg(format!("-metadata:s:a:{out_ordinal}"))
                .arg(format!(
                    "voom_compatibility_stream_id={}",
                    selected_ref.snapshot_stream_id
                ))
                .arg(format!("-metadata:s:a:{out_ordinal}"))
                .arg("voom_compatibility_source_stream_id=");
        }
        // A companion inherits metadata, but must not compete with the source's
        // default selection. Keep ordinary transcode metadata handling unchanged.
        command
            .arg(format!("-disposition:a:{out_ordinal}"))
            .arg("-default");
    }
    Ok(())
}

fn validate_compatibility_source(
    request: &TranscodeAudioRequest,
    sources: &[SourceAudioFact],
) -> Result<(), FfmpegError> {
    let Some(settings) = &request.audio.compatibility else {
        return Ok(());
    };
    let [selected] = request.selection.selected_streams.as_slice() else {
        return Err(FfmpegError::RequestRejected(
            "compatibility requires one selected source".to_owned(),
        ));
    };
    let source = sources
        .iter()
        .find(|source| source.provider_stream_index == selected.provider_stream_index)
        .ok_or_else(|| {
            FfmpegError::OutputFactsMismatch(
                "compatibility source absent from actual probe".to_owned(),
            )
        })?;
    let layout = settings.source_channel_layout.as_str();
    let channels = settings.source_channels;
    let supported = matches!(
        (channels, layout),
        (1, "mono")
            | (2, "stereo")
            | (3, "2.1" | "3.0" | "3.0(back)")
            | (
                4,
                "3.1" | "4.0" | "quad" | "quad(side)" | "4 channels (FL+FR+LFE+BC)"
            )
            | (5, "4.1" | "5.0" | "5.0(side)")
            | (6, "5.1" | "5.1(side)")
            | (8, "7.1")
    );
    let target_layout = match layout {
        "quad" => "quad(side)",
        "5.0" => "5.0(side)",
        "5.1" | "7.1" => "5.1(side)",
        other => other,
    };
    if !supported
        || !request.audio.add_track
        || settings.source_snapshot_stream_id == selected.snapshot_stream_id
        || request.audio.target_codec != if channels <= 2 { "aac" } else { "eac3" }
        || request.audio.target_channels
            != Some(u64::from(if channels == 8 { 6 } else { channels }))
        || settings.target_channel_layout != target_layout
    {
        return Err(FfmpegError::RequestRejected(
            "compatibility request does not name a supported source and target".to_owned(),
        ));
    }
    if source.channels != Some(u64::from(channels))
        || source.channel_layout.as_deref() != Some(layout)
        || source
            .snapshot_stream_id
            .as_deref()
            .is_some_and(|id| id != settings.source_snapshot_stream_id)
    {
        return Err(FfmpegError::OutputFactsMismatch(
            "compatibility source differs from actual source facts".to_owned(),
        ));
    }
    Ok(())
}

fn retained_compatibility_streams<'a>(
    probe: &'a Value,
    settings: &'a voom_worker_protocol::AudioCompatibilitySettings,
) -> Result<
    Vec<(
        &'a Value,
        &'a voom_worker_protocol::CompatibilityStreamIdentity,
    )>,
    FfmpegError,
> {
    let invalid = || {
        FfmpegError::OutputFactsMismatch(
            "compatibility retained inventory differs from actual input".to_owned(),
        )
    };
    let streams = probe
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?
        .iter()
        .filter(|stream| stream["codec_type"] != "data")
        .collect::<Vec<_>>();
    if streams.len() != settings.retained_streams.len() {
        return Err(invalid());
    }
    let mut pairs = Vec::with_capacity(streams.len());
    let mut ids = std::collections::BTreeSet::new();
    let mut previous = None;
    for identity in &settings.retained_streams {
        if identity.snapshot_stream_id.trim().is_empty()
            || !ids.insert(&identity.snapshot_stream_id)
            || previous.is_some_and(|index| index >= identity.provider_stream_index)
        {
            return Err(invalid());
        }
        let mut matches = streams.iter().copied().filter(|stream| {
            stream.get("index").and_then(Value::as_u64)
                == Some(u64::from(identity.provider_stream_index))
        });
        let stream = matches.next().ok_or_else(invalid)?;
        if matches.next().is_some()
            || stream_tag(stream, "voom_compatibility_stream_id")
                .is_some_and(|id| id != identity.snapshot_stream_id)
        {
            return Err(invalid());
        }
        pairs.push((stream, identity));
        previous = Some(identity.provider_stream_index);
    }
    // Synthesis keeps source order but writes attachments last, and covers after the other ones.
    pairs.sort_by_key(|(stream, identity)| {
        (
            disposition_bool(stream, "attached_pic") == Some(true),
            stream.get("codec_type").and_then(Value::as_str) == Some("attachment"),
            identity.provider_stream_index,
        )
    });
    Ok(pairs)
}

fn append_compatibility_identities(
    command: &mut Command,
    probe: &Value,
    settings: &voom_worker_protocol::AudioCompatibilitySettings,
    request: &TranscodeAudioRequest,
) -> Result<(), FfmpegError> {
    let retained = retained_compatibility_streams(probe, settings)?;
    let companion_index = retained
        .iter()
        .rposition(|(stream, _)| stream.get("codec_type").and_then(Value::as_str) == Some("audio"))
        .map_or(0, |last_audio| last_audio + 1);
    for (ordinal, (stream, identity)) in retained.iter().enumerate() {
        let output_index = ordinal + usize::from(ordinal >= companion_index);
        command
            .arg(format!("-metadata:s:{output_index}"))
            .arg(format!(
                "voom_compatibility_stream_id={}",
                identity.snapshot_stream_id
            ));
        command.arg(format!("-disposition:{output_index}")).arg(
            if disposition_bool(stream, "default") == Some(true) {
                "+default"
            } else {
                "-default"
            },
        );
    }
    let [selected] = request.selection.selected_streams.as_slice() else {
        return Err(FfmpegError::RequestRejected(
            "compatibility requires one companion".to_owned(),
        ));
    };
    if retained
        .iter()
        .any(|(_, identity)| identity.snapshot_stream_id == selected.snapshot_stream_id)
        || !retained.iter().any(|(_, identity)| {
            identity.snapshot_stream_id == settings.source_snapshot_stream_id
                && identity.provider_stream_index == selected.provider_stream_index
        })
    {
        return Err(FfmpegError::OutputFactsMismatch(
            "compatibility source/result inventory disagrees".to_owned(),
        ));
    }
    command
        .arg(format!("-metadata:s:{companion_index}"))
        .arg(format!(
            "voom_compatibility_stream_id={}",
            selected.snapshot_stream_id
        ));
    Ok(())
}

fn verify_compatibility_identities(
    input: &Value,
    actual: &Value,
    settings: &voom_worker_protocol::AudioCompatibilitySettings,
    request: &TranscodeAudioRequest,
) -> Result<(), FfmpegError> {
    let retained = retained_compatibility_streams(input, settings)?;
    let invalid = || {
        FfmpegError::OutputFactsMismatch(
            "compatibility output lost retained identity or facts".to_owned(),
        )
    };
    let streams = actual
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if streams.len() != retained.len() + 1 {
        return Err(invalid());
    }
    for (source, identity) in retained {
        let source = &restated::in_matroska(source);
        let matches = streams
            .iter()
            .filter(|stream| {
                stream_tag(stream, "voom_compatibility_stream_id").as_deref()
                    == Some(identity.snapshot_stream_id.as_str())
            })
            .collect::<Vec<_>>();
        let [observed] = matches.as_slice() else {
            return Err(invalid());
        };
        for key in ["codec_type", "codec_name", "channels", "channel_layout"] {
            if source.get(key) != observed.get(key) {
                return Err(invalid());
            }
        }
        if !same_language(
            stream_tag(source, "language").as_deref(),
            stream_tag(observed, "language").as_deref(),
        ) {
            return Err(invalid());
        }
        for key in ["title", "filename", "mimetype"] {
            let tag = stream_tag(source, key);
            // MP4 and FLAC covers have no file name or type, but a Matroska attachment needs both.
            let given = tag.is_none()
                && key != "title"
                && disposition_bool(source, "attached_pic") == Some(true);
            if !given && tag != stream_tag(observed, key) {
                return Err(invalid());
            }
        }
        for key in ["default", "forced", "comment"] {
            if disposition_bool(source, key) != disposition_bool(observed, key) {
                return Err(invalid());
            }
        }
    }
    let [selected] = request.selection.selected_streams.as_slice() else {
        return Err(invalid());
    };
    let matches = streams
        .iter()
        .filter(|stream| {
            stream_tag(stream, "voom_compatibility_stream_id").as_deref()
                == Some(selected.snapshot_stream_id.as_str())
        })
        .collect::<Vec<_>>();
    let [derived] = matches.as_slice() else {
        return Err(invalid());
    };
    if stream_tag(derived, "snapshot_stream_id").as_deref()
        != Some(selected.snapshot_stream_id.as_str())
        || stream_tag(derived, "voom_compatibility_source_stream_id").as_deref()
            != Some(settings.source_snapshot_stream_id.as_str())
    {
        return Err(invalid());
    }
    Ok(())
}

pub async fn run_ffmpeg_extract_audio(
    config: &FfmpegConfig,
    input: &Path,
    output: &Path,
    request: &ExtractAudioRequest,
) -> Result<AudioOutputProbe, FfmpegError> {
    let input_probe = probe_json(config, input).await?;
    let config = &config.for_length(file_duration_ms(&input_probe));
    let source_streams = audio_facts_from_probe(&input_probe)?;
    let selected =
        selected_source_streams(&source_streams, std::slice::from_ref(&request.selection))?;
    let source = selected.first().ok_or_else(|| {
        FfmpegError::OutputFactsMismatch("selected audio stream missing".to_owned())
    })?;
    let mut command = Command::new(&config.ffmpeg_path);
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-n")
        .arg("-i")
        .arg(input)
        .arg("-map")
        .arg(format!("0:{}", source.provider_stream_index))
        .arg("-c:a")
        .arg(audio_encoder(&request.output.audio_codec)?);
    if request.output.audio_codec == "opus" && source.channels.is_some_and(|channels| channels > 2)
    {
        command.arg("-mapping_family").arg("1");
        if source.channels == Some(6) {
            command.arg("-channel_layout").arg("5.1");
        }
    }
    append_audio_metadata(&mut command, 0, source);
    command
        .args(tag_args(
            request.tag.as_ref(),
            &SourceTags::from_probe(&input_probe),
            &VideoOrigin::NoVideo,
            &request.output.container,
        ))
        .arg("-f")
        .arg(audio_container_format(&request.output.container)?)
        .arg(output)
        .kill_on_drop(true);

    run_ffmpeg_command(config, command, ToolRunPurpose::Encode).await?;
    let probe = probe_audio_output(
        config,
        output,
        &request.output.container,
        std::slice::from_ref(&request.selection),
        Some(&request.output.audio_codec),
    )
    .await?;
    verify_extract_audio_probe(source, request, &probe)?;
    Ok(probe)
}

#[cfg(test)]
#[path = "audio_test.rs"]
mod tests;
