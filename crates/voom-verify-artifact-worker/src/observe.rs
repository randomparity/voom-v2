use std::fmt::{Display, Formatter};
use std::path::Path;

use voom_worker_protocol::ObservedFileFacts;
use voom_worker_protocol::file_observation::{self, FileObservationError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObserveError {
    ArtifactUnavailable(String),
    ArtifactChecksumMismatch(String),
}

impl Display for ObserveError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ArtifactUnavailable(message) => {
                write!(f, "artifact unavailable: {message}")
            }
            Self::ArtifactChecksumMismatch(message) => {
                write!(f, "artifact checksum mismatch: {message}")
            }
        }
    }
}

impl std::error::Error for ObserveError {}

/// Observe `path` through the shared worker file observation, mapping its
/// errors onto this worker's operator-visible messages.
pub async fn observe_file_facts(path: &Path) -> Result<ObservedFileFacts, ObserveError> {
    file_observation::observe_file_facts(path)
        .await
        .map_err(observe_error)
}

pub(crate) fn observe_error(err: FileObservationError) -> ObserveError {
    match err {
        FileObservationError::Unavailable(message) => ObserveError::ArtifactUnavailable(message),
        FileObservationError::ChangedWhileReading => ObserveError::ArtifactChecksumMismatch(
            "artifact changed while verification was reading it".to_owned(),
        ),
    }
}

#[cfg(test)]
#[path = "observe_test.rs"]
mod tests;
