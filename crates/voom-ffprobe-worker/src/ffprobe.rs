use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use voom_core::{ErrorCode, FailureClass};
use voom_worker_protocol::startup::{FFPROBE_PROFILE_ENV, MediaToolProfile};
use voom_worker_protocol::{
    FFPROBE_VERSION_TIMEOUT, MediaTool, ToolRunPurpose, ToolRunRecorder, WorkerStartupError,
    bounded_error_diagnostic, startup_recorder,
};

pub const FFPROBE_BIN_ENV: &str = "VOOM_FFPROBE_BIN";
const DEFAULT_FFPROBE_BIN: &str = "ffprobe";
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfprobeConfig {
    ffprobe_bin: OsString,
    provider_version: String,
    probe_timeout: Duration,
    pub(crate) tool_runs: ToolRunRecorder,
}

impl FfprobeConfig {
    pub fn from_process_env() -> Result<Self, FfprobeConfigError> {
        Self::from_env_pairs(std::env::vars_os())
    }

    pub fn from_env_pairs<K, V>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Result<Self, FfprobeConfigError>
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let mut ffprobe_bin = None;
        let mut profile = None;
        for (key, value) in pairs {
            if key.as_ref() == OsStr::new(FFPROBE_BIN_ENV) && ffprobe_bin.is_none() {
                ffprobe_bin = Some(value.as_ref().to_os_string());
            } else if key.as_ref() == OsStr::new(FFPROBE_PROFILE_ENV) && profile.is_none() {
                profile = Some(value.as_ref().to_os_string());
            }
        }
        let profile = MediaToolProfile::parse(profile.as_deref(), FFPROBE_PROFILE_ENV)?;
        Self::from_bin_with_timeouts(
            ffprobe_bin.unwrap_or_else(|| OsString::from(DEFAULT_FFPROBE_BIN)),
            profile.command_timeout(FFPROBE_VERSION_TIMEOUT),
            profile.command_timeout(FFPROBE_TIMEOUT),
        )
    }

    #[cfg(test)]
    fn from_bin_with_version_timeout(
        ffprobe_bin: OsString,
        version_timeout: Duration,
    ) -> Result<Self, FfprobeConfigError> {
        Self::from_bin_with_timeouts(ffprobe_bin, version_timeout, FFPROBE_TIMEOUT)
    }

    fn from_bin_with_timeouts(
        ffprobe_bin: OsString,
        version_timeout: Duration,
        probe_timeout: Duration,
    ) -> Result<Self, FfprobeConfigError> {
        Ok(Self {
            provider_version: detect_ffprobe_version(&ffprobe_bin, version_timeout)?,
            ffprobe_bin,
            probe_timeout,
            tool_runs: ToolRunRecorder::default(),
        })
    }

    pub(crate) fn ffprobe_bin(&self) -> &OsStr {
        &self.ffprobe_bin
    }

    #[must_use]
    pub fn provider_version(&self) -> &str {
        &self.provider_version
    }
}

