use std::collections::BTreeMap;
use std::io;
use std::io::Write as _;
use std::path::Path;

use serde::Serialize;
use voom_control_plane::ControlPlane;
use voom_control_plane::file::{FileNotScored, QualityCheck, QualityReport, ScorerState};
use voom_core::{JobId, StorageRootId, VoomError};

use super::original::absolute;
use super::quality_page::page;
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

#[derive(Debug, Serialize)]
struct ReportData {
    output: String,
    files: usize,
    /// Scenes with a picture of each file.
    scenes: usize,
    /// Files of the job that have no converted file that is still there.
    not_converted: usize,
    /// Converted files without any score.
    not_scored: Vec<String>,
    without_pictures: Vec<SceneWithoutPictures>,
}

#[derive(Debug, Serialize)]
struct SceneWithoutPictures {
    path: String,
    start_ms: u64,
    reason: String,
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
        QualityCommand::Report { job, output } => {
            match write_report(&cp, JobId(job), &output).await {
                Ok(data) => {
                    let all = data.not_scored.is_empty() && data.without_pictures.is_empty();
                    emit_ok(COMMAND, data, Some(local), Vec::new())
                        .map(|()| if all { 0 } else { 2 })
                }
                Err(err) => emit_voom_error(COMMAND, &err, local),
            }
        }
    }
}

fn emit(local: Local, data: Result<impl Serialize, VoomError>) -> io::Result<i32> {
    match data {
        Ok(data) => emit_ok(COMMAND, data, Some(local), Vec::new()).map(|()| 0),
        Err(err) => emit_voom_error(COMMAND, &err, local),
    }
}

async fn write_report(
    cp: &ControlPlane,
    job: JobId,
    output: &Path,
) -> Result<ReportData, VoomError> {
    let cannot =
        |why: String| VoomError::Config(format!("cannot write {}: {why}", output.display()));
    // Both before the pictures are taken, which can take a while.
    if output.symlink_metadata().is_ok() {
        return Err(cannot("it is already there; name another file".to_owned()));
    }
    let folder = output
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty());
    if !folder.unwrap_or(Path::new(".")).is_dir() {
        return Err(cannot("its folder is not there".to_owned()));
    }
    let report = cp.quality_report(job).await?;
    // Never replaces a file: the name can be that of a video by mistake.
    let page = page(job, &report);
    create(output, |file| file.write_all(page.as_bytes()))
        .map_err(|error| cannot(error.to_string()))?;
    Ok(report_data(output, report))
}

/// A new file, or none if it could not be written completely.
fn create(
    output: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = std::fs::File::create_new(output)?;
    write(&mut file).inspect_err(|_| {
        // The first error is the one to report.
        let _ = std::fs::remove_file(output);
    })
}

fn report_data(output: &Path, report: QualityReport) -> ReportData {
    let mut data = ReportData {
        output: output.to_string_lossy().into_owned(),
        files: report.files.len(),
        scenes: 0,
        not_converted: report.not_converted,
        not_scored: Vec::new(),
        without_pictures: Vec::new(),
    };
    for file in report.files {
        for scene in file.scenes {
            match scene.pictures {
                Ok(_) => data.scenes += 1,
                Err(reason) => data.without_pictures.push(SceneWithoutPictures {
                    path: file.path.clone(),
                    start_ms: scene.scene.start_ms,
                    reason,
                }),
            }
        }
        let scorers = file.check.iter().flat_map(|check| &check.scorers);
        let mut states = scorers.map(|scorer| &scorer.state);
        if !states.any(|state| matches!(state, ScorerState::Scored { .. })) {
            data.not_scored.push(file.path);
        }
    }
    data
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

#[cfg(test)]
#[path = "quality_test.rs"]
mod tests;
