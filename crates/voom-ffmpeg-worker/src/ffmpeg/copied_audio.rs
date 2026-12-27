use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::Stdio;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use voom_worker_protocol::{AudioStreamRef, MediaTool, ToolRunPurpose};

use super::audio_probe::audio_stream_values;
use super::probe::probe_json;
use super::process::error_lines;
use super::{FfmpegConfig, FfmpegError};

const LINE_LIMIT: u64 = 1024;
const STDERR_LIMIT: u64 = 16_384;
const SIGPIPE: i32 = 13;
type Time = Option<(i128, i128)>;

/// What a copy must keep. `FFmpeg` 9 states another length for the last packet when it is shorter
/// than a whole frame, so only the presence of that length counts (#1333).
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    packets: u64,
    digest: [u8; 32],
    last_has_duration: bool,
}

fn invalid(detail: &str) -> FfmpegError {
    FfmpegError::OutputFactsMismatch(format!("copied audio preservation: {detail}"))
}

#[derive(Clone, Copy)]
struct TimeBase(i64, i64);

impl TimeBase {
    fn parse(value: &str) -> Result<Self, FfmpegError> {
        let (numerator, denominator) = value
            .split_once('/')
            .ok_or_else(|| invalid("invalid time base"))?;
        let numerator = numerator
            .parse::<i64>()
            .map_err(|_| invalid("invalid time base"))?;
        let denominator = denominator
            .parse::<i64>()
            .map_err(|_| invalid("invalid time base"))?;
        if numerator <= 0 || denominator <= 0 {
            return Err(invalid("nonpositive time base"));
        }
        Ok(Self(numerator, denominator))
    }

    fn time(self, value: Option<&str>) -> Result<Time, FfmpegError> {
        let Some(value) = value.filter(|value| *value != "N/A") else {
            return Ok(None);
        };
        let value = value
            .parse::<i64>()
            .map_err(|_| invalid("invalid packet timing"))?;
        // The product of two i64 values fits in i128, including negative timestamps.
        let numerator = i128::from(value) * i128::from(self.0);
        let denominator = i128::from(self.1);
        let mut a = numerator.abs();
        let mut b = denominator;
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Ok(Some((numerator / a, denominator / a)))
    }
}

struct Stream {
    index: u64,
    time_base: TimeBase,
    count: u64,
    hash: Sha256,
    last_duration: Time,
}

impl Stream {
    fn new(value: &Value) -> Result<Self, FfmpegError> {
        Ok(Self {
            index: stream_index(value)?,
            time_base: TimeBase::parse(
                value["time_base"]
                    .as_str()
                    .ok_or_else(|| invalid("missing stream time base"))?,
            )?,
            count: 0,
            hash: Sha256::new(),
            last_duration: None,
        })
    }

    fn packet(&mut self, fields: &BTreeMap<&str, &str>) -> Result<(), FfmpegError> {
        let hash = fields
            .get("data_hash")
            .and_then(|value| value.strip_prefix("SHA256:"))
            .ok_or_else(|| invalid("missing SHA256 packet hash"))?;
        let mut bytes = [0; 32];
        hex::decode_to_slice(hash, &mut bytes)
            .map_err(|_| invalid("invalid SHA256 packet hash"))?;
        if self.count > 0 {
            self.add_time(self.last_duration);
        }
        self.hash.update(bytes);
        for field in ["pts", "dts"] {
            self.add_time(self.time_base.time(fields.get(field).copied())?);
        }
        self.last_duration = self.time_base.time(fields.get("duration").copied())?;
        self.count = self
            .count
            .checked_add(1)
            .ok_or_else(|| invalid("packet count overflow"))?;
        Ok(())
    }

    fn add_time(&mut self, time: Time) {
        if let Some((numerator, denominator)) = time {
            self.hash.update([1]);
            self.hash.update(numerator.to_be_bytes());
            self.hash.update(denominator.to_be_bytes());
        } else {
            self.hash.update([0]);
        }
    }

