use tokio::process::Command;
use voom_worker_protocol::{AudioOutputStreamFact, TranscodeAudioRequest};

use super::{FfmpegError, SourceAudioFact};

pub(super) fn append_audio_metadata(
    command: &mut Command,
    output_audio_ordinal: usize,
    source: &SourceAudioFact,
) {
    if let Some(language) = &source.language {
        command
            .arg(format!("-metadata:s:a:{output_audio_ordinal}"))
            .arg(format!("language={language}"));
    }
    if let Some(title) = &source.title {
        command
            .arg(format!("-metadata:s:a:{output_audio_ordinal}"))
            .arg(format!("title={title}"));
    }
    if let Some(snapshot_stream_id) = &source.snapshot_stream_id {
        command
            .arg(format!("-metadata:s:a:{output_audio_ordinal}"))
            .arg(format!("snapshot_stream_id={snapshot_stream_id}"));
    }
    for tag in &source.statistics_tags {
        command
            .arg(format!("-metadata:s:a:{output_audio_ordinal}"))
            .arg(format!("{tag}="));
    }
    if let Some(disposition) = audio_disposition_arg(source) {
        command
            .arg(format!("-disposition:a:{output_audio_ordinal}"))
            .arg(disposition);
    }
}

fn audio_disposition_arg(source: &SourceAudioFact) -> Option<String> {
    let disposition = source.disposition.as_ref()?;
    let mut flags = Vec::new();
    if disposition.default == Some(true) || source.default == Some(true) {
        flags.push("default");
    }
    if disposition.forced == Some(true) {
        flags.push("forced");
    }
    if disposition.commentary == Some(true) {
        flags.push("comment");
    }
    // Relative adjustments retain accessibility flags absent from the wire facts.
    // An explicit default adjustment also prevents FFmpeg choosing a new default.
    Some(if flags.is_empty() {
        "-default".to_owned()
    } else {
        format!("+{}", flags.join("+"))
    })
}

fn resolve_lossless_audio(
    source: &SourceAudioFact,
    request: &TranscodeAudioRequest,
) -> Result<voom_worker_protocol::ResolvedLosslessAudioSettings, FfmpegError> {
    if request.audio.profile != voom_worker_protocol::AUDIO_PROFILE_DEFAULT {
        return Err(FfmpegError::RequestRejected(
            "lossless audio requires the default profile".to_owned(),
        ));
    }
    let facts = voom_worker_protocol::AudioSampleFacts {
        sample_rate: source.sample_rate,
        sample_format: source.sample_format.clone(),
        bits_per_sample: source.bits_per_sample,
        channels: source.channels,
        channel_layout: source.channel_layout.clone(),
    };
    let mut settings = request.audio.lossless.clone().unwrap_or_default();
    if let Some(bits) = pcm_precision(&request.audio.target_codec) {
        if settings
            .bits_per_sample
            .is_some_and(|requested| requested != bits)
        {
            return Err(FfmpegError::RequestRejected(
                "PCM precision settings must match the canonical target codec".to_owned(),
            ));
        }
        settings.bits_per_sample = Some(bits);
    }
    let mut resolved = settings
        .resolve(&facts)
        .map_err(|error| FfmpegError::RequestRejected(error.to_string()))?;
    if request.audio.target_codec == "flac" && resolved.sample_rate > 655_350 {
        return Err(FfmpegError::RequestRejected(
            "FLAC supports sample rates up to 655350 Hz".to_owned(),
        ));
    }
    if request.audio.add_track {
        let (channels, layout) = match request.audio.target_channels {
            Some(1) => (1, "mono"),
            Some(2) => (2, "stereo"),
            Some(6) => (6, "5.1"),
            _ => {
                return Err(FfmpegError::RequestRejected(
                    "lossless synthesis supports only mono/1, stereo/2 or 5.1/6 target channels"
                        .to_owned(),
                ));
            }
        };
        layout.clone_into(&mut resolved.channel_layout);
        resolved.channels = channels;
    }
    if request.audio.target_codec == "alac"
        && !matches!(resolved.channel_layout.as_str(), "mono" | "stereo" | "5.1")
    {
        return Err(FfmpegError::RequestRejected(
            "ALAC requires mono/1, stereo/2 or 5.1/6 output layout; use explicit synthesis to downmix other supported source layouts".to_owned(),
        ));
    }
    Ok(resolved)
}

pub(super) fn append_audio_encoding(
    command: &mut Command,
    ordinal: usize,
    source: &SourceAudioFact,
    request: &TranscodeAudioRequest,
) -> Result<(), FfmpegError> {
    if matches!(
        request.audio.target_codec.as_str(),
        "flac" | "alac" | "pcm_s16le" | "pcm_s24le"
    ) {
        let resolved = resolve_lossless_audio(source, request)?;
        if request.audio.target_codec == "flac" {
            command
                .arg(format!("-compression_level:a:{ordinal}"))
                .arg("5");
        }
        command
            .arg(format!("-sample_fmt:a:{ordinal}"))
            .arg(
                match (
                    request.audio.target_codec.as_str(),
                    resolved.bits_per_sample,
                ) {
                    ("alac", 16) => "s16p",
                    ("alac", _) => "s32p",
                    (_, 16) => "s16",
                    _ => "s32",
                },
            )
            .arg(format!("-bits_per_raw_sample:a:{ordinal}"))
            .arg(resolved.bits_per_sample.to_string())
            .arg(format!("-ar:a:{ordinal}"))
            .arg(resolved.sample_rate.to_string())
            .arg(format!("-channel_layout:a:{ordinal}"))
            .arg(resolved.channel_layout);
    } else {
        let bitrate = voom_worker_protocol::audio_target_bitrate_kbps_per_channel(
            &request.audio.target_codec,
            &request.audio.profile,
        )
        .ok_or_else(|| {
            FfmpegError::RequestRejected(format!(
                "no audio bitrate defined for codec `{}` profile `{}`",
                request.audio.target_codec, request.audio.profile,
            ))
        })?;
        let channels = if request.audio.add_track {
            request.audio.target_channels.unwrap_or_default()
        } else {
            source.channels.unwrap_or(2)
        };
        command
            .arg(format!("-b:a:{ordinal}"))
            .arg(format!("{}k", u64::from(bitrate) * channels));
    }
    Ok(())
}

