//! Shared startup parsing for worker binaries.

use std::env::VarError;
use std::fmt::Display;
use std::net::{AddrParseError, SocketAddr};
use std::num::ParseIntError;
use std::time::Duration;

use secrecy::SecretString;
use thiserror::Error;
use voom_core::WorkerId;

use crate::{ProtocolError, ServerHandle, ServerRunning, WorkerCredentials};

pub const DEFAULT_WORKER_BIND: &str = "127.0.0.1:0";
pub const WORKER_BIND_ENV: &str = "VOOM_WORKER_BIND";
pub const WORKER_EPOCH_ENV: &str = "VOOM_WORKER_EPOCH";
pub const WORKER_ID_ENV: &str = "VOOM_WORKER_ID";
pub const WORKER_SECRET_ENV: &str = "VOOM_WORKER_SECRET";
/// How many jobs the supervisor may run at the same time on this machine.
pub const PARALLEL_JOBS_ENV: &str = "VOOM_PARALLEL_JOBS";
/// Deadline for the ffprobe worker's dependency version probe.
pub const FFPROBE_VERSION_TIMEOUT: Duration = Duration::from_secs(4);
/// Allowance around the version probe for worker startup, scheduling, and binding.
pub const FFPROBE_STARTUP_COORDINATION_SECONDS: u64 = 5;
/// Supervisor deadline for a bundled ffprobe worker to advertise readiness.
pub const FFPROBE_STARTUP_TIMEOUT: Duration =
    Duration::from_secs(FFPROBE_VERSION_TIMEOUT.as_secs() + FFPROBE_STARTUP_COORDINATION_SECONDS);

/// Selects the timeout contract of one media dependency, independently per worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaToolProfile {
    #[default]
    Native,
    Container,
}

pub const FFMPEG_PROFILE_ENV: &str = "VOOM_FFMPEG_PROFILE";
pub const FFPROBE_PROFILE_ENV: &str = "VOOM_FFPROBE_PROFILE";
/// Launcher setup/cleanup/launch allowance (60s) plus a short media command (30s).
/// Pinned against containers/ffmpeg/runtime.py by its relationship test.
pub const CONTAINER_MEDIA_COMMAND_TIMEOUT: Duration = Duration::from_secs(90);

impl MediaToolProfile {
    pub fn parse(
        value: Option<&std::ffi::OsStr>,
        name: &'static str,
    ) -> Result<Self, WorkerStartupError> {
        let Some(value) = value else {
            return Ok(Self::Native);
        };
        let value = value
            .to_str()
            .ok_or(WorkerStartupError::InvalidUnicodeEnv { name })?;
        match value {
            "native" => Ok(Self::Native),
            "container" => Ok(Self::Container),
            _ => Err(WorkerStartupError::dependency(format!(
                "{name} must be native or container"
            ))),
        }
    }

    pub fn from_env(name: &'static str) -> Result<Self, WorkerStartupError> {
        Self::parse(std::env::var_os(name).as_deref(), name)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Container => "container",
        }
    }

    #[must_use]
    pub const fn command_timeout(self, native: Duration) -> Duration {
        match self {
            Self::Native => native,
            Self::Container => CONTAINER_MEDIA_COMMAND_TIMEOUT,
        }
    }
}

/// Container-selected startup encloses four `FFmpeg` probes, the quality metric tests, which run
/// at the same time, and one ffprobe probe.
/// Keep the native-only caller's existing readiness contract intact.
#[must_use]
pub const fn ffmpeg_startup_timeout(
    ffmpeg: MediaToolProfile,
    ffprobe: MediaToolProfile,
    native: Duration,
) -> Duration {
    if matches!(
        (ffmpeg, ffprobe),
        (MediaToolProfile::Native, MediaToolProfile::Native)
    ) {
        return native;
    }
    Duration::from_secs(
        5 * ffmpeg
            .command_timeout(crate::VIDEOTOOLBOX_PROBE_TIMEOUT)
            .as_secs()
            + ffprobe
                .command_timeout(crate::VIDEOTOOLBOX_PROBE_TIMEOUT)
                .as_secs()
            + FFPROBE_STARTUP_COORDINATION_SECONDS,
    )
}