    fn fingerprint(self) -> Fingerprint {
        Fingerprint {
            packets: self.count,
            digest: self.hash.finalize().into(),
            last_has_duration: self.last_duration.is_some(),
        }
    }
}

fn stream_index(value: &Value) -> Result<u64, FfmpegError> {
    value["index"]
        .as_u64()
        .ok_or_else(|| invalid("missing audio stream index"))
}

pub(super) async fn verify(
    config: &FfmpegConfig,
    input: &Path,
    output: &Path,
    selected: &[AudioStreamRef],
    synthesis: bool,
) -> Result<(), FfmpegError> {
    let source = probe_json(config, input).await?;
    let source: Vec<_> = audio_stream_values(&source).collect();
    let source_indices = source
        .iter()
        .map(|stream| stream_index(stream))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if source_indices.len() != source.len()
        || selected.is_empty()
        || selected
            .iter()
            .any(|stream| !source_indices.contains(&u64::from(stream.provider_stream_index)))
    {
        return Err(invalid("missing or duplicate source audio stream"));
    }
    let copied: Vec<_> = source
        .iter()
        .enumerate()
        .filter_map(|(ordinal, stream)| {
            let index = stream_index(stream);
            match index {
                Ok(index)
                    if synthesis
                        || !selected
                            .iter()
                            .any(|s| u64::from(s.provider_stream_index) == index) =>
                {
                    Some(Ok(ordinal))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            }
        })
        .collect::<Result<_, _>>()?;
    if copied.is_empty() {
        return Ok(());
    }
    let destination = probe_json(config, output).await?;
    let destination: Vec<_> = audio_stream_values(&destination).collect();
    let expected_count = source
        .len()
        .checked_add(if synthesis { selected.len() } else { 0 })
        .ok_or_else(|| invalid("audio stream count overflow"))?;
    if destination.len() != expected_count {
        return Err(invalid("unexpected output audio stream count"));
    }
    let original = copied
        .iter()
        .map(|&ordinal| Stream::new(source[ordinal]))
        .collect::<Result<Vec<_>, _>>()?;
    let actual = copied
        .iter()
        .map(|&ordinal| Stream::new(destination[ordinal]))
        .collect::<Result<Vec<_>, _>>()?;
    let before = collect(config, input, original, &source).await?;
    let after = collect(config, output, actual, &destination).await?;
    if before != after {
        return Err(invalid(
            "packet payload/order/timing changed; use the paired project FFmpeg build with preserve_audio_duration",
        ));
    }
    Ok(())
}

fn fields(line: &str) -> Result<BTreeMap<&str, &str>, FfmpegError> {
    let mut fields = BTreeMap::new();
    // FFprobe emits one empty trailing side-data section even when suppressed.
    for field in line.strip_suffix('|').unwrap_or(line).split('|') {
        let (key, value) = field
            .split_once('=')
            .ok_or_else(|| invalid("invalid packet record"))?;
        if !matches!(
            key,
            "stream_index" | "pts" | "dts" | "duration" | "data_hash"
        ) || fields.insert(key, value).is_some()
        {
            return Err(invalid("unknown or duplicate packet field"));
        }
    }
    Ok(fields)
}

async fn packets(
    reader: impl AsyncRead + Unpin,
    mut streams: Vec<Stream>,
    known: BTreeSet<u64>,
) -> Result<Vec<Fingerprint>, FfmpegError> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = (&mut reader)
            .take(LINE_LIMIT + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| invalid("packet read failed"))?;
        if size == 0 {
            break;
        }
        if size as u64 > LINE_LIMIT || line.pop() != Some(b'\n') {
            return Err(invalid("oversized or truncated packet record"));
        }
        let line = std::str::from_utf8(&line).map_err(|_| invalid("invalid packet text"))?;
        let fields = fields(line)?;
        let index = fields
            .get("stream_index")
            .ok_or_else(|| invalid("missing packet stream index"))?
            .parse::<u64>()
            .map_err(|_| invalid("invalid packet stream index"))?;
        if !known.contains(&index) {
            return Err(invalid("unknown packet stream index"));
        }
        if let Some(stream) = streams.iter_mut().find(|stream| stream.index == index) {
            stream.packet(&fields)?;
        }
    }
    Ok(streams.into_iter().map(Stream::fingerprint).collect())
}