#[derive(Debug, Error)]
pub enum FfprobeConfigError {
    #[error(transparent)]
    Profile(#[from] WorkerStartupError),
    #[error("ffprobe dependency {binary:?} failed during {operation}: {source}")]
    Io {
        binary: PathBuf,
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error(
        "ffprobe dependency {binary:?} version check exceeded {} seconds",
        timeout.as_secs()
    )]
    Timeout {
        binary: PathBuf,
        timeout: std::time::Duration,
    },
    #[error("ffprobe dependency {binary:?} exited with {status}: {stderr}")]
    Exit {
        binary: PathBuf,
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[error("ffprobe dependency {binary:?} returned malformed version output: {output:?}")]
    MalformedVersion { binary: PathBuf, output: String },
}

#[derive(Debug, Error)]
pub enum FfprobeError {
    #[error("config invalid: {message}")]
    ConfigInvalid {
        message: String,
        payload: serde_json::Value,
    },
    #[error("artifact unavailable: {message}")]
    ArtifactUnavailable {
        message: String,
        payload: serde_json::Value,
    },
    #[error("artifact checksum mismatch: {message}")]
    ArtifactChecksumMismatch {
        message: String,
        payload: serde_json::Value,
    },
    #[error("external system unavailable: {message}")]
    ExternalSystemUnavailable {
        message: String,
        payload: serde_json::Value,
    },
    #[error("malformed media: {message}")]
    MalformedMedia {
        message: String,
        payload: serde_json::Value,
    },
    #[error("malformed worker result: {message}")]
    MalformedWorkerResult {
        message: String,
        payload: serde_json::Value,
    },
    /// The system ended `ffprobe` by a signal.
    #[error("{message}")]
    WorkerCrash {
        message: String,
        payload: serde_json::Value,
    },
}

impl FfprobeError {
    #[must_use]
    pub const fn failure_class(&self) -> FailureClass {
        match self {
            Self::ArtifactUnavailable { .. } => FailureClass::ArtifactUnavailable,
            Self::ArtifactChecksumMismatch { .. } => FailureClass::ArtifactChecksumMismatch,
            Self::ExternalSystemUnavailable { .. } => FailureClass::ExternalSystemUnavailable,
            Self::MalformedMedia { .. } => FailureClass::MalformedMedia,
            Self::WorkerCrash { .. } => FailureClass::WorkerCrash,
            Self::ConfigInvalid { .. } => FailureClass::WorkerConfigInvalid,
            Self::MalformedWorkerResult { .. } => FailureClass::MalformedWorkerResult,
        }
    }

    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        self.failure_class().into_error_code()
    }

    #[must_use]
    pub fn payload(&self) -> serde_json::Value {
        match self {
            Self::ConfigInvalid { payload, .. }
            | Self::ArtifactUnavailable { payload, .. }
            | Self::ArtifactChecksumMismatch { payload, .. }
            | Self::ExternalSystemUnavailable { payload, .. }
            | Self::MalformedMedia { payload, .. }
            | Self::MalformedWorkerResult { payload, .. }
            | Self::WorkerCrash { payload, .. } => payload.clone(),
        }
    }
}

/// Diagnostics that mean the *input bytes* are structurally unusable regardless
/// of the ffprobe build — a permanent [`FailureClass::MalformedMedia`], not a
/// transient tool failure. Deliberately narrow (precision over recall): a missed
/// signature degrades to the pre-existing retriable `ExternalSystemUnavailable`,
/// whereas a false positive would wrongly condemn a transient failure. See
/// `docs/adr/0024`. Signatures like "End of file"/"partial file" (a file still
/// being written) and "unknown format"/"could not find codec parameters" (a
/// demuxer another build might have) are intentionally excluded.
pub(crate) fn is_malformed_media_stderr(stderr: &str) -> bool {
    const SIGNATURES: [&str; 4] = [
        "invalid data found when processing input",
        "moov atom not found",
        "error opening input",
        "header missing",
    ];
    let lowered = stderr.to_ascii_lowercase();
    SIGNATURES
        .iter()
        .any(|signature| lowered.contains(signature))
}

pub async fn run_ffprobe_json(path: &Path, config: &FfprobeConfig) -> Result<Value, FfprobeError> {
    reject_option_like_path(path)?;
    let mut command = Command::new(config.ffprobe_bin());
    command
        .arg("-v")
        .arg("error")
        .arg("-print_format")
        .arg("json")
        .arg("-show_format")
        .arg("-show_streams")
        .arg(path)
        .kill_on_drop(true);

    let output = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::Probe,
        config.probe_timeout,
    )
    .await
    .map_err(|_| {
        external_system_unavailable(
            "timeout",
            format!(
                "ffprobe exceeded {} seconds",
                config.probe_timeout.as_secs()
            ),
        )
    })?
    .map_err(|err| external_system_unavailable("spawn", err.to_string()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let exit = MediaTool::Ffprobe.exit_text(output.status);
        let diagnostic = bounded_error_diagnostic(stderr.trim());
        // A signal kill says nothing about the file, whatever stderr held before it.
        if output.status.code().is_none() {
            return Err(worker_crash("exit", format!("{exit}: {diagnostic}")));
        }
        let message = format!("ffprobe exited with {exit}: {diagnostic}");
        // A non-zero exit whose diagnostics name a structural input fault is a
        // permanent MalformedMedia (the file cannot be probed on any retry); any
        // other non-zero exit stays the transient ExternalSystemUnavailable.
        if is_malformed_media_stderr(&stderr) {
            return Err(malformed_media("exit", message));
        }
        return Err(external_system_unavailable("exit", message));
    }

    serde_json::from_slice(&output.stdout).map_err(|err| {
        malformed_worker_result(
            "ffprobe_json",
            format!("ffprobe returned invalid JSON: {err}"),
        )
    })
}

fn reject_option_like_path(path: &Path) -> Result<(), FfprobeError> {
    if path.as_os_str().as_encoded_bytes().first() == Some(&b'-') {
        let message = "path must not begin with '-' (parsed as an option by ffprobe)".to_owned();
        return Err(FfprobeError::ConfigInvalid {
            payload: serde_json::json!({"stage": "input_path", "message": message}),
            message,
        });
    }
    Ok(())
}

fn detect_ffprobe_version(
    ffprobe_bin: &OsStr,
    version_timeout: Duration,
) -> Result<String, FfprobeConfigError> {
    let binary = PathBuf::from(ffprobe_bin);
    let started = std::time::Instant::now();
    let mut command = std::process::Command::new(ffprobe_bin);
    command
        .arg("-version")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let start_error = |source| FfprobeConfigError::Io {
        binary: binary.clone(),
        operation: "start version check",
        source,
    };
    let run = startup_recorder()
        .start(
            &command,
            ToolRunPurpose::StartupCheck,
            MediaTool::Ffprobe,
            None,
        )
        .map_err(start_error)?;
    let mut child = match spawn_with_retry(&mut command) {
        Ok(child) => child,
        Err(source) => {
            run.failed(&source.to_string());
            return Err(start_error(source));
        }
    };
    let stdout = drain_version_pipe(child.stdout.take(), false);
    let stderr = drain_version_pipe(child.stderr.take(), true);
    loop {
        let status = child.try_wait().map_err(|source| FfprobeConfigError::Io {
            binary: binary.clone(),
            operation: "poll version check",
            source,
        })?;
        if let Some(status) = status {
            let stdout = collect_version_pipe(&stdout, &binary, started, version_timeout);
            let stderr = collect_version_pipe(&stderr, &binary, started, version_timeout);
            run.exited(
                status,
                stderr
                    .as_ref()
                    .map_or(&[], |output| output.bytes.as_slice()),
            );
            let (stdout, stderr) = (stdout?, stderr?);
            if !status.success() {
                return Err(FfprobeConfigError::Exit {
                    binary,
                    status,
                    stderr: stderr.diagnostic().trim().to_owned(),
                });
            }
            let text = String::from_utf8_lossy(&stdout.bytes);
            let first_line = text.lines().next().unwrap_or_default();
            let token_complete = !stdout.truncated
                || text
                    .strip_prefix("ffprobe version ")
                    .is_some_and(|tail| tail.trim_start().contains(char::is_whitespace));
            let Some(version) = parse_ffprobe_version(first_line).filter(|_| token_complete) else {
                return Err(FfprobeConfigError::MalformedVersion {
                    binary,
                    output: stdout.diagnostic(),
                });
            };
            return Ok(version);
        }
        if started.elapsed() >= version_timeout {
            run.failed("no answer before the time limit");
            match child.kill() {
                Ok(()) => {
                    child.wait().map_err(|source| FfprobeConfigError::Io {
                        binary: binary.clone(),
                        operation: "reap timed-out version check",
                        source,
                    })?;
                }
                Err(source) => {
                    try_reap_version_child_after_termination_failure(&binary, source, || {
                        child.try_wait().map(|status| status.map(|_status| ()))
                    })?;
                }
            }
            return Err(FfprobeConfigError::Timeout {
                binary,
                timeout: version_timeout,
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

const VERSION_OUTPUT_LIMIT: usize = 4096;

struct VersionOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

impl VersionOutput {
    fn diagnostic(&self) -> String {
        let text = String::from_utf8_lossy(&self.bytes);
        let diagnostic = bounded_error_diagnostic(&text);
        if self.truncated {
            format!("[truncated] {diagnostic}")
        } else {
            diagnostic
        }
    }
}

// Drain concurrently, retaining bounded evidence even if a descendant keeps logging.
fn drain_version_pipe<R: Read + Send + 'static>(
    stream: Option<R>,
    retain_tail: bool,
) -> std::sync::mpsc::Receiver<io::Result<VersionOutput>> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = (|| {
            let mut output = VersionOutput {
                bytes: Vec::new(),
                truncated: false,
            };
            if let Some(mut stream) = stream {
                let mut chunk = [0; VERSION_OUTPUT_LIMIT];
                loop {
                    let count = match stream.read(&mut chunk) {
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        result => result?,
                    };
                    if count == 0 {
                        break;
                    }
                    output.truncated |= output.bytes.len() + count > VERSION_OUTPUT_LIMIT;
                    if retain_tail {
                        output.bytes.extend_from_slice(&chunk[..count]);
                        let excess = output.bytes.len().saturating_sub(VERSION_OUTPUT_LIMIT);
                        output.bytes.drain(..excess);
                    } else {
                        let count = count.min(VERSION_OUTPUT_LIMIT - output.bytes.len());
                        output.bytes.extend_from_slice(&chunk[..count]);
                    }
                }
            }
            Ok(output)
        })();
        let _ = sender.send(result);
    });
    receiver
}

fn collect_version_pipe(
    receiver: &std::sync::mpsc::Receiver<io::Result<VersionOutput>>,
    binary: &Path,
    started: std::time::Instant,
    version_timeout: Duration,
) -> Result<VersionOutput, FfprobeConfigError> {
    let result = receiver.recv_timeout(version_timeout.saturating_sub(started.elapsed()));
    if started.elapsed() >= version_timeout {
        return Err(FfprobeConfigError::Timeout {
            binary: binary.to_path_buf(),
            timeout: version_timeout,
        });
    }
    match result {
        Ok(Ok(output)) => Ok(output),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(FfprobeConfigError::Timeout {
            binary: binary.to_path_buf(),
            timeout: version_timeout,
        }),
        result => Err(FfprobeConfigError::Io {
            binary: binary.to_path_buf(),
            operation: "collect version output",
            source: match result {
                Ok(Err(error)) => error,
                _ => io::Error::other("version output reader stopped"),
            },
        }),
    }
}

fn try_reap_version_child_after_termination_failure(
    binary: &Path,
    terminate_source: io::Error,
    try_reap: impl FnOnce() -> io::Result<Option<()>>,
) -> Result<(), FfprobeConfigError> {
    let _status = try_reap().map_err(|source| FfprobeConfigError::Io {
        binary: binary.to_path_buf(),
        operation: "reap timed-out version check",
        source,
    })?;
    Err(FfprobeConfigError::Io {
        binary: binary.to_path_buf(),
        operation: "terminate timed-out version check",
        source: terminate_source,
    })
}

/// Runs `command` for at most `limit` and reports it (ADR 0167).
pub(crate) async fn recorded_output(
    config: &FfprobeConfig,
    command: &mut Command,
    purpose: ToolRunPurpose,
    limit: Duration,
) -> Result<io::Result<std::process::Output>, tokio::time::error::Elapsed> {
    let run = match config.tool_runs.start(
        command.as_std(),
        purpose,
        MediaTool::Ffprobe,
        Some(config.provider_version()),
    ) {
        Ok(run) => run,
        Err(error) => return Ok(Err(error)),
    };
    let result = timeout(limit, command_output(command)).await;
    match &result {
        Ok(output) => run.output(output),
        Err(_) => run.failed(&format!("no result within {} seconds", limit.as_secs())),
    }
    result
}

async fn command_output(command: &mut Command) -> io::Result<std::process::Output> {
    command.env("VOOM_MEDIA_CALLER_PID", std::process::id().to_string());
    let mut attempts_remaining = 3;
    loop {
        attempts_remaining -= 1;
        match command.output().await {
            Err(err) if is_text_file_busy(&err) && attempts_remaining > 0 => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

fn spawn_with_retry(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    command.env("VOOM_MEDIA_CALLER_PID", std::process::id().to_string());
    let mut attempts_remaining = 3;
    loop {
        attempts_remaining -= 1;
        match command.spawn() {
            Err(err) if is_text_file_busy(&err) && attempts_remaining > 0 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn is_text_file_busy(err: &io::Error) -> bool {
    err.raw_os_error() == Some(26)
}

fn parse_ffprobe_version(line: &str) -> Option<String> {
    line.strip_prefix("ffprobe version ")
        .and_then(|tail| tail.split_whitespace().next())
        .filter(|version| !version.is_empty())
        .map(str::to_owned)
}

fn external_system_unavailable(stage: &str, message: String) -> FfprobeError {
    FfprobeError::ExternalSystemUnavailable {
        payload: serde_json::json!({
            "stage": stage,
            "message": message,
        }),
        message,
    }
}

fn worker_crash(stage: &str, message: String) -> FfprobeError {
    FfprobeError::WorkerCrash {
        payload: serde_json::json!({
            "stage": stage,
            "message": message,
        }),
        message,
    }
}

fn malformed_media(stage: &str, message: String) -> FfprobeError {
    FfprobeError::MalformedMedia {
        payload: serde_json::json!({
            "stage": stage,
            "message": message,
        }),
        message,
    }
}

pub(crate) fn malformed_worker_result(stage: &str, message: String) -> FfprobeError {
    FfprobeError::MalformedWorkerResult {
        payload: serde_json::json!({
            "stage": stage,
            "message": message,
        }),
        message,
    }
}

#[cfg(test)]
#[path = "ffprobe_test.rs"]
mod tests;
