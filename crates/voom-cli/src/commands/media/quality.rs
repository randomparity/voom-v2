use std::collections::BTreeMap;
use std::io;

use serde::Serialize;
use voom_control_plane::ControlPlane;
use voom_control_plane::file::{FileNotScored, QualityCheck, ScorerState};
use voom_core::{JobId, StorageRootId, VoomError};

use super::original::absolute;
use crate::cli::{QualityCommand, QualityScoreArgs};
use crate::commands::common::{emit_voom_error, open_control_plane};
use crate::envelope::{Local, emit_err_with_data_and_warnings, emit_ok};

const COMMAND: &str = "quality";

#[derive(Debug, Serialize)]
struct Requested {
    check: u64,
}

#[derive(Debug, Serialize)]
struct JobData {
    files: Vec<QualityCheck>,
    /// The files that could not be scored at all.
    not_scored: Vec<FileNotScored>,
}

#[derive(Debug, Serialize)]
struct ListData {
    files: Vec<QualityCheck>,
}

pub async fn run(database_url: &str, local: Local, command: QualityCommand) -> io::Result<i32> {
    let cp = match open_control_plane(COMMAND, database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    match command {
        QualityCommand::Score(args) => match args.job.map(JobId) {
            Some(job) => score_job(&cp, local, job, &args).await,
            None => score_file(&cp, local, args).await,
        },
        QualityCommand::List {
            job,
            require,
            verdict,
        } => {
            let files = cp
                .list_quality_checks(job.map(JobId), &require, verdict)
                .await;
            emit(local, files.map(|files| ListData { files }))
        }
        QualityCommand::Show(file) => {
            let (path, root) = (absolute(file.path)?, file.root.map(StorageRootId));
            emit(local, cp.newest_quality_check(&path, root).await)
        }
        QualityCommand::Accept(file) => {
            let (path, root) = (absolute(file.path)?, file.root.map(StorageRootId));
            emit(local, cp.accept_quality(&path, root).await)
        }
        QualityCommand::Reject(file) => {
            let (path, root) = (absolute(file.path)?, file.root.map(StorageRootId));
            emit(local, cp.reject_quality(&path, root).await)
        }
    }
}

fn emit(local: Local, data: Result<impl Serialize, VoomError>) -> io::Result<i32> {
    match data {
        Ok(data) => emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| 0),
        Err(err) => emit_voom_error(COMMAND, &err, local),
    }
}

async fn score_file(cp: &ControlPlane, local: Local, args: QualityScoreArgs) -> io::Result<i32> {
    let path = absolute(args.path.unwrap_or_default())?;
    let root = args.root.map(StorageRootId);
    let check = match cp.request_quality_check(&path, root, &args.scorer).await {
        Ok(check) => check,
        Err(err) => return emit_voom_error(COMMAND, &err, local),
    };
    let found = if args.no_wait {
        cp.quality_check(check).await
    } else {
        cp.finished_quality_check(check, &mut None).await
    };
    match found {
        Ok(found) => {
            let code = if has_failed(&found) { 2 } else { 0 };
            emit_ok(COMMAND, found, Some(local), Vec::new()).map(|()| code)
        }
        Err(err) => emit_err_with_data_and_warnings(
            COMMAND,
            Requested { check },
            err.code(),
            err.to_string(),
            None,
            Some(local),
            Vec::new(),
        )
        .map(|()| 2),
    }
}

/// Requests all files first, so that the node can work on several at the same time.
async fn score_job(
    cp: &ControlPlane,
    local: Local,
    job: JobId,
    args: &QualityScoreArgs,
) -> io::Result<i32> {
    let files = match cp.job_files_to_score(job).await {
        Ok(files) => files,
        Err(err) => return emit_voom_error(COMMAND, &err, local),
    };
    let mut not_scored = Vec::new();
    let mut requested = Vec::new();
    for (path, root) in files {
        match cp
            .request_quality_check(&path, Some(root), &args.scorer)
            .await
        {
            Ok(check) => requested.push((path, root, check)),
            Err(err) => not_scored.push(FileNotScored {
                path,
                reason: err.to_string(),
            }),
        }
    }
    let mut files = Vec::with_capacity(requested.len());
    // A root is on one node, and another node can still have its worker.
    let mut worker_gone_since: BTreeMap<StorageRootId, _> = BTreeMap::new();
    for (path, root, check) in requested {
        let found = if args.no_wait {
            cp.quality_check(check).await
        } else {
            cp.finished_quality_check(check, worker_gone_since.entry(root).or_default())
                .await
        };
        match found {
            Ok(found) => files.push(found),
            Err(err) => not_scored.push(FileNotScored {
                path,
                reason: format!("check {check}: {err}"),
            }),
        }
    }
    let all_scored = not_scored.is_empty() && !files.iter().any(has_failed);
    let data = JobData { files, not_scored };
    emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| if all_scored { 0 } else { 2 })
}

fn has_failed(check: &QualityCheck) -> bool {
    let mut states = check.scorers.iter().map(|scorer| &scorer.state);
    states.any(|state| matches!(state, ScorerState::Failed { .. }))
}