async fn stderr(
    reader: impl AsyncRead + Unpin,
    bytes: &mut Vec<u8>,
    config: &FfmpegConfig,
    path: &Path,
) -> Result<(), FfmpegError> {
    reader
        .take(STDERR_LIMIT + 1)
        .read_to_end(bytes)
        .await
        .map_err(|_| invalid("probe diagnostic read failed"))?;
    if bytes.len() as u64 > STDERR_LIMIT {
        return Err(invalid("probe diagnostic limit exceeded"));
    }
    let messages = String::from_utf8_lossy(bytes);
    if !error_lines(config, &messages, config.ffprobe_version.as_deref(), path)
        .await
        .is_empty()
    {
        return Err(invalid(
            "packet probe reported errors; check media integrity and configured ffprobe",
        ));
    }
    Ok(())
}

async fn collect(
    config: &FfmpegConfig,
    path: &Path,
    streams: Vec<Stream>,
    metadata: &[&Value],
) -> Result<Vec<Fingerprint>, FfmpegError> {
    let known = metadata
        .iter()
        .map(|stream| stream_index(stream))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if known.len() != metadata.len() {
        return Err(invalid("duplicate audio stream index"));
    }
    let mut command = Command::new(&config.ffprobe_path);
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,pts,dts,duration,data_hash:packet_side_data=",
            "-show_data_hash",
            "sha256",
            "-of",
            "compact=p=0:nk=0",
        ])
        .arg(path)
        .env("VOOM_MEDIA_CALLER_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let run = config
        .tool_runs
        .start(
            command.as_std(),
            ToolRunPurpose::CompareAudio,
            MediaTool::Ffprobe,
            config.ffprobe_version.as_deref(),
        )
        .map_err(|error| FfmpegError::RequestRejected(error.to_string()))?;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            run.failed(&error.to_string());
            return Err(invalid("packet probe could not start"));
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing packet pipe"))?;
    let errors = child
        .stderr
        .take()
        .ok_or_else(|| invalid("missing diagnostic pipe"))?;
    let mut log = Vec::new();
    let outcome = timeout(config.process_timeout, async {
        tokio::try_join!(
            packets(stdout, streams, known),
            stderr(errors, &mut log, config, path),
            async {
                child
                    .wait()
                    .await
                    .map_err(|_| invalid("packet probe wait failed"))
            }
        )
    })
    .await;
    // Output that breaks off is an error before the end of the process is seen.
    let ended = match &outcome {
        Ok(Ok((_, (), status))) => Some(*status),
        Ok(Err(_)) => timeout(Duration::from_millis(200), child.wait())
            .await
            .ok()
            .and_then(Result::ok),
        Err(_) => None,
    };
    // Errors on stderr end the check even when the process itself exits normally.
    match (&outcome, ended) {
        (_, Some(status)) => run.exited(status, &log),
        (Ok(Err(error)), None) => run.stopped(&error.to_string(), &log),
        _ => run.stopped("packet probe timed out", &log),
    }
    // SIGPIPE only says that this worker stopped reading.
    let crash = ended.filter(|status| !matches!(status.signal(), None | Some(SIGPIPE)));
    match outcome {
        Ok(Ok((packets, (), status))) if status.success() => Ok(packets),
        other => {
            timeout(Duration::from_secs(5), child.kill())
                .await
                .map_err(|_| invalid("packet probe cleanup timed out"))?
                .map_err(|_| invalid("packet probe cleanup failed"))?;
            if let Some(status) = crash {
                return Err(FfmpegError::Crashed(MediaTool::Ffprobe.exit_text(status)));
            }
            match other {
                Err(_) => Err(invalid("packet probe timed out")),
                Ok(Err(error)) => Err(error),
                Ok(Ok(_)) => Err(invalid("packet probe exited unsuccessfully")),
            }
        }
    }
}

#[cfg(test)]
#[path = "copied_audio_test.rs"]
mod tests;
