use voom_store::repo::execution::workflow_summaries::FilePhaseOutcome;

use crate::cases::cp;
use crate::cases::policy::compliance::ComplianceExecutionOptions;

use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::admission::FileAdmissionGate;
use crate::workflow::coordinator::admission::close_admission_during_recovery;
use crate::workflow::coordinator::admission::phase_gate_admission;
use crate::workflow::coordinator::admission::run_guarded_file_pipeline;
use crate::workflow::coordinator::run_starts_for_files;
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn phase_run_gate_evaluates_completed_and_modified_per_file() {
    let (cp, _tmp) = cp().await;
    let first = seed_version(
        &cp,
        "/lib/gates/first.mkv",
        "hash-gate-first",
        reprobe_payload("h264"),
    )
    .await;
    let second = seed_version(
        &cp,
        "/lib/gates/second.mkv",
        "hash-gate-second",
        reprobe_payload("h264"),
    )
    .await;
    let mut committed = phase_file(&cp, first, "first").await;
    committed
        .phase_history
        .insert(0, FilePhaseOutcome::Committed);
    let mut skipped = phase_file(&cp, second, "second").await;
    skipped.phase_history.insert(0, FilePhaseOutcome::Skipped);
    let files = vec![committed, skipped];

    assert_eq!(
        phase_gate_admission(
            &policy_with_run_if(voom_policy::RunIfTrigger::Completed),
            "normalize",
            &files,
        )
        .unwrap(),
        vec![true, true]
    );
    assert_eq!(
        phase_gate_admission(
            &policy_with_run_if(voom_policy::RunIfTrigger::Modified),
            "normalize",
            &files,
        )
        .unwrap(),
        vec![true, false]
    );
}

#[tokio::test]
async fn phase_run_gate_fails_loud_when_predecessor_history_is_missing() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/gates/missing.mkv",
        "hash-gate-missing",
        reprobe_payload("h264"),
    )
    .await;
    let files = vec![phase_file(&cp, version, "missing").await];

    let error = phase_gate_admission(
        &policy_with_run_if(voom_policy::RunIfTrigger::Completed),
        "normalize",
        &files,
    )
    .unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(error.to_string().contains("outcome is missing"));
    assert!(error.to_string().contains("missing"));
}

