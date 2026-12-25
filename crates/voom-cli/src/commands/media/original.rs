use std::io;
use std::time::Duration;

use serde::Serialize;
use voom_control_plane::ControlPlane;
use voom_control_plane::file::{
    CheckFinishedFileResult, OriginalCheckRequested, OriginalCheckState, OriginalSwapInfo,
    ReplacementRequested, RootedPath,
};
use voom_core::ids::OriginalSwapId;
use voom_core::{JobId, StorageRootId, VoomError};

use crate::cli::{OriginalCommand, OriginalSelection};
use crate::commands::common::{emit_voom_error, open_control_plane};
use crate::envelope::{Local, emit_err_with_data_and_warnings, emit_ok};

const COMMAND: &str = "original";
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Serialize)]
struct CheckData {
    passed: bool,
    #[serde(flatten)]
    requested: OriginalCheckRequested,
    result: CheckFinishedFileResult,
}

#[derive(Debug, Serialize)]
struct ListData {
    replacements: Vec<OriginalSwapInfo>,
}

#[derive(Debug, Serialize)]
struct JobData {
    /// How many files were moved.
    done: usize,
    not_done: usize,
    files: Vec<JobFile>,
}

#[derive(Debug, Serialize)]
struct JobFile {
    path: String,
    /// Absent when the files were not touched.
    replacement: Option<OriginalSwapInfo>,
    error: Option<FileError>,
}

#[derive(Debug, Serialize)]
struct FileError {
    code: &'static str,
    message: String,
}

#[derive(Debug, Clone, Copy)]
enum Move {
    Replace,
    Undo,
}

pub async fn run(database_url: &str, local: Local, command: OriginalCommand) -> io::Result<i32> {
    let cp = match open_control_plane(COMMAND, database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    match command {
        OriginalCommand::Check {
            path,
            root,
            no_wait,
        } => {
            let path = absolute(path)?;
            match cp
                .request_original_check(&path, root.map(StorageRootId))
                .await
            {
                Ok(requested) if no_wait => {
                    emit_ok(COMMAND, requested, Some(local), Vec::new()).map(|()| 0)
                }
                Ok(requested) => check(&cp, local, requested).await,
                Err(err) => emit_voom_error(COMMAND, &err, local),
            }
        }
        OriginalCommand::Replace(selection) => {
            move_selected(&cp, local, selection, Move::Replace).await
        }
        OriginalCommand::Undo(selection) => move_selected(&cp, local, selection, Move::Undo).await,
        OriginalCommand::List => match cp.list_original_swaps().await {
            Ok(replacements) => {
                emit_ok(COMMAND, ListData { replacements }, Some(local), Vec::new()).map(|()| 0)
            }
            Err(err) => emit_voom_error(COMMAND, &err, local),
        },
    }
}

fn absolute(path: String) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

async fn check(
    cp: &ControlPlane,
    local: Local,
    requested: OriginalCheckRequested,
) -> io::Result<i32> {
    match finished_check(cp, requested.record).await {
        Ok(result) => {
            let passed = result.problems.is_empty();
            let data = CheckData {
                passed,
                requested,
                result,
            };
            emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| if passed { 0 } else { 2 })
        }
        Err(err) => emit_err_with_data_and_warnings(
            COMMAND,
            requested,
            err.code(),
            err.to_string(),
            None,
            Some(local),
            Vec::new(),
        )
        .map(|()| 2),
    }
}

