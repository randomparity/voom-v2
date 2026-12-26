use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::Duration,
};

use voom_worker_protocol::{MediaTool, ToolRunPurpose, ToolRunRecorder, startup_recorder};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvmergeConfig {
    pub command: PathBuf,
    pub provider_version: String,
    pub timeout: Duration,
    /// `mkvmerge` gets the time limit again for every so many bytes of its source.
    pub(crate) bytes_per_timeout: u64,
    pub(crate) tool_runs: ToolRunRecorder,
}

/// With two hours, enough for storage that reads and writes 1.1 MB per second at the same time.
const BYTES_PER_TIMEOUT: u64 = 8_000_000_000;

impl MkvmergeConfig {
    #[must_use]
    pub fn new(command: PathBuf, provider_version: String, timeout: Duration) -> Self {
        Self {
            command,
            provider_version,
            timeout,
            bytes_per_timeout: BYTES_PER_TIMEOUT,
            tool_runs: ToolRunRecorder::default(),
        }
    }

    /// The config for work on a file of this size.
    #[must_use]
    pub(crate) fn for_size(&self, bytes: u64) -> Self {
        let times = bytes.div_ceil(self.bytes_per_timeout).max(1);
        Self {
            timeout: self
                .timeout
                .saturating_mul(u32::try_from(times).unwrap_or(u32::MAX)),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn for_tests() -> Self {
        Self {
            command: PathBuf::from("mkvmerge"),
            provider_version: "mkvmerge v80.0 ('Roundabout') 64-bit".to_owned(),
            timeout: Duration::from_secs(5),
            bytes_per_timeout: BYTES_PER_TIMEOUT,
            tool_runs: ToolRunRecorder::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvmergeVersion {
    pub major: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum MkvtoolnixError {
    #[error("mkvmerge preflight failed: {0}")]
    Preflight(String),
    #[error("mkvmerge failed: {0}")]
    MkvmergeFailed(String),
    #[error("mkvmerge identify failed: {0}")]
    IdentifyFailed(String),
    /// The system ended `mkvmerge` by a signal.
    #[error("{0}")]
    Crashed(String),
    #[error("output facts mismatch: {0}")]
    OutputFactsMismatch(String),
    #[error("mkvmerge config invalid: {0}")]
    ConfigInvalid(String),
}

pub const MKVMERGE_BIN_ENV: &str = "VOOM_MKVMERGE_BIN";
/// mkvmerge converts its arguments and output through the locale's charset. The node agent
/// starts workers with a cleared environment; without a UTF-8 locale mkvmerge truncates identify
/// JSON at the first non-ASCII character (still exiting 0) and cannot open non-ASCII paths, so
/// every mkvmerge child runs with this locale whatever the worker inherited.
pub(crate) const MKVMERGE_LOCALE_ENV: &str = "LC_ALL";
pub(crate) const MKVMERGE_LOCALE: &str = "C.UTF-8";
const DEFAULT_MKVMERGE_BIN: &str = "mkvmerge";
const MINIMUM_MKVMERGE_MAJOR: u32 = 80;

pub fn preflight_from_process_env() -> Result<MkvmergeConfig, MkvtoolnixError> {
    let command =
        std::env::var_os(MKVMERGE_BIN_ENV).unwrap_or_else(|| OsString::from(DEFAULT_MKVMERGE_BIN));
    let command = resolve_binary(&command);
    preflight_mkvmerge(&command)
}

pub fn preflight_mkvmerge(command: &Path) -> Result<MkvmergeConfig, MkvtoolnixError> {
    require_executable_file(command)?;
    let provider_version = first_output_line(
        "mkvmerge --version",
        command_output(
            Command::new(command)
                .env(MKVMERGE_LOCALE_ENV, MKVMERGE_LOCALE)
                .arg("--version"),
        ),
    )?;
    let _version = parse_mkvmerge_version(&provider_version)?;
    Ok(MkvmergeConfig::new(
        command.to_owned(),
        provider_version,
        crate::mkvmerge::DEFAULT_PROCESS_TIMEOUT,
    ))
}

pub fn parse_mkvmerge_version(output: &str) -> Result<MkvmergeVersion, MkvtoolnixError> {
    let version_token = output
        .split_whitespace()
        .find(|part| part.strip_prefix('v').is_some_and(|rest| !rest.is_empty()))
        .ok_or_else(|| MkvtoolnixError::Preflight("mkvmerge version not found".to_owned()))?;
    let major_text = version_token
        .trim_start_matches('v')
        .split('.')
        .next()
        .unwrap_or_default();
    let major = major_text
        .parse::<u32>()
        .map_err(|err| MkvtoolnixError::Preflight(format!("invalid mkvmerge version: {err}")))?;
    if major < MINIMUM_MKVMERGE_MAJOR {
        return Err(MkvtoolnixError::Preflight(format!(
            "unsupported mkvmerge version v{major}; need v{MINIMUM_MKVMERGE_MAJOR} or newer"
        )));
    }
    Ok(MkvmergeVersion { major })
}

fn resolve_binary(binary: &OsStr) -> PathBuf {
    let path = PathBuf::from(binary);
    if path.components().count() > 1 {
        return path;
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return path;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(&path);
        if is_executable_file(&candidate) {
            return candidate;
        }
    }
    path
}

fn require_executable_file(path: &Path) -> Result<(), MkvtoolnixError> {
    if !is_executable_file(path) {
        return Err(MkvtoolnixError::Preflight(format!(
            "mkvmerge binary is missing or not executable: {}",
            path.display()
        )));
    }
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && is_executable_metadata(&metadata)
}

#[cfg(unix)]
fn is_executable_metadata(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable_metadata(_metadata: &std::fs::Metadata) -> bool {
    true
}

fn first_output_line(
    command_name: &str,
    output: std::io::Result<std::process::Output>,
) -> Result<String, MkvtoolnixError> {
    command_text(command_name, output)?
        .lines()
        .next()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| MkvtoolnixError::Preflight(format!("{command_name} produced no output")))
}

fn command_text(
    command_name: &str,
    output: std::io::Result<std::process::Output>,
) -> Result<String, MkvtoolnixError> {
    let output = output.map_err(|err| {
        MkvtoolnixError::Preflight(format!("{command_name} failed to start: {err}"))
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = format!("{stdout}{stderr}");
    if output.status.success() {
        Ok(text)
    } else {
        Err(MkvtoolnixError::Preflight(format!(
            "{command_name} exited with status {}: {}",
            output
                .status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
            text.trim()
        )))
    }
}

fn command_output(command: &mut Command) -> io::Result<Output> {
    let run = startup_recorder().start(
        command,
        ToolRunPurpose::StartupCheck,
        MediaTool::Mkvmerge,
        None,
    )?;
    let output = output_with_retry(command);
    run.output(&output);
    output
}

fn output_with_retry(command: &mut Command) -> io::Result<Output> {
    let mut attempts_remaining = 3;
    loop {
        attempts_remaining -= 1;
        match command.output() {
            Err(err) if is_text_file_busy(&err) && attempts_remaining > 0 => {
                thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn is_text_file_busy(err: &io::Error) -> bool {
    err.raw_os_error() == Some(26)
}

#[cfg(test)]
#[path = "preflight_test.rs"]
mod tests;