#[tokio::test]
async fn admission_failure_drains_the_already_admitted_pipeline() {
    let (cp, _tmp) = cp().await;
    let policy = cp
        .create_policy_document(
            "admission-drain",
            "policy \"admission drain\" {\n  phase inspect {}\n}\n",
        )
        .await
        .unwrap();
    let first = seed_version(
        &cp,
        "/lib/admission/first.mkv",
        "hash-admission-first",
        reprobe_payload("h264"),
    )
    .await;
    let second = seed_version(
        &cp,
        "/lib/admission/second.mkv",
        "hash-admission-second",
        reprobe_payload("h264"),
    )
    .await;
    let snapshots = vec![
        latest_snapshot(&cp, first).await,
        latest_snapshot(&cp, second).await,
    ];
    let input = cp
        .create_policy_input_set(file_draft("admission-drain", &snapshots))
        .await
        .unwrap();
    let (_, prepared) = cp
        .prepare_phase_barrier_run_inputs(policy.version.id, input.id, false)
        .await
        .unwrap();
    let starts = run_starts_for_files(&prepared.files);
    let options = ComplianceExecutionOptions {
        max_in_flight_files: 2,
        ..ComplianceExecutionOptions::default()
    };
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &prepared.files, 2)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_second_admission BEFORE UPDATE ON workflow_file_progress \
         WHEN OLD.input_ordinal = 2 \
         BEGIN SELECT RAISE(ABORT, 'forced second admission failure'); END",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let runtimes = crate::workflow::WorkerRuntimeRegistry::new();
    let result = cp
        .run_sliding_file_window(
            PhaseLoopInputs {
                job_id: job.id,
                policy: prepared.policy,
                context: prepared.context,
                base_draft: prepared.base_draft,
                files: prepared.files,
                seed_file_phases: Vec::new(),
                options,
                runtimes,
            },
            None,
        )
        .await;
    let error = cp
        .finish_phase_barrier_job(job.id, result)
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "DB_UNREACHABLE");
    let progress = cp
        .workflow_progress()
        .file_progress_for_job(job.id)
        .await
        .unwrap();
    assert_eq!(
        progress
            .iter()
            .map(|row| (row.input_ordinal, row.state.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "terminal"), (2, "pending")]
    );
    assert_eq!(
        cp.workflow_summaries()
            .file_phases_for_job(job.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(job_state(&cp, job.id).await, "failed");
}

#[tokio::test]
async fn pipeline_failure_outranks_supervisory_admission_failure() {
    let (cp, _tmp) = cp().await;
    let first = seed_version(
        &cp,
        "/lib/error-precedence/first.mkv",
        "hash-error-precedence-first",
        reprobe_payload("h264"),
    )
    .await;
    let second = seed_version(
        &cp,
        "/lib/error-precedence/second.mkv",
        "hash-error-precedence-second",
        reprobe_payload("h264"),
    )
    .await;
    let mut files = vec![
        phase_file(&cp, first, "first").await,
        phase_file(&cp, second, "second").await,
    ];
    files[0].ordinal = 1;
    files[1].ordinal = 2;
    let snapshots = files
        .iter()
        .map(|file| file.snapshot.clone())
        .collect::<Vec<_>>();
    let starts = run_starts_for_files(&files);
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &files, 2)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_job_after_first_admission \
         AFTER UPDATE OF state ON workflow_file_progress \
         WHEN OLD.input_ordinal = 1 AND NEW.state = 'active' \
         BEGIN UPDATE jobs SET state = 'failed' WHERE id = NEW.job_id; END",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_admitted_pipeline_phase_entry \
         BEFORE INSERT ON workflow_file_phase_entries \
         BEGIN SELECT RAISE(ABORT, 'forced pipeline phase-entry failure'); END",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let logs = crate::log_capture::LogBuffer::default();
    let _capture = logs.capture();
    let error = cp
        .run_sliding_file_window(
            PhaseLoopInputs {
                job_id: job.id,
                policy: voom_policy::compile_policy(
                    "policy \"error precedence\" {\n  phase inspect {}\n}\n",
                )
                .unwrap()
                .policy,
                context: voom_plan::PlanningContext::default(),
                base_draft: file_draft("error-precedence", &snapshots),
                files,
                seed_file_phases: Vec::new(),
                options: ComplianceExecutionOptions {
                    max_in_flight_files: 2,
                    ..ComplianceExecutionOptions::default()
                },
                runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
            },
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "DB_UNREACHABLE", "{error:?}");
    assert!(
        error
            .source
            .to_string()
            .contains("forced pipeline phase-entry failure")
    );
    let output = logs.text();
    assert!(
        output.lines().any(|line| {
            line.contains("kept=") && line.contains("dropped=policy execution error")
        }),
        "{output}"
    );
    assert_eq!(job_state(&cp, job.id).await, "failed");
}

#[tokio::test]
async fn closed_admission_gate_prevents_refill_before_failure_join() {
    let (cp, _tmp) = cp().await;
    let first = seed_version(
        &cp,
        "/lib/admission-gate/first.mkv",
        "hash-admission-gate-first",
        reprobe_payload("h264"),
    )
    .await;
    let second = seed_version(
        &cp,
        "/lib/admission-gate/second.mkv",
        "hash-admission-gate-second",
        reprobe_payload("h264"),
    )
    .await;
    let mut files = vec![
        phase_file(&cp, first, "first").await,
        phase_file(&cp, second, "second").await,
    ];
    files[0].ordinal = 0;
    files[1].ordinal = 1;
    let starts = run_starts_for_files(&files);
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &files, 1)
        .await
        .unwrap();
    let gate = FileAdmissionGate::new();

    let admitted = gate.admit_next_file(&cp, job.id).await.unwrap().unwrap();
    gate.close();

    assert_eq!(admitted.branch_id, "first");
    assert!(
        gate.admit_next_file(&cp, job.id).await.unwrap().is_none(),
        "an abort latch must close before its task result is joined"
    );
    let progress = cp
        .workflow_progress()
        .file_progress_for_job(job.id)
        .await
        .unwrap();
    assert_eq!(
        progress
            .iter()
            .map(|row| (row.branch_id.as_str(), row.state.as_str()))
            .collect::<Vec<_>>(),
        vec![("first", "active"), ("second", "pending")]
    );
}