/// Waits without a limit: other work of the node can be first, and a long film takes minutes.
async fn finished_check(
    cp: &ControlPlane,
    record: u64,
) -> Result<CheckFinishedFileResult, VoomError> {
    loop {
        match cp.original_check(record).await? {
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

async fn move_selected(
    cp: &ControlPlane,
    local: Local,
    selection: OriginalSelection,
    action: Move,
) -> io::Result<i32> {
    let Some(job) = selection.job.map(JobId) else {
        let path = absolute(selection.path.unwrap_or_default())?;
        let root = selection.root.map(StorageRootId);
        let moved = async {
            let id = match action {
                Move::Replace => {
                    let requested = cp.request_original_replacement(&path, root).await?;
                    checked(cp, requested).await?
                }
                Move::Undo => cp.request_original_undo(&path, root).await?,
            };
            finished_move(cp, id).await
        };
        return match moved.await {
            Ok(info) if is_done(&info, action) => {
                emit_ok(COMMAND, info, Some(local), Vec::new()).map(|()| 0)
            }
            Ok(info) => {
                let error = not_done(&info);
                emit_err_with_data_and_warnings(
                    COMMAND,
                    info,
                    error.code(),
                    error.to_string(),
                    None,
                    Some(local),
                    Vec::new(),
                )
                .map(|()| 2)
            }
            Err(err) => emit_voom_error(COMMAND, &err, local),
        };
    };
    let files = match action {
        Move::Replace => cp.job_files_to_replace(job).await,
        Move::Undo => cp.job_files_to_undo(job).await,
    };
    let files = match files {
        Ok(files) => files,
        Err(err) => return emit_voom_error(COMMAND, &err, local),
    };
    let files = move_files(cp, files, action).await;
    let done = files.iter().filter(|file| file.error.is_none()).count();
    let data = JobData {
        done,
        not_done: files.len() - done,
        files,
    };
    let code = if data.not_done == 0 { 0 } else { 2 };
    emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| code)
}

/// One file's failure does not stop the others.
async fn move_files(cp: &ControlPlane, files: Vec<RootedPath>, action: Move) -> Vec<JobFile> {
    // Checks take long and the node runs as many at once as its limits allow, so all are requested
    // before the first is awaited.
    let mut requested = Vec::with_capacity(files.len());
    for (path, root) in files {
        let request = match action {
            Move::Replace => cp.request_original_replacement(&path, Some(root)).await,
            Move::Undo => cp
                .request_original_undo(&path, Some(root))
                .await
                .map(ReplacementRequested::Swap),
        };
        requested.push((path, request));
    }
    let mut moved = Vec::with_capacity(requested.len());
    for (path, request) in requested {
        let info = async {
            let id = checked(cp, request?).await?;
            finished_move(cp, id).await
        };
        let (replacement, error) = match info.await {
            Ok(info) if is_done(&info, action) => (Some(info), None),
            Ok(info) => {
                let error = not_done(&info);
                (Some(info), Some(error))
            }
            Err(error) => (None, Some(error)),
        };
        moved.push(JobFile {
            path,
            replacement,
            error: error.map(|error| FileError {
                code: error.code(),
                message: error.to_string(),
            }),
        });
    }
    moved
}

/// Waits for the check, and has the original replaced when the converted file passed it.
async fn checked(
    cp: &ControlPlane,
    requested: ReplacementRequested,
) -> Result<OriginalSwapId, VoomError> {
    match requested {
        ReplacementRequested::Swap(id) => Ok(id),
        ReplacementRequested::Check(requested) => {
            finished_check(cp, requested.record).await?;
            cp.replace_checked_original(requested.record).await
        }
    }
}

async fn finished_move(
    cp: &ControlPlane,
    id: OriginalSwapId,
) -> Result<OriginalSwapInfo, VoomError> {
    loop {
        let info = cp.original_swap(id).await?;
        if info.stuck || !matches!(info.state, "replacing" | "undoing") {
            return Ok(info);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn is_done(info: &OriginalSwapInfo, action: Move) -> bool {
    // An undo that changed nothing leaves its reason with the held original.
    info.reason.is_none()
        && info.state
            == match action {
                Move::Replace => "held",
                Move::Undo => "undone",
            }
}

fn not_done(info: &OriginalSwapInfo) -> VoomError {
    let reason = info.reason.as_deref().unwrap_or("no reason was recorded");
    if info.stuck {
        VoomError::ArtifactUnavailable(format!(
            "the files were left half way, none is lost: {reason}; put this right and repeat the \
             command, or undo the replacement"
        ))
    } else {
        VoomError::ArtifactUnavailable(format!("no file was changed: {reason}"))
    }
}
