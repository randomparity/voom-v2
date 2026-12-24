use crate::cases::cp;
use crate::cases::policy::compliance::ComplianceExecutionOptions;

use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::run_starts_for_files;
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn cancelled_sliding_job_admits_no_pending_files() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/cancelled/movie.mkv",
        "hash-cancelled",
        reprobe_payload("h264"),
    )
    .await;
    let file = phase_file(&cp, version, "movie").await;
    let policy = cp
        .create_policy_document(
            "cancelled-window",
            "policy \"cancelled window\" {\n  phase inspect {}\n}\n",
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set(file_draft(
            "cancelled-window",
            std::slice::from_ref(&file.snapshot),
        ))
        .await
        .unwrap();
    let (_, prepared) = cp
        .prepare_phase_barrier_run_inputs(policy.version.id, input.id, false)
        .await
        .unwrap();
    let starts = run_starts_for_files(&prepared.files);
    let options = ComplianceExecutionOptions::default();
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &prepared.files, 4)
        .await
        .unwrap();
    cp.cancel_job(job.id, "operator cancelled sliding run".to_owned(), T0)
        .await
        .unwrap();

    let runtimes = crate::workflow::WorkerRuntimeRegistry::new();
    let result = cp
        .run_sliding_file_window(PhaseLoopInputs {
            job_id: job.id,
            policy: prepared.policy,
            context: prepared.context,
            base_draft: prepared.base_draft,
            files: prepared.files,
            seed_file_phases: Vec::new(),
            options,
            runtimes,
        })
        .await;
    let error = cp
        .finish_phase_barrier_job(job.id, result)
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "USER_CANCELLATION");
    let progress = cp
        .workflow_progress()
        .file_progress_for_job(job.id)
        .await
        .unwrap();
    assert_eq!(progress[0].state.as_str(), "pending");
    assert_eq!(job_state(&cp, job.id).await, "cancelled");
    assert!(
        cp.workflow_summaries()
            .file_phases_for_job(job.id)
            .await
            .unwrap()
            .is_empty()
    );
}
