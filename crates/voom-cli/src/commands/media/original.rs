use std::io;
use std::time::Duration;

use serde::Serialize;
use voom_control_plane::ControlPlane;
use voom_control_plane::file::{
    CheckFinishedFileResult, OriginalCheckRequested, OriginalCheckState,
};
use voom_core::{ErrorCode, StorageRootId};

use crate::cli::OriginalCommand;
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

pub async fn run(database_url: &str, local: Local, command: OriginalCommand) -> io::Result<i32> {
    let OriginalCommand::Check {
        path,
        root,
        no_wait,
    } = command;
    let path = std::path::absolute(path)?.to_string_lossy().into_owned();
    let cp = match open_control_plane(COMMAND, database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    match cp
        .request_original_check(&path, root.map(StorageRootId))
        .await
    {
        Ok(requested) if no_wait => {
            emit_ok(COMMAND, requested, Some(local), Vec::new()).map(|()| 0)
        }
        Ok(requested) => wait(&cp, local, requested).await,
        Err(err) => emit_voom_error(COMMAND, &err, local),
    }
}

/// Wait without a limit: other work of the node can be first, and a long film takes minutes.
async fn wait(
    cp: &ControlPlane,
    local: Local,
    requested: OriginalCheckRequested,
) -> io::Result<i32> {
    let (code, message) = loop {
        match cp.original_check(requested.record).await {
            Ok(OriginalCheckState::Unfinished) => tokio::time::sleep(POLL_INTERVAL).await,
            Ok(OriginalCheckState::Finished(result)) => {
                let passed = result.problems.is_empty();
                let data = CheckData {
                    passed,
                    requested,
                    result,
                };
                return emit_ok(COMMAND, data, Some(local), Vec::new())
                    .map(|()| if passed { 0 } else { 2 });
            }
            Ok(OriginalCheckState::Failed(reason)) => {
                break (
                    ErrorCode::ArtifactUnavailable.as_str(),
                    format!("the files could not be compared: {reason}"),
                );
            }
            Err(err) => break (err.code(), err.to_string()),
        }
    };
    emit_err_with_data_and_warnings(
        COMMAND,
        requested,
        code,
        message,
        None,
        Some(local),
        Vec::new(),
    )?;
    Ok(2)
}