#[tokio::test]
async fn fatal_latch_prevents_sibling_refill_while_recovery_is_pending() {
    let (cp, _tmp) = cp().await;
    let versions = [
        ("/lib/fatal-latch/first.mkv", "hash-fatal-latch-first"),
        ("/lib/fatal-latch/second.mkv", "hash-fatal-latch-second"),
        ("/lib/fatal-latch/third.mkv", "hash-fatal-latch-third"),
    ];
    let mut files = Vec::new();
    for (ordinal, (path, hash)) in versions.into_iter().enumerate() {
        let version = seed_version(&cp, path, hash, reprobe_payload("h264")).await;
        let mut file = phase_file(&cp, version, &format!("file-{ordinal}")).await;
        file.ordinal = u32::try_from(ordinal).unwrap();
        files.push(file);
    }
    let starts = run_starts_for_files(&files);
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &files, 2)
        .await
        .unwrap();
    let gate = FileAdmissionGate::new();
    let first = gate.admit_next_file(&cp, job.id).await.unwrap().unwrap();
    gate.admit_next_file(&cp, job.id).await.unwrap().unwrap();
    let fatal_known = std::sync::Arc::new(tokio::sync::Notify::new());
    let finish_recovery = std::sync::Arc::new(tokio::sync::Notify::new());
    let recovery_task = {
        let gate = gate.clone();
        let fatal_known = fatal_known.clone();
        let finish_recovery = finish_recovery.clone();
        tokio::spawn(async move {
            close_admission_during_recovery(&gate, async {
                fatal_known.notify_one();
                finish_recovery.notified().await;
            })
            .await;
        })
    };
    fatal_known.notified().await;
    cp.workflow_progress()
        .begin_file_terminalization(job.id, &first.branch_id)
        .await
        .unwrap();
    cp.workflow_progress()
        .mark_file_terminal(job.id, &first.branch_id, cp.clock().now())
        .await
        .unwrap();

    assert!(
        gate.admit_next_file(&cp, job.id).await.unwrap().is_none(),
        "a sibling freeing a slot must not refill after fatal failure is known"
    );
    let progress = cp
        .workflow_progress()
        .file_progress_for_job(job.id)
        .await
        .unwrap();
    assert_eq!(
        progress
            .iter()
            .map(|row| (row.branch_id.as_str(), row.state.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("file-0", "terminal"),
            ("file-1", "active"),
            ("file-2", "pending")
        ]
    );
    finish_recovery.notify_one();
    recovery_task.await.unwrap();
}

#[tokio::test]
async fn admission_failure_guard_closes_gate_when_pipeline_panics() {
    let (cp, _tmp) = cp().await;
    let versions = [
        ("/lib/panic-latch/first.mkv", "hash-panic-latch-first"),
        ("/lib/panic-latch/second.mkv", "hash-panic-latch-second"),
    ];
    let mut files = Vec::new();
    for (ordinal, (path, hash)) in versions.into_iter().enumerate() {
        let version = seed_version(&cp, path, hash, reprobe_payload("h264")).await;
        let mut file = phase_file(&cp, version, &format!("file-{ordinal}")).await;
        file.ordinal = u32::try_from(ordinal).unwrap();
        files.push(file);
    }
    let starts = run_starts_for_files(&files);
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &files, 1)
        .await
        .unwrap();
    let gate = FileAdmissionGate::new();
    gate.admit_next_file(&cp, job.id).await.unwrap().unwrap();
    let task = tokio::spawn(run_guarded_file_pipeline(gate.clone(), async {
        panic!("injected pipeline panic");
    }));

    assert!(task.await.is_err_and(|error| error.is_panic()));
    assert!(
        gate.admit_next_file(&cp, job.id).await.unwrap().is_none(),
        "unwinding a pipeline must close admission synchronously"
    );
}