pub(super) fn verify_lossless_output(
    source: &SourceAudioFact,
    request: &TranscodeAudioRequest,
    output: &AudioOutputStreamFact,
) -> Result<(), FfmpegError> {
    if matches!(
        request.audio.target_codec.as_str(),
        "flac" | "alac" | "pcm_s16le" | "pcm_s24le"
    ) {
        let actual = voom_worker_protocol::AudioSampleFacts {
            sample_rate: output.sample_rate,
            sample_format: output.sample_format.clone(),
            bits_per_sample: output.bits_per_sample,
            channels: output.channels,
            channel_layout: output.channel_layout.clone(),
        };
        resolve_lossless_audio(source, request)?
            .verify(&actual)
            .map_err(|error| FfmpegError::OutputFactsMismatch(error.to_string()))?;
    }
    Ok(())
}

/// The stated layout. Matroska states none for PCM: one channel is then mono and two are stereo, as
/// `FFmpeg` takes them. More channels can be arranged in several ways.
fn usual_layout(source: &SourceAudioFact) -> Option<&str> {
    match (source.channels, source.channel_layout.as_deref()) {
        (Some(1), None) => Some("mono"),
        (Some(2), None) => Some("stereo"),
        (_, layout) => layout,
    }
}

pub(super) fn validate_eac3_source_facts(
    request: &TranscodeAudioRequest,
    sources: &[SourceAudioFact],
) -> Result<(), FfmpegError> {
    if request.audio.target_codec == "eac3"
        && sources.iter().any(|source| {
            !matches!(
                (source.channels, usual_layout(source)),
                (Some(1), Some("mono"))
                    | (Some(2), Some("stereo" | "2 channels (FC+LFE)"))
                    | (Some(3), Some("2.1" | "3.0" | "3.0(back)"))
                    | (
                        Some(4),
                        Some("3.1" | "4.0" | "quad" | "quad(side)" | "4 channels (FL+FR+LFE+BC)")
                    )
                    | (Some(5), Some("4.1" | "5.0" | "5.0(side)"))
                    | (Some(6), Some("5.1" | "5.1(side)"))
            )
        })
    {
        return Err(FfmpegError::RequestRejected(
            concat!(
                "E-AC-3 transcode cannot preserve this source channel layout; ",
                "choose a preserving codec or explicit synthesize audio ",
                "for an intentional downmixed companion",
            )
            .to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn validate_ac3_source_facts(
    request: &TranscodeAudioRequest,
    sources: &[SourceAudioFact],
) -> Result<(), FfmpegError> {
    if request.audio.target_codec == "ac3"
        && sources.iter().any(|source| {
            !(valid_ac3_layout(source.channels, usual_layout(source))
                || (request.audio.add_track
                    && source.channels == Some(8)
                    && source.channel_layout.as_deref() == Some("7.1")))
        })
    {
        return Err(FfmpegError::RequestRejected(
            "AC-3 requires known mono/1, stereo/2 or 5.1/6 source facts; 7.1/8 requires explicit synthesis for downmix".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn valid_ac3_layout(channels: Option<u64>, layout: Option<&str>) -> bool {
    matches!(
        (channels, layout),
        (Some(1), Some("mono")) | (Some(2), Some("stereo")) | (Some(6), Some("5.1" | "5.1(side)"))
    )
}

pub(crate) fn pcm_precision(codec: &str) -> Option<u8> {
    match codec {
        "pcm_s16le" => Some(16),
        "pcm_s24le" => Some(24),
        _ => None,
    }
}

pub(crate) fn audio_encoder(codec: &str) -> Result<&'static str, FfmpegError> {
    match codec {
        "aac" => Ok("aac"),
        "opus" => Ok("libopus"),
        "eac3" => Ok("eac3"),
        "ac3" => Ok("ac3"),
        "flac" => Ok("flac"),
        "alac" => Ok("alac"),
        "pcm_s16le" => Ok("pcm_s16le"),
        "pcm_s24le" => Ok("pcm_s24le"),
        other => Err(FfmpegError::RequestRejected(format!(
            "unsupported audio codec: {other}"
        ))),
    }
}

pub(super) fn audio_container_format(container: &str) -> Result<&'static str, FfmpegError> {
    match container {
        "mkv" => Ok("matroska"),
        "ogg" => Ok("ogg"),
        other => Err(FfmpegError::RequestRejected(format!(
            "unsupported audio container: {other}"
        ))),
    }
}

pub(super) fn audio_probe_container(container: &str) -> &str {
    match container {
        "mkv" => "matroska",
        other => other,
    }
}

#[cfg(test)]
#[path = "audio_args_test.rs"]
mod tests;
