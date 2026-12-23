//! Phase-gate admission (`run_if`) and the file-window admission gate.

use super::{FilePipelineFailure, FilePipelineOutcome, PhaseFile};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;

use voom_core::{JobId, VoomError};
use voom_store::repo::execution::workflow_progress::FileProgress;
use voom_store::repo::execution::workflow_summaries::FilePhaseOutcome;

use crate::ControlPlane;

pub(super) fn phase_gate_admission(
    policy: &voom_policy::CompiledPolicy,
    phase_name: &str,
    files: &[PhaseFile],
) -> Result<Vec<bool>, VoomError> {
    let phase = policy
        .phases
        .iter()
        .find(|phase| phase.name == phase_name)
        .ok_or_else(|| {
            VoomError::PolicyExecution(format!(
                "phase `{phase_name}` is in phase_order but has no compiled phase"
            ))
        })?;
    let Some(gate) = &phase.run_if else {
        return Ok(vec![true; files.len()]);
    };
    let current_ordinal = policy
        .phase_order
        .iter()
        .position(|name| name == phase_name);
    let referenced_ordinal = policy
        .phase_order
        .iter()
        .position(|name| name == &gate.phase);
    let Some((current_ordinal, referenced_ordinal)) = current_ordinal.zip(referenced_ordinal)
    else {
        return Err(VoomError::PolicyExecution(format!(
            "phase `{phase_name}` run_if references phase `{}` outside phase_order",
            gate.phase
        )));
    };
    if referenced_ordinal >= current_ordinal {
        return Err(VoomError::PolicyExecution(format!(
            "phase `{phase_name}` run_if must reference an earlier phase, got `{}`",
            gate.phase
        )));
    }
    let referenced_ordinal = u32::try_from(referenced_ordinal)
        .map_err(|error| VoomError::Internal(format!("phase ordinal overflow: {error}")))?;

    files
        .iter()
        .map(|file| {
            let outcome = file.phase_history.get(&referenced_ordinal).ok_or_else(|| {
                VoomError::PolicyExecution(format!(
                    "phase `{phase_name}` run_if cannot evaluate branch `{}`: \
                     phase `{}` outcome is missing",
                    file.branch_id, gate.phase
                ))
            })?;
            match (gate.trigger, outcome) {
                (
                    voom_policy::RunIfTrigger::Completed,
                    FilePhaseOutcome::Committed
                    | FilePhaseOutcome::Verified
                    | FilePhaseOutcome::Skipped,
                )
                | (voom_policy::RunIfTrigger::Modified, FilePhaseOutcome::Committed) => Ok(true),
                (
                    voom_policy::RunIfTrigger::Modified,
                    FilePhaseOutcome::Verified | FilePhaseOutcome::Skipped,
                ) => Ok(false),
                (
                    voom_policy::RunIfTrigger::Completed | voom_policy::RunIfTrigger::Modified,
                    FilePhaseOutcome::Blocked,
                ) => Err(VoomError::PolicyExecution(format!(
                    "phase `{phase_name}` run_if found blocked predecessor `{}` \
                     for surviving branch `{}`",
                    gate.phase, file.branch_id
                ))),
            }
        })
        .collect()
}

#[derive(Clone)]
pub(super) struct FileAdmissionGate {
    open: Arc<AtomicBool>,
    admission_lock: Arc<Mutex<()>>,
}

impl FileAdmissionGate {
    pub(super) fn new() -> Self {
        Self {
            open: Arc::new(AtomicBool::new(true)),
            admission_lock: Arc::new(Mutex::new(())),
        }
    }

    pub(super) fn close(&self) {
        self.open.store(false, Ordering::Release);
    }

    pub(super) async fn admit_next_file(
        &self,
        control_plane: &ControlPlane,
        job_id: JobId,
    ) -> Result<Option<FileProgress>, VoomError> {
        let _admission = self.admission_lock.lock().await;
        if !self.open.load(Ordering::Acquire) {
            return Ok(None);
        }
        control_plane
            .workflow_progress()
            .admit_next_file(job_id, control_plane.clock().now())
            .await
    }
}

struct FileAdmissionFailureGuard {
    gate: FileAdmissionGate,
    armed: bool,
}

impl FileAdmissionFailureGuard {
    fn new(gate: FileAdmissionGate) -> Self {
        Self { gate, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FileAdmissionFailureGuard {
    fn drop(&mut self) {
        if self.armed {
            self.gate.close();
        }
    }
}

pub(super) async fn run_guarded_file_pipeline(
    gate: FileAdmissionGate,
    pipeline: impl Future<Output = Result<FilePipelineOutcome, FilePipelineFailure>>,
) -> Result<FilePipelineOutcome, FilePipelineFailure> {
    let mut failure_guard = FileAdmissionFailureGuard::new(gate);
    let result = pipeline.await;
    if result.is_ok() {
        failure_guard.disarm();
    }
    result
}

pub(super) async fn close_admission_during_recovery<T>(
    gate: &FileAdmissionGate,
    recovery: impl Future<Output = T>,
) -> T {
    gate.close();
    recovery.await
}

#[cfg(test)]
#[path = "admission_test.rs"]
mod tests;
