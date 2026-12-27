//! Requests to move or delete files, awaited to their end: for commands, and for the files of a run
//! (ADR 0184, ADR 0185).

use serde::Serialize;
use voom_core::ids::OriginalSwapId;
use voom_core::{FileAssetId, FileVersionId, JobId, StorageRootId, VoomError};
use voom_store::repo::execution::jobs::JobState;
use voom_store::tx::begin_read_only;
use voom_worker_protocol::CheckFinishedFileResult;

use super::check_original::OriginalCheckState;
use super::original_swaps::{OriginalSwapInfo, ReplacementRequested, RootedPath};
use crate::ControlPlane;

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginalMove {
    Replace,
    Undo,
}

/// What became of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovedOriginal {
    pub path: String,
    /// Absent when the files were not touched.
    pub replacement: Option<OriginalSwapInfo>,
    pub error: Option<MoveError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoveError {
    pub code: &'static str,
    pub message: String,
}

impl MovedOriginal {
    fn new(path: String, moved: Result<OriginalSwapInfo, VoomError>, action: OriginalMove) -> Self {
        let (replacement, error) = match moved {
            Ok(info) => {
                let error = info.not_done(action);
                (Some(info), error)
            }
            Err(error) => (None, Some(error)),
        };
        Self {
            path,
            replacement,
            error: error.map(|error| MoveError {
                code: error.code(),
                message: error.to_string(),
            }),
        }
    }
}

impl OriginalSwapInfo {
    /// Why the files are not where `action` wants them, now that nothing moves any more.
    #[must_use]
    pub fn not_done(&self, action: OriginalMove) -> Option<VoomError> {
        let done = match action {
            OriginalMove::Replace => "held",
            OriginalMove::Undo => "undone",
        };
        // An undo that changed nothing leaves its reason with the held original.
        if self.state == done && self.reason.is_none() {
            return None;
        }
        let reason = self.reason.as_deref().unwrap_or("no reason was recorded");
        Some(VoomError::ArtifactUnavailable(if self.stuck {
            format!(
                "the files were left half way, none is lost: {reason}; put this right and repeat \
                 the command, or undo the replacement"
            )
        } else {
            format!("no file was changed: {reason}")
        }))
    }
}

impl ControlPlane {
    /// The result of a check when it has one. Waits without a limit: other work of the node can be
    /// first, and a long film takes minutes.
    ///
    /// # Errors
    /// Returns [`VoomError::ArtifactUnavailable`] when the files could not be compared, and
    /// database errors.
    pub async fn finished_original_check(
        &self,
        record: u64,
    ) -> Result<CheckFinishedFileResult, VoomError> {
        loop {
            match self.original_check(record).await? {
                OriginalCheckState::Unfinished => tokio::time::sleep(POLL_INTERVAL).await,
                OriginalCheckState::Finished(result) => return Ok(result),
                OriginalCheckState::Failed(reason) => {
                    return Err(VoomError::ArtifactUnavailable(format!(
                        "the files could not be compared: {reason}"
                    )));
                }
            }
        }
    }

    /// Replace an original or put it back, and wait until its files are at rest.
    ///
    /// # Errors
    /// Returns the errors of [`Self::request_original_replacement`],
    /// [`Self::replace_checked_original`] and [`Self::request_original_undo`].
    pub async fn move_original(
        &self,
        path: &str,
        root: Option<StorageRootId>,
        action: OriginalMove,
    ) -> Result<OriginalSwapInfo, VoomError> {
        let requested = self.request_move(path, root, action).await?;
        self.finished_move(requested).await
    }

