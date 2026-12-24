//! Removes the working folders of a quality target that a killed worker left (ADR 0176).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use voom_worker_protocol::QUALITY_FOLDER_PREFIX;

/// Starts the name of the staging folder of each workflow. Below it is a folder for the step and
/// in that one a folder for the branch, which holds the files.
const WORKFLOW_PREFIX: &str = "workflow-";

/// Removes the working folders in the staging folder of one step. One that cannot be removed is
/// logged and kept.
pub(crate) async fn remove_from_step(folder: &Path) {
    let folder = folder.to_path_buf();
    run(move || remove_in(&folder)).await;
}

/// Removes the working folders of every step below the storage roots. No step may be running.
pub(crate) async fn remove_after_crash(storage_roots: &HashMap<u64, PathBuf>) {
    let roots: Vec<PathBuf> = storage_roots.values().cloned().collect();
    run(move || {
        for root in &roots {
            for workflow in folders(root, WORKFLOW_PREFIX) {
                for step in folders(&workflow, "") {
                    for branch in folders(&step, "") {
                        remove_in(&branch);
                    }
                }
            }
        }
    })
    .await;
}

async fn run(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = tokio::task::spawn_blocking(work).await {
        tracing::warn!(event = "quality_folder_kept", %error, "removing working folders stopped");
    }
}

fn remove_in(step: &Path) {
    for folder in folders(step, QUALITY_FOLDER_PREFIX) {
        match std::fs::remove_dir_all(&folder) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                event = "quality_folder_kept",
                folder = %folder.display(),
                %error,
                "could not remove the working folder of a quality target"
            ),
        }
    }
}

/// The real folders directly in `parent` whose names start with `prefix`. A folder that cannot be
/// read has none.
fn folders(parent: &Path, prefix: &str) -> Vec<PathBuf> {
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_name().to_string_lossy().starts_with(prefix)
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path())
        .collect()
}

#[cfg(test)]
#[path = "quality_folders_test.rs"]
mod tests;
