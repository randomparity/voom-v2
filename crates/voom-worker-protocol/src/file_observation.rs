//! Shared regular-file observation for workers: stat without following
//! symlinks, open with `O_NOFOLLOW`, hash with blake3, and detect metadata
//! drift between the opening stat and the post-hash stat.

use std::fmt::Display;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use time::OffsetDateTime;
use tokio::io::AsyncReadExt;
use voom_core::format_iso8601;

use crate::ObservedFileFacts;

const HASH_CHUNK_BYTES: usize = 1024 * 1024;

/// Why a file could not be observed. Workers map this into their own error
/// types so each keeps its operator-visible messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileObservationError {
    /// The path could not be read as a regular file; the message already names
    /// the path (`artifact path <path>: <cause>`).
    Unavailable(String),
    /// Size or modification time changed while the file was being hashed.
    ChangedWhileReading,
}

/// Stat, open, hash, and re-stat `path`, refusing symlinks and non-regular files.
pub async fn observe_file_facts(path: &Path) -> Result<ObservedFileFacts, FileObservationError> {
    observe_file_facts_counted(path, &AtomicU64::new(0)).await
}

/// [`observe_file_facts`] that adds the bytes it reads to `bytes_read` meanwhile, so that the
/// caller sees a read that hangs.
pub async fn observe_file_facts_counted(
    path: &Path,
    bytes_read: &AtomicU64,
) -> Result<ObservedFileFacts, FileObservationError> {
    let (mut file, metadata) = open_regular_file(path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; HASH_CHUNK_BYTES];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|err| unavailable(path, err))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        bytes_read.fetch_add(read as u64, Ordering::Relaxed);
    }
    let final_metadata = file
        .metadata()
        .await
        .map_err(|err| unavailable(path, err))?;
    if metadata_changed(&metadata, &final_metadata) {
        return Err(FileObservationError::ChangedWhileReading);
    }

    Ok(ObservedFileFacts {
        size_bytes: metadata.len(),
        content_hash: format!("blake3:{}", hasher.finalize().to_hex()),
        modified_at: modified_at(&metadata),
        local_file_key: None,
    })
}

/// Open `path` as a regular file and return it with its opened-descriptor
/// metadata.
///
/// Do not follow symlinks: `symlink_metadata` rejects a symlink up front, and
/// the open uses `O_NOFOLLOW` so a symlink swapped in after the stat is also
/// refused.
pub async fn open_regular_file(
    path: &Path,
) -> Result<(tokio::fs::File, std::fs::Metadata), FileObservationError> {
    let path_metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|err| unavailable(path, err))?;
    if !path_metadata.is_file() {
        return Err(not_regular(path));
    }

    let file = open_no_follow(path).await?;
    let metadata = file
        .metadata()
        .await
        .map_err(|err| unavailable(path, err))?;
    if !metadata.is_file() {
        return Err(not_regular(path));
    }
    Ok((file, metadata))
}

/// RFC 3339 modification time, or `None` when the platform cannot report one.
#[must_use]
pub fn modified_at(metadata: &std::fs::Metadata) -> Option<String> {
    let modified = metadata.modified().ok()?;
    Some(format_iso8601(OffsetDateTime::from(modified)))
}

#[cfg(unix)]
async fn open_no_follow(path: &Path) -> Result<tokio::fs::File, FileObservationError> {
    use std::os::unix::fs::OpenOptionsExt;

    let path = path.to_owned();
    let open_path = path.clone();
    let std_file = tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(open_path)
    })
    .await
    .map_err(|err| unavailable(&path, err))?
    .map_err(|err| unavailable(&path, err))?;

    Ok(tokio::fs::File::from_std(std_file))
}

#[cfg(not(unix))]
async fn open_no_follow(path: &Path) -> Result<tokio::fs::File, FileObservationError> {
    tokio::fs::File::open(path)
        .await
        .map_err(|err| unavailable(path, err))
}

pub(crate) fn unavailable(path: &Path, err: impl Display) -> FileObservationError {
    FileObservationError::Unavailable(format!("artifact path {}: {err}", path.display()))
}

fn not_regular(path: &Path) -> FileObservationError {
    FileObservationError::Unavailable(format!(
        "artifact path {} is not a regular file",
        path.display()
    ))
}

fn metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.len() != after.len() || before.modified().ok() != after.modified().ok()
}

#[cfg(test)]
#[path = "file_observation_test.rs"]
mod tests;