#[must_use]
pub const fn ffprobe_startup_timeout(profile: MediaToolProfile, native: Duration) -> Duration {
    match profile {
        MediaToolProfile::Native => native,
        MediaToolProfile::Container => Duration::from_secs(
            CONTAINER_MEDIA_COMMAND_TIMEOUT.as_secs() + FFPROBE_STARTUP_COORDINATION_SECONDS,
        ),
    }
}

#[derive(Debug, Error)]
pub enum WorkerStartupError {
    #[error("{name} not set")]
    MissingEnv { name: &'static str },
    #[error("{name} contains non-unicode data")]
    InvalidUnicodeEnv { name: &'static str },
    #[error("{name} parse failed for value {value:?}: {source}")]
    InvalidIntegerEnv {
        name: &'static str,
        value: String,
        #[source]
        source: ParseIntError,
    },
    #[error("{name} parse failed for value {value:?}: {source}")]
    InvalidBindAddress {
        name: &'static str,
        value: String,
        #[source]
        source: AddrParseError,
    },
    #[error("worker bind failed for {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("{operation}: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("worker server failed: {source}")]
    Server {
        #[source]
        source: ProtocolError,
    },
    #[error("{detail}")]
    Dependency { detail: String },
    #[error("unknown worker provider binary {binary_name}")]
    UnknownProvider { binary_name: String },
}

impl WorkerStartupError {
    #[must_use]
    pub fn bind(addr: SocketAddr, source: std::io::Error) -> Self {
        Self::Bind { addr, source }
    }

    #[must_use]
    pub fn dependency(error: impl Display) -> Self {
        Self::Dependency {
            detail: error.to_string(),
        }
    }

    #[must_use]
    pub fn io(operation: &'static str, source: std::io::Error) -> Self {
        Self::Io { operation, source }
    }

    #[must_use]
    pub fn server(source: ProtocolError) -> Self {
        Self::Server { source }
    }

    #[must_use]
    pub fn unknown_provider(binary_name: &str) -> Self {
        Self::UnknownProvider {
            binary_name: binary_name.to_owned(),
        }
    }
}

pub fn load_worker_credentials_from_env() -> Result<WorkerCredentials, WorkerStartupError> {
    let secret = required_env(WORKER_SECRET_ENV)?;
    let worker_id = parse_integer_env(WORKER_ID_ENV, required_env(WORKER_ID_ENV)?)?;
    let worker_epoch = parse_integer_env(WORKER_EPOCH_ENV, required_env(WORKER_EPOCH_ENV)?)?;
    Ok(WorkerCredentials {
        worker_id: WorkerId(worker_id),
        worker_epoch,
        secret: SecretString::from(secret),
    })
}

pub fn load_worker_bind_addr_from_env() -> Result<SocketAddr, WorkerStartupError> {
    let value = optional_env(WORKER_BIND_ENV)?.unwrap_or_else(|| DEFAULT_WORKER_BIND.to_owned());
    parse_bind_addr(WORKER_BIND_ENV, value)
}

pub async fn serve_worker_http(
    server: &impl ServerHandle,
    bind: SocketAddr,
) -> Result<ServerRunning, WorkerStartupError> {
    server.serve(bind).await.map_err(WorkerStartupError::server)
}

fn required_env(name: &'static str) -> Result<String, WorkerStartupError> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(VarError::NotPresent) => Err(WorkerStartupError::MissingEnv { name }),
        Err(VarError::NotUnicode(_)) => Err(WorkerStartupError::InvalidUnicodeEnv { name }),
    }
}

fn optional_env(name: &'static str) -> Result<Option<String>, WorkerStartupError> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(WorkerStartupError::InvalidUnicodeEnv { name }),
    }
}

fn parse_integer_env(name: &'static str, value: String) -> Result<u64, WorkerStartupError> {
    value
        .parse::<u64>()
        .map_err(|source| WorkerStartupError::InvalidIntegerEnv {
            name,
            value,
            source,
        })
}

fn parse_bind_addr(name: &'static str, value: String) -> Result<SocketAddr, WorkerStartupError> {
    value
        .parse::<SocketAddr>()
        .map_err(|source| WorkerStartupError::InvalidBindAddress {
            name,
            value,
            source,
        })
}

#[cfg(test)]
#[path = "startup_test.rs"]
mod tests;
