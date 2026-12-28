use std::io;

use serde::Serialize;
use voom_control_plane::ControlPlane;
use voom_control_plane::file::{
    CheckFinishedFileResult, HeldStorage, MovedOriginal, OriginalCheckRequested, OriginalMove,
    OriginalSwapInfo,
};
use voom_core::{JobId, StorageRootId, VoomError};

use crate::cli::{OriginalCommand, OriginalSelection};
use crate::commands::common::{emit_voom_error, open_control_plane};
use crate::envelope::{Local, emit_err_with_data_and_warnings, emit_ok};

const COMMAND: &str = "original";

#[derive(Debug, Serialize)]
struct CheckData {
    passed: bool,
    #[serde(flatten)]
    requested: OriginalCheckRequested,
    result: CheckFinishedFileResult,
}

#[derive(Debug, Serialize)]
struct ListData {
    storage: Vec<HeldStorage>,
    replacements: Vec<OriginalSwapInfo>,
}

#[derive(Debug, Serialize)]
struct PurgeData {
    /// How many held files were deleted.
    deleted: usize,
    /// How many are due and could not be deleted; each has the reason.
    not_deleted: usize,
    files: Vec<OriginalSwapInfo>,
}

#[derive(Debug, Serialize)]
struct JobData {
    /// How many files were moved.
    done: usize,
    not_done: usize,
    files: Vec<MovedOriginal>,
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
            move_selected(&cp, local, selection, OriginalMove::Replace).await
        }
        OriginalCommand::Undo(selection) => {
            move_selected(&cp, local, selection, OriginalMove::Undo).await
        }
        OriginalCommand::Purge => purge(&cp, local).await,
        OriginalCommand::List => match list(&cp).await {
            Ok(data) => emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| 0),
            Err(err) => emit_voom_error(COMMAND, &err, local),
        },
    }
}

async fn list(cp: &ControlPlane) -> Result<ListData, VoomError> {
    Ok(ListData {
        storage: cp.held_storage().await?,
        replacements: cp.list_original_swaps().await?,
    })
}

async fn purge(cp: &ControlPlane, local: Local) -> io::Result<i32> {
    let files = match cp.purge_held_files().await {
        Ok(files) => files,
        Err(err) => return emit_voom_error(COMMAND, &err, local),
    };
    let deleted = files.iter().filter(|file| file.state == "deleted").count();
    let data = PurgeData {
        deleted,
        not_deleted: files.len() - deleted,
        files,
    };
    let code = if data.not_deleted == 0 { 0 } else { 2 };
    emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| code)
}

pub(super) fn absolute(path: String) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

async fn check(
    cp: &ControlPlane,
    local: Local,
    requested: OriginalCheckRequested,
) -> io::Result<i32> {
    match cp.finished_original_check(requested.record).await {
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

async fn move_selected(
    cp: &ControlPlane,
    local: Local,
    selection: OriginalSelection,
    action: OriginalMove,
) -> io::Result<i32> {
    let Some(job) = selection.job.map(JobId) else {
        let path = absolute(selection.path.unwrap_or_default())?;
        let root = selection.root.map(StorageRootId);
        return match cp.move_original(&path, root, action).await {
            Ok(info) => match info.not_done(action) {
                None => emit_ok(COMMAND, info, Some(local), Vec::new()).map(|()| 0),
                Some(error) => emit_err_with_data_and_warnings(
                    COMMAND,
                    info,
                    error.code(),
                    error.to_string(),
                    None,
                    Some(local),
                    Vec::new(),
                )
                .map(|()| 2),
            },
            Err(err) => emit_voom_error(COMMAND, &err, local),
        };
    };
    let files = match action {
        OriginalMove::Replace => cp.job_files_to_replace(job).await,
        OriginalMove::Undo => cp.job_files_to_undo(job).await,
    };
    let files = match files {
        Ok(files) => files,
        Err(err) => return emit_voom_error(COMMAND, &err, local),
    };
    let files = cp.move_originals(files, action).await;
    let done = files.iter().filter(|file| file.error.is_none()).count();
    let data = JobData {
        done,
        not_done: files.len() - done,
        files,
    };
    let code = if data.not_done == 0 { 0 } else { 2 };
    emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| code)
}
