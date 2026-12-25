//! Storage space during a run: due held files are deleted, and no new file is started on a storage
//! root that is nearly full (ADR 0185).

use std::path::Path;

use voom_core::{JobId, StorageRootId, VoomError};
use voom_store::repo::library::library_roots::LibraryRoot;

use super::PhaseLoopInputs;
use crate::ControlPlane;
use crate::artifact::fs::canonical_missing_promotion_path;
use crate::cases::media::held_files::LowStorage;

/// A held file that could not be deleted is tried again by a run after this time.
const DELETION_RETRY: time::Duration = time::Duration::days(1);
const SPACE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

impl ControlPlane {
    /// The storage roots that a run writes its results to.
    pub(super) async fn storage_roots_of_run(
        &self,
        inputs: &PhaseLoopInputs,
    ) -> Result<Vec<StorageRootId>, VoomError> {
        let versions = inputs.files.iter().map(|file| file.version_id).collect();
        let mut roots = self.roots_of_originals(&versions).await?.all;
        if let Some(output_dir) = &inputs.options.output_dir {
            let all = self.libraries().list_library_roots(None).await?;
            let root = root_of_folder(&all, output_dir).await;
            roots.extend(root.filter(|root| !roots.contains(root)));
        }
        Ok(roots)
    }

    /// Whether more files can be started. `false` when storage is low and active files have to
    /// end first. Without any, waits for deletions that are under way.
    ///
    /// # Errors
    /// Returns [`VoomError::PolicyExecution`] when storage is low and nothing is about to free any.
    pub(super) async fn has_space_for_more_files(
        &self,
        job: JobId,
        roots: &[StorageRootId],
        is_any_active: bool,
        files_left: usize,
    ) -> Result<bool, VoomError> {
        self.request_due_deletions(DELETION_RETRY).await?;
        while let Some(low) = self.low_storage(roots).await? {
            if is_any_active {
                return Ok(false);
            }
            if !low.is_being_freed {
                return Err(self.storage_is_low(low, job, files_left).await?);
            }
            if let Some(stopped) = self.file_window_job_error(job).await? {
                return Err(stopped);
            }
            tokio::time::sleep(SPACE_POLL_INTERVAL).await;
        }
        Ok(true)
    }

    async fn storage_is_low(
        &self,
        low: LowStorage,
        job: JobId,
        files_left: usize,
    ) -> Result<VoomError, VoomError> {
        let root = self.libraries().get_library_root(low.root).await?;
        let folder = root.map_or_else(String::new, |root| format!(" ({})", root.display_locator));
        Ok(VoomError::PolicyExecution(format!(
            "storage root {}{folder} has {} of {} GB free, less than 5 %, so {files_left} files \
             were not started; held files take {} GB of it. `voom original purge` deletes those \
             whose holding time is over, and a shorter holding time makes more of them due. Free \
             some space, then go on with `--resume-job-id {job}`",
            low.root,
            gigabytes(low.space.free_bytes),
            gigabytes(low.space.total_bytes),
            gigabytes(low.held.bytes),
        )))
    }
}

/// With one decimal, rounded down.
fn gigabytes(bytes: u64) -> String {
    let tenths = bytes / 100_000_000;
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// The root of a folder that may be named by a relative path or through a link, and that may not
/// exist yet.
async fn root_of_folder(roots: &[LibraryRoot], folder: &Path) -> Option<StorageRootId> {
    let absolute = std::path::absolute(folder).ok()?;
    let real = canonical_missing_promotion_path(&absolute).await;
    real.ok()
        .flatten()
        .and_then(|real| root_of_path(roots, &real))
        .or_else(|| root_of_path(roots, &absolute))
}

/// The innermost root that has the path.
fn root_of_path(roots: &[LibraryRoot], path: &Path) -> Option<StorageRootId> {
    roots
        .iter()
        .filter(|root| path.starts_with(root.provider_locator.as_str()))
        .max_by_key(|root| {
            Path::new(root.provider_locator.as_str())
                .components()
                .count()
        })
        .map(|root| root.id)
}

#[cfg(test)]
#[path = "space_test.rs"]
mod tests;