    /// [`Self::move_original`] for many files. One file's failure does not stop the others.
    pub async fn move_originals(
        &self,
        files: Vec<RootedPath>,
        action: OriginalMove,
    ) -> Vec<MovedOriginal> {
        // Checks take long and the node runs as many at once as its limits allow, so all are
        // requested before the first is awaited.
        let mut requested = Vec::with_capacity(files.len());
        for (path, root) in files {
            let request = self.request_move(&path, Some(root), action).await;
            requested.push((path, request));
        }
        let mut moved = Vec::with_capacity(requested.len());
        for (path, request) in requested {
            let info = match request {
                Ok(requested) => self.finished_move(requested).await,
                Err(error) => Err(error),
            };
            moved.push(MovedOriginal::new(path, info, action));
        }
        moved
    }

    async fn request_move(
        &self,
        path: &str,
        root: Option<StorageRootId>,
        action: OriginalMove,
    ) -> Result<ReplacementRequested, VoomError> {
        match action {
            OriginalMove::Replace => self.request_original_replacement(path, root).await,
            OriginalMove::Undo => self
                .request_original_undo(path, root)
                .await
                .map(ReplacementRequested::Swap),
        }
    }

    /// Waits for the check, has the original replaced when the converted file passed it, and waits
    /// for the files.
    async fn finished_move(
        &self,
        requested: ReplacementRequested,
    ) -> Result<OriginalSwapInfo, VoomError> {
        let id = match requested {
            ReplacementRequested::Swap(id) => id,
            ReplacementRequested::Check(check) => {
                self.finished_original_check(check.record).await?;
                self.replace_checked_original(check.record).await?
            }
        };
        self.swap_at_rest(id).await
    }

    async fn swap_at_rest(&self, id: OriginalSwapId) -> Result<OriginalSwapInfo, VoomError> {
        loop {
            let info = self.original_swap(id).await?;
            let is_moving = matches!(info.state, "replacing" | "undoing" | "deleting");
            if info.stuck || !(is_moving || info.deletion_requested) {
                return Ok(info);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Delete every held file whose holding time is over, and wait for the end of it. A file that
    /// stays has the reason.
    ///
    /// # Errors
    /// Returns database errors.
    pub async fn purge_held_files(&self) -> Result<Vec<OriginalSwapInfo>, VoomError> {
        let mut files = Vec::new();
        for id in self.request_due_deletions(time::Duration::ZERO).await? {
            files.push(self.swap_at_rest(id).await?);
        }
        Ok(files)
    }

    /// Whether [`Self::replace_original_in_run`] would replace an original.
    pub(crate) async fn can_replace_original(
        &self,
        asset: FileAssetId,
        made: &[FileVersionId],
    ) -> Result<bool, VoomError> {
        let mut tx = begin_read_only(&self.pool, "file to replace").await?;
        let file = self
            .file_to_replace_in_tx(&mut tx, asset, Some(made))
            .await?;
        Ok(file.is_some())
    }

    /// Replace the original of a file that a run has finished by the converted file that it `made`.
    /// `None` when the newest converted file is not from this run, or the original was replaced
    /// before.
    pub(crate) async fn replace_original_in_run(
        &self,
        job: JobId,
        asset: FileAssetId,
        made: &[FileVersionId],
    ) -> Result<Option<MovedOriginal>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "file to replace").await?;
        let file = self
            .file_to_replace_in_tx(&mut tx, asset, Some(made))
            .await?;
        drop(tx);
        let Some((path, root)) = file else {
            return Ok(None);
        };
        let action = OriginalMove::Replace;
        let moved = tokio::select! {
            moved = self.move_original(&path, Some(root), action) => moved,
            stopped = self.job_stopped(job) => Err(stopped),
        };
        Ok(Some(MovedOriginal::new(path, moved, action)))
    }

    /// Returns when the job is not open any more, or cannot be read.
    async fn job_stopped(&self, job: JobId) -> VoomError {
        loop {
            match self.jobs().get(job).await {
                Ok(Some(found)) if found.state == JobState::Open => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                Ok(_) => {
                    return VoomError::UserCancellation(format!(
                        "job {job} ended before the original was replaced; `voom original replace \
                         --job {job}` goes on with it"
                    ));
                }
                Err(error) => return error,
            }
        }
    }
}
