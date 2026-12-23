//! Guarded reuse of the owner's content hash (ADRs 0120 and 0145).
//!
//! A reuse-listed scan probe compares size, mtime, ctime and file key before
//! and after ffprobe. Matching facts let it echo the owner's hash. An
//! indeterminate or unlisted filesystem takes the full recomputation path.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use time::OffsetDateTime;
use voom_core::{FileKeyFacts, HashSource, format_iso8601};
use voom_worker_protocol::{
    ObservedFileFacts, ProbeFileRequest, ProbeFileResult, ProbeFileStatus, ProbeGuard,
};

use crate::ffprobe::{FfprobeConfig, FfprobeError, run_ffprobe_json};
use crate::normalize_ffprobe_json;
use crate::observe::{modified_at, open_regular_file};

// Linux UAPI FS_EXTENT_FL: this inode uses an ext4 extent tree. Ext2 and
// ext3 share ext4's filesystem magic but use block maps.
const FS_EXTENT_FL: u32 = 0x0008_0000;

fn reuse_listed(filesystem_type: i64, inode_flags: impl FnOnce() -> Option<u32>) -> bool {
    match filesystem_type {
        libc::BTRFS_SUPER_MAGIC | libc::TMPFS_MAGIC | libc::XFS_SUPER_MAGIC => true,
        libc::EXT4_SUPER_MAGIC => inode_flags().is_some_and(|bits| bits & FS_EXTENT_FL != 0),
        _ => false,
    }
}

/// Classify the opened file. Failed or ambiguous native queries select full hashing.
pub(crate) fn on_reuse_listed_filesystem(file: impl std::os::fd::AsFd) -> bool {
    let fd = file.as_fd();
    rustix::fs::fstatfs(fd).is_ok_and(|stat| reuse_listed(stat.f_type, || inode_flags(fd)))
}

fn inode_flags(fd: std::os::fd::BorrowedFd<'_>) -> Option<u32> {
    rustix::fs::ioctl_getflags(fd)
        .ok()
        .map(|flags| flags.bits())
}

/// The stat facts the guard compares.
struct GuardFacts {
    size_bytes: u64,
    modified_at: Option<String>,
    changed_at_ns: i128,
    file_key: FileKeyFacts,
}

impl GuardFacts {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            size_bytes: metadata.len(),
            modified_at: modified_at(metadata),
            changed_at_ns: i128::from(metadata.ctime()) * 1_000_000_000
                + i128::from(metadata.ctime_nsec()),
            file_key: FileKeyFacts {
                dev: metadata.dev(),
                ino: metadata.ino(),
                nlink: metadata.nlink(),
            },
        }
    }

    fn matches(&self, request: &ProbeFileRequest, guard: &ProbeGuard) -> bool {
        request.expected.modified_at.is_some()
            && self.size_bytes == request.expected.size_bytes
            && self.modified_at == request.expected.modified_at
            && self.changed_at_ns == guard.changed_at_ns
            && self.file_key == guard.file_key
    }

    fn observed(self, request: &ProbeFileRequest) -> ObservedFileFacts {
        ObservedFileFacts {
            size_bytes: self.size_bytes,
            content_hash: request.expected.content_hash.clone(),
            modified_at: self.modified_at,
            local_file_key: None,
        }
    }
}

/// Probe under the reuse guard, or return `None` when the file is not
/// eligible for reuse.
///
/// # Errors
///
/// A guard difference before or after ffprobe is `ArtifactChecksumMismatch`
/// with a stage-only payload; open and ffprobe failures are as for an
/// unguarded probe.
pub(crate) async fn probe_reused(
    request: &ProbeFileRequest,
    guard: &ProbeGuard,
    config: &FfprobeConfig,
) -> Result<Option<ProbeFileResult>, FfprobeError> {
    let path = Path::new(&request.path);
    let (file, metadata) = open_regular_file(path).await?;
    if !on_reuse_listed_filesystem(&file) {
        return Ok(None);
    }
    let pre_probe = GuardFacts::from_metadata(&metadata);
    if !pre_probe.matches(request, guard) {
        return Err(guard_mismatch("pre_probe_guard"));
    }
    drop(file);

    let raw = run_ffprobe_json(path, config).await?;
    let probed_at = format_iso8601(OffsetDateTime::now_utc());
    let snapshot = normalize_ffprobe_json(raw, config.provider_version(), &probed_at)
        .map_err(FfprobeError::from)?;

    // Re-open by path so a file renamed over it during ffprobe fails the
    // file-key comparison instead of passing on the old descriptor.
    let (_file, metadata) = open_regular_file(path).await?;
    let post_probe = GuardFacts::from_metadata(&metadata);
    if !post_probe.matches(request, guard) {
        return Err(guard_mismatch("post_probe_guard"));
    }

    Ok(Some(ProbeFileResult {
        status: ProbeFileStatus::Probed,
        provider: "ffprobe".to_owned(),
        provider_version: config.provider_version().to_owned(),
        pre_probe: pre_probe.observed(request),
        post_probe: post_probe.observed(request),
        snapshot,
        hash_source: Some(HashSource::Reused),
    }))
}

/// Fact-free by contract: no stat value, filesystem type or path.
fn guard_mismatch(stage: &str) -> FfprobeError {
    FfprobeError::ArtifactChecksumMismatch {
        payload: serde_json::json!({ "stage": stage }),
        message: format!("{stage}: file facts differ from the reuse guard; no facts published"),
    }
}

#[cfg(test)]
#[path = "guard_test.rs"]
mod tests;
