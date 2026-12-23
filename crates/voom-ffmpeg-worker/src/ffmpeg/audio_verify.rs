use voom_worker_protocol::{
    AudioOutputStreamFact, AudioStreamRef, ExtractAudioRequest, TranscodeAudioRequest,
};

use super::audio_args::{valid_ac3_layout, verify_lossless_output};
use super::{AudioOutputProbe, FfmpegError, SourceAudioFact};

pub(super) fn verify_transcode_audio_probe(
    selected_sources: &[SourceAudioFact],
    selected_refs: &[AudioStreamRef],
    request: &TranscodeAudioRequest,
    probe: &AudioOutputProbe,
) -> Result<(), FfmpegError> {
    if probe.selected_output_streams.len() != selected_refs.len() {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected output stream count mismatch".to_owned(),
        ));
    }
    let observed_ids: Vec<&str> = probe
        .selected_output_streams
        .iter()
        .map(|stream| stream.snapshot_stream_id.as_str())
        .collect();
    let expected_ids: Vec<&str> = selected_refs
        .iter()
        .map(|stream| stream.snapshot_stream_id.as_str())
        .collect();
    if observed_ids != expected_ids {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected output stream order mismatch".to_owned(),
        ));
    }
    for ((source, expected), output) in selected_sources
        .iter()
        .zip(selected_refs)
        .zip(&probe.selected_output_streams)
    {
        if output.snapshot_stream_id != expected.snapshot_stream_id {
            return Err(FfmpegError::OutputFactsMismatch(
                "selected snapshot stream id mismatch".to_owned(),
            ));
        }
        if output.codec != request.audio.target_codec {
            return Err(FfmpegError::OutputFactsMismatch(
                "selected audio codec mismatch".to_owned(),
            ));
        }
        if request.audio.target_codec == "ac3"
            && !valid_ac3_layout(output.channels, output.channel_layout.as_deref())
        {
            return Err(FfmpegError::OutputFactsMismatch(
                "AC-3 output channel/layout facts mismatch".to_owned(),
            ));
        }
        verify_lossless_output(source, request, output)?;
        verify_preserved_audio_metadata(source, output)?;
    }
    Ok(())
}

/// Verify a `synthesize audio` output (ADR 0026). Unlike the transcode verifier,
/// the companion's channel count is expected to *differ* from the source (it is
/// a downmix): each synthesized stream must carry the requested snapshot id and
/// target codec, exactly `target_channels` channels, and preserve the source
/// language.
pub(super) fn verify_synthesize_audio_probe(
    selected_sources: &[SourceAudioFact],
    request: &TranscodeAudioRequest,
    target_channels: u64,
    probe: &AudioOutputProbe,
) -> Result<(), FfmpegError> {
    let selected_refs = &request.selection.selected_streams;
    if probe.selected_output_streams.len() != selected_refs.len() {
        return Err(FfmpegError::OutputFactsMismatch(
            "synthesized output stream count mismatch".to_owned(),
        ));
    }
    let observed_ids: Vec<&str> = probe
        .selected_output_streams
        .iter()
        .map(|stream| stream.snapshot_stream_id.as_str())
        .collect();
    let expected_ids: Vec<&str> = selected_refs
        .iter()
        .map(|stream| stream.snapshot_stream_id.as_str())
        .collect();
    if observed_ids != expected_ids {
        return Err(FfmpegError::OutputFactsMismatch(
            "synthesized output stream order mismatch".to_owned(),
        ));
    }
    for (source, output) in selected_sources.iter().zip(&probe.selected_output_streams) {
        verify_lossless_output(source, request, output)?;
        if output.default != Some(false) {
            return Err(FfmpegError::OutputFactsMismatch(
                "synthesized audio must be non-default".to_owned(),
            ));
        }
        if output.codec != request.audio.target_codec {
            return Err(FfmpegError::OutputFactsMismatch(
                "synthesized audio codec mismatch".to_owned(),
            ));
        }
        if output.channels != Some(target_channels) {
            return Err(FfmpegError::OutputFactsMismatch(
                "synthesized audio channel count is not the requested downmix".to_owned(),
            ));
        }
        if request.audio.target_codec == "ac3"
            && !valid_ac3_layout(output.channels, output.channel_layout.as_deref())
        {
            return Err(FfmpegError::OutputFactsMismatch(
                "AC-3 output channel/layout facts mismatch".to_owned(),
            ));
        }
        if let Some(compatibility) = &request.audio.compatibility
            && output.channel_layout.as_deref()
                != Some(compatibility.target_channel_layout.as_str())
        {
            return Err(FfmpegError::OutputFactsMismatch(
                "compatibility output layout mismatch".to_owned(),
            ));
        }
        if !same_language(source.language.as_deref(), output.language.as_deref()) {
            return Err(FfmpegError::OutputFactsMismatch(
                "synthesized audio language was not preserved".to_owned(),
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_extract_audio_probe(
    source: &SourceAudioFact,
    request: &ExtractAudioRequest,
    probe: &AudioOutputProbe,
) -> Result<(), FfmpegError> {
    if probe.selected_output_streams.len() != 1 {
        return Err(FfmpegError::OutputFactsMismatch(
            "extract_audio selected output count mismatch".to_owned(),
        ));
    }
    let output = &probe.selected_output_streams[0];
    if output.snapshot_stream_id != request.selection.snapshot_stream_id {
        return Err(FfmpegError::OutputFactsMismatch(
            "extract_audio selected snapshot stream id mismatch".to_owned(),
        ));
    }
    if probe.container != "ogg" || output.codec != "opus" {
        return Err(FfmpegError::OutputFactsMismatch(
            "extract_audio expected opus in ogg".to_owned(),
        ));
    }
    if source.language.is_some()
        && !same_language(source.language.as_deref(), output.language.as_deref())
    {
        return Err(FfmpegError::OutputFactsMismatch(
            "extract_audio language was not preserved".to_owned(),
        ));
    }
    if source.title.is_some() && source.title != output.title {
        return Err(FfmpegError::OutputFactsMismatch(
            "extract_audio title was not preserved".to_owned(),
        ));
    }
    Ok(())
}

/// MP4 always stores a language, `und` when there is none, while `FFmpeg` writes
/// no tag for `und` in Matroska. Both mean the language is not known.
pub(super) fn same_language(source: Option<&str>, output: Option<&str>) -> bool {
    source.unwrap_or("und") == output.unwrap_or("und")
}

fn verify_preserved_audio_metadata(
    source: &SourceAudioFact,
    output: &AudioOutputStreamFact,
) -> Result<(), FfmpegError> {
    if !same_language(source.language.as_deref(), output.language.as_deref()) {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected audio language mismatch".to_owned(),
        ));
    }
    if source.title != output.title {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected audio title mismatch".to_owned(),
        ));
    }
    if source.default != output.default {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected audio default disposition mismatch".to_owned(),
        ));
    }
    if source.disposition != output.disposition {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected audio disposition mismatch".to_owned(),
        ));
    }
    if source.channels.is_some() && source.channels != output.channels {
        return Err(FfmpegError::OutputFactsMismatch(
            "selected audio channel count mismatch".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "audio_verify_test.rs"]
mod tests;
