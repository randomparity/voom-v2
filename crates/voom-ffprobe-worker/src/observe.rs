use std::path::Path;

use voom_worker_protocol::ObservedFileFacts;
use voom_worker_protocol::file_observation::{self, FileObservationError};

#[cfg(target_os = "linux")]
pub(crate) use voom_worker_protocol::file_observation::modified_at;

use crate::WorkerError;

pub async fn observe_file_facts(path: &Path) -> Result<ObservedFileFacts, WorkerError> {
    file_observation::observe_file_facts(path)
        .await
        .map_err(|err| worker_error(path, err))
}

#[cfg(target_os = "linux")]
/// Open `path` as a regular file (no symlink following) and return it with its
/// opened-descriptor metadata.
pub(crate) async fn open_regular_file(
    path: &Path,
) -> Result<(tokio::fs::File, std::fs::Metadata), WorkerError> {
    file_observation::open_regular_file(path)
        .await
        .map_err(|err| worker_error(path, err))
}

fn worker_error(path: &Path, err: FileObservationError) -> WorkerError {
    match err {
        FileObservationError::Unavailable(message) => WorkerError::ArtifactUnavailable(message),
        FileObservationError::ChangedWhileReading => {
            WorkerError::ArtifactChecksumMismatch(format!(
                "artifact path {} changed while ffprobe worker was reading it",
                path.display()
            ))
        }
    }
}

#[cfg(test)]
#[path = "observe_test.rs"]
mod tests;
