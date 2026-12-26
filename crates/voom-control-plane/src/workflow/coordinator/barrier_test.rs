use std::time::Duration;

use serde_json::json;
use voom_core::TicketOperation;
use voom_policy::{FixtureName, TargetRef, load_fixture, load_policy_fixture};
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::tickets::{NewTicket, TicketState};
use voom_store::repo::execution::workflow_summaries::{FilePhaseOutcome, NewWorkflowSummary};

use crate::cases::cp;
use crate::cases::policy::compliance::ComplianceExecutionOptions;

use crate::workflow::coordinator::PhaseBarrierRunInputs;
use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn run_phase_barrier_drops_unplannable_file_as_blocked() {
    let (cp, _tmp) = cp().await;
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    let version = seed_version(
        &cp,
        "/lib/blocked/movie.mkv",
        "hash-blocked",
        payload_without_container(),
    )
    .await;
    let snapshot = latest_snapshot(&cp, version).await;
    let input = cp
        .create_policy_input_set(file_draft("blocked-file", &[snapshot]))
        .await
        .unwrap();

    let outcome = cp
        .run_phase_barrier(
            created.version.id,
            input.id,
            ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(job_state(&cp, outcome.job_id).await, "succeeded");
    assert!(
        outcome
            .file_phases
            .iter()
            .any(|row| row.outcome == FilePhaseOutcome::Blocked),
        "expected a blocked file-phase row, got {:?}",
        outcome.file_phases
    );
    assert!(
        outcome
            .file_phases
            .iter()
            .all(|row| row.outcome != FilePhaseOutcome::Committed),
        "no file should commit when the only file is blocked"
    );
    let tickets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE job_id = ?")
        .bind(i64::try_from(outcome.job_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(tickets, 0, "a blocked phase dispatches no tickets");

    // Issue #164 / ADR-0008: even an all-blocked phase (nothing committed) must
    // still record a report, and that report must carry the blocked file's
    // diagnostic — the per-(file, phase) row has no diagnostic field, so the
    // report is the only durable record of *why* the file blocked. Recording
    // `None` here (the rejected survivors-only design) would lose it.
    let phase = outcome.phases.first().unwrap();
    assert!(
        phase.report.is_some(),
        "an all-blocked phase must still record a report (ADR-0008), got None"
    );
    let report = phase.report.as_ref().unwrap();
    assert!(
        !report.report["diagnostics"].as_array().unwrap().is_empty(),
        "blocked phase report must carry the planner diagnostic, got {:?}",
        report.report["diagnostics"]
    );
}

#[tokio::test]
async fn run_phase_barrier_with_no_file_targets_succeeds_with_zero_phase_summary() {
    let (cp, _tmp) = cp().await;
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    // The compliant-baseline fixture's snapshot targets are synthetic, so the
    // coordinator's active *file* set is empty: no FileVersion to advance.
    let input = cp
        .create_policy_input_set(load_fixture(FixtureName::SyntheticCompliantBaseline).unwrap())
        .await
        .unwrap();

    let outcome = cp
        .run_phase_barrier(
            created.version.id,
            input.id,
            ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(job_state(&cp, outcome.job_id).await, "succeeded");
    assert_eq!(outcome.summary.branch_count, 0);
    assert_eq!(outcome.summary.ticket_count, 0);
    assert!(outcome.phases.is_empty());
    assert!(outcome.file_phases.is_empty());
    assert!(
        cp.workflow_summaries()
            .phases_for_job(outcome.job_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        cp.workflow_summaries()
            .get_summary(outcome.job_id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn fresh_run_records_retained_active_version_at_phase_zero() {
    let (cp, _tmp) = cp().await;
    let created = cp
        .create_policy_document(
            "empty-phase",
            "policy \"empty phase\" {\n  phase inspect {}\n}\n",
        )
        .await
        .unwrap();
    let selected = seed_version(
        &cp,
        "/lib/fresh/movie.mkv",
        "hash-fresh-0",
        reprobe_payload("h264"),
    )
    .await;
    let selected_snapshot = latest_snapshot(&cp, selected).await;
    let active = advance_chain_tip(&cp, selected, "hash-fresh-1", reprobe_payload("hevc")).await;
    let input = cp
        .create_policy_input_set(file_draft("fresh-active", &[selected_snapshot]))
        .await
        .unwrap();
    let (initial_plan, prepared) = cp
        .prepare_phase_barrier_run_inputs(created.version.id, input.id, false)
        .await
        .unwrap();
    assert_eq!(prepared.files[0].version_id, active);
    assert_eq!(
        prepared.files[0].branch_id, "movie",
        "branch identity stays anchored to the selected source path"
    );
    assert!(initial_plan.nodes.iter().all(|node| {
        let TargetRef::FileVersion { id } = node.target else {
            return false;
        };
        id == active
    }));

    let runtimes = crate::workflow::WorkerRuntimeRegistry::new();
    let outcome = Box::pin(cp.run_prepared_phase_barrier(
        prepared,
        ComplianceExecutionOptions::default(),
        runtimes,
    ))
    .await
    .unwrap();

    let starts = cp
        .workflow_summaries()
        .file_run_starts_for_job(outcome.job_id)
        .await
        .unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].branch_id, "movie");
    assert_eq!(starts[0].starting_file_version_id, active);
    assert_eq!(starts[0].starting_phase_ordinal, 0);
}

#[tokio::test]
async fn superseded_prepared_fresh_pipeline_rejects_dispatch() {
    let (cp, _tmp) = cp().await;
    let selected = seed_version(
        &cp,
        "/lib/superseded/movie.mkv",
        "hash-superseded-v1",
        reprobe_payload("h264"),
    )
    .await;
    let file = phase_file(&cp, selected, "movie").await;
    let prepared = PhaseBarrierRunInputs {
        policy: transcode_hevc_policy(),
        context: voom_plan::PlanningContext::default(),
        base_draft: file_draft("superseded-fresh", std::slice::from_ref(&file.snapshot)),
        files: vec![file],
    };
    let promotion_cp = cp.clone();
    let error = run_prepared_fresh_after_phase_plan(
        &cp,
        prepared,
        ComplianceExecutionOptions::default(),
        crate::workflow::WorkerRuntimeRegistry::new(),
        move |phase_ordinal| {
            let cp = promotion_cp.clone();
            async move {
                assert_eq!(phase_ordinal, 0);
                advance_chain_tip(&cp, selected, "hash-superseded-v2", reprobe_payload("hevc"))
                    .await;
                Ok(())
            }
        },
    )
    .await
    .unwrap_err();
    let current = active_version_id(&cp, selected).await;

    assert_eq!(
        error.source.code(),
        "STALE_IDENTITY_EVIDENCE",
        "{:?}",
        error.source
    );
    assert!(error.source.to_string().contains(&selected.to_string()));
    assert!(error.source.to_string().contains(&current.to_string()));
    let job_id = latest_job_id(&cp).await;
    assert_eq!(error.partial.as_ref().unwrap().job_id, job_id);
    let report = cp.read_compliance_run_report(job_id).await.unwrap();
    assert!(report.phases.is_empty());
    assert!(report.file_phases.is_empty());
    assert_eq!(job_state(&cp, job_id).await, "failed");
    assert_job_opened_then_failed_with_stale_reason(&cp, job_id).await;
    assert_eq!(job_ticket_count(&cp, job_id).await, 0);
    assert_eq!(job_lease_count(&cp, job_id).await, 0);
    assert_eq!(ticket_and_lease_event_count(&cp).await, 0);
    assert_eq!(workflow_effect_counts(&cp, job_id).await, (1, 0, 0));
    assert_eq!(artifact_count(&cp).await, 0);
    let starts = cp
        .workflow_summaries()
        .file_run_starts_for_job(job_id)
        .await
        .unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].starting_file_version_id, selected);
    assert_active_version(&cp, selected, current).await;
}

#[tokio::test]
async fn superseded_prepared_resume_rejects_dispatch_without_mutating_prior_work() {
    let (cp, _tmp) = cp().await;
    let selected = seed_version(
        &cp,
        "/lib/superseded/resume.mkv",
        "hash-superseded-resume-v1",
        reprobe_payload("h264"),
    )
    .await;
    let file = phase_file(&cp, selected, "resume").await;
    let prior_job_id = open_workflow_job(&cp).await;
    record_run_start(&cp, prior_job_id, "resume", selected, 0).await;
    let prior_ticket = cp
        .create_ticket(NewTicket {
            job_id: Some(prior_job_id),
            kind: TicketOperation::new("historical.resume").unwrap(),
            priority: 0,
            payload: json!({}),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(prior_ticket.id, T0)
        .await
        .unwrap();
    cp.fail_job(prior_job_id, "prior failure".to_owned(), T0)
        .await
        .unwrap();
    let inputs = PhaseBarrierRunInputs {
        policy: transcode_hevc_policy(),
        context: voom_plan::PlanningContext::default(),
        base_draft: file_draft("superseded-resume", std::slice::from_ref(&file.snapshot)),
        files: vec![file],
    };
    let prepared = cp
        .prepare_resume_phase_barrier_run_inputs(prior_job_id, inputs)
        .await
        .unwrap();
    let prior_event_count = ticket_and_lease_event_count(&cp).await;
    let promotion_cp = cp.clone();
    let error = Box::pin(run_prepared_resume_after_phase_plan(
        &cp,
        prepared,
        ComplianceExecutionOptions::default(),
        crate::workflow::WorkerRuntimeRegistry::new(),
        move |phase_ordinal| {
            let cp = promotion_cp.clone();
            async move {
                assert_eq!(phase_ordinal, 0);
                advance_chain_tip(
                    &cp,
                    selected,
                    "hash-superseded-resume-v2",
                    reprobe_payload("hevc"),
                )
                .await;
                Ok(())
            }
        },
    ))
    .await
    .unwrap_err();
    let current = active_version_id(&cp, selected).await;

    assert_eq!(error.source.code(), "STALE_IDENTITY_EVIDENCE");
    assert!(error.source.to_string().contains(&selected.to_string()));
    assert!(error.source.to_string().contains(&current.to_string()));
    let job_id = latest_job_id(&cp).await;
    assert_eq!(error.partial.as_ref().unwrap().job_id, job_id);
    let report = cp.read_compliance_run_report(job_id).await.unwrap();
    assert!(report.phases.is_empty());
    assert!(report.file_phases.is_empty());
    assert_ne!(job_id, prior_job_id);
    assert_eq!(job_state(&cp, job_id).await, "failed");
    assert_job_opened_then_failed_with_stale_reason(&cp, job_id).await;
    assert_eq!(job_state(&cp, prior_job_id).await, "failed");
    assert_eq!(job_ticket_count(&cp, job_id).await, 0);
    assert_eq!(job_ticket_count(&cp, prior_job_id).await, 1);
    assert_eq!(job_lease_count(&cp, job_id).await, 0);
    assert_eq!(ticket_and_lease_event_count(&cp).await, prior_event_count);
    assert_eq!(
        cp.tickets()
            .get(prior_ticket.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );
    assert_eq!(workflow_effect_counts(&cp, job_id).await, (1, 0, 0));
    assert_eq!(artifact_count(&cp).await, 0);
    let starts = cp
        .workflow_summaries()
        .file_run_starts_for_job(job_id)
        .await
        .unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].starting_file_version_id, selected);
    assert_active_version(&cp, selected, current).await;
}

#[tokio::test]
async fn control_plane_persists_workflow_summary_over_shared_pool() {
    let (cp, _tmp) = cp().await;
    let job = cp
        .open_job(NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();

    cp.workflow_summaries()
        .insert_summary(
            NewWorkflowSummary {
                job_id: job.id,
                branch_count: 2,
                ticket_count: 3,
                dispatch_count: 3,
                retry_count: 0,
                failure_count: 0,
                peak_active_workflow_leases: 1,
                elapsed: Duration::from_millis(5),
                per_operation: json!({ "transcode_video": 1 }),
            },
            T0,
        )
        .await
        .unwrap();

    let summary = cp
        .workflow_summaries()
        .get_summary(job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.job_id, job.id);
    assert_eq!(summary.branch_count, 2);
    assert_eq!(summary.ticket_count, 3);
    assert_eq!(summary.per_operation, json!({ "transcode_video": 1 }));
}

#[tokio::test]
async fn phase_barrier_job_open_rolls_back_job_event_starts_and_seed() {
    let (cp, _tmp) = cp().await;
    let v0 = seed_version(
        &cp,
        "/lib/atomic/movie.mkv",
        "hash-atomic-0",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", v0, 0).await;
    record_file_phase(
        &cp,
        prior,
        0,
        "movie",
        FilePhaseOutcome::Committed,
        Some(v0),
    )
    .await;
    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, v0, "movie").await], 4)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_resume_seed BEFORE INSERT ON workflow_file_phase_summaries \
         BEGIN SELECT RAISE(ABORT, 'forced seed failure'); END",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let before = durable_resume_counts(&cp).await;

    let error = cp
        .open_sliding_file_job(
            &prepared.run_starts,
            prepared.history,
            prepared.seeds,
            &prepared.files,
            4,
        )
        .await
        .unwrap_err();

    assert_eq!(error.code(), "DB_UNREACHABLE");
    assert_eq!(durable_resume_counts(&cp).await, before);
}

#[tokio::test]
async fn zero_phase_run_preserves_seed_file_phases_without_repromotion() {
    use crate::cases::policy::compliance::ComplianceExecutionOptions;
    use crate::workflow::execution::WorkerRuntimeRegistry;

    let (cp, _db) = cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let staging_root = root.join("stage");
    let working = staging_root.join(".committed").join("transcode");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&working).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    let artifact_path = working.join("Movie.default-hevc.hevc.mkv");
    std::fs::write(&artifact_path, b"terminal-bytes").unwrap();
    std::fs::write(out_dir.join("Movie.default-hevc.hevc.mkv"), b"existing").unwrap();
    let version = seed_version(
        &cp,
        &artifact_path.display().to_string(),
        "hash-zero-phase",
        reprobe_payload("hevc"),
    )
    .await;
    let seed_job = open_workflow_job(&cp).await;
    record_file_phase(
        &cp,
        seed_job,
        0,
        "Movie",
        FilePhaseOutcome::Committed,
        Some(version),
    )
    .await;
    let seed_file_phases = cp
        .workflow_summaries()
        .file_phases_for_job(seed_job)
        .await
        .unwrap();
    let policy = policy_with_on_error(None);
    let context = voom_plan::PlanningContext::default();
    let base_draft = file_draft("zero-phase-promotion", &[]);
    let options = ComplianceExecutionOptions {
        output_dir: Some(out_dir),
        ..ComplianceExecutionOptions::default()
    };
    let runner = cp.clone();

    let outcome = cp
        .with_phase_barrier_job(move |job_id| {
            Box::pin(async move {
                runner
                    .drive_phase_loop(
                        PhaseLoopInputs {
                            job_id,
                            policy,
                            context,
                            base_draft,
                            files: Vec::new(),
                            seed_file_phases,
                            options,
                            runtimes: WorkerRuntimeRegistry::new(),
                        },
                        None,
                    )
                    .await
            })
        })
        .await
        .unwrap();

    assert!(
        artifact_path.is_file(),
        "a completed zero-phase path must not re-promote a prior artifact"
    );
    assert_eq!(outcome.file_phases.len(), 1);
    assert_eq!(outcome.file_phases[0].branch_id, "Movie");
    assert_eq!(outcome.file_phases[0].outcome, FilePhaseOutcome::Committed);
    assert_eq!(job_state(&cp, outcome.job_id).await, "succeeded");
}

#[tokio::test]
async fn tool_requirements_fail_before_fresh_or_resume_jobs_open() {
    let (cp, _tmp) = cp().await;
    let source = "policy \"requires ffmpeg\" {\n  metadata {\n    \
        requires_tools: [ffmpeg]\n  }\n  phase inspect {}\n}\n";
    let created = cp
        .create_policy_document("requires-ffmpeg", source)
        .await
        .unwrap();
    let version = seed_version(
        &cp,
        "/lib/tool/movie.mkv",
        "hash-tool",
        reprobe_payload("h264"),
    )
    .await;
    let snapshot = latest_snapshot(&cp, version).await;
    let input = cp
        .create_policy_input_set(file_draft("requires-ffmpeg", &[snapshot]))
        .await
        .unwrap();

    let fresh = cp
        .run_phase_barrier_with_runtimes(
            created.version.id,
            input.id,
            ComplianceExecutionOptions::default(),
            crate::workflow::WorkerRuntimeRegistry::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(fresh.source.code(), "POLICY_EXECUTION_ERROR");
    assert!(fresh.source.to_string().contains("ffmpeg"));
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(jobs, 0, "fresh preflight failure opened a job");

    let prior = open_workflow_job(&cp).await;
    let resumed = cp
        .resume_phase_barrier_with_runtimes(
            prior,
            created.version.id,
            input.id,
            ComplianceExecutionOptions::default(),
            crate::workflow::WorkerRuntimeRegistry::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(resumed.source.code(), "POLICY_EXECUTION_ERROR");
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(jobs, 1, "resume preflight failure opened a new job");
}

#[tokio::test]
async fn only_a_run_with_work_needs_a_worker_for_its_video_settings() {
    let conditional = "  phase first {\n    container mkv\n  }\n  phase video {\n    \
                       depends_on: [first]\n    run_if completed first\n";
    for (codec, start, succeeds) in [
        ("hevc", "  phase video {\n", true),
        ("h264", "  phase video {\n", false),
        ("h264", conditional, false),
    ] {
        let (cp, _tmp) = cp().await;
        let created = cp
            .create_policy_document(
                "video",
                &format!(
                    "policy \"video\" {{\n{start}    transcode video to hevc \
                     {{ encoder: hevc_nvenc preset: p5 cq: 28 }}\n  }}\n}}\n"
                ),
            )
            .await
            .unwrap();
        let mut facts = reprobe_payload(codec);
        facts["container"]["format_name"] = "matroska,webm".into();
        let version = seed_version(&cp, "/lib/work/movie.mkv", "hash-work", facts).await;
        let snapshot = latest_snapshot(&cp, version).await;
        let input = cp
            .create_policy_input_set(file_draft("video", &[snapshot]))
            .await
            .unwrap();

        let ran = cp
            .run_phase_barrier_with_runtimes(
                created.version.id,
                input.id,
                ComplianceExecutionOptions::default(),
                crate::workflow::WorkerRuntimeRegistry::new(),
            )
            .await;
        assert_eq!(ran.is_ok(), succeeds, "{codec}: {ran:?}");
        let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(
            jobs,
            i64::from(succeeds),
            "{codec}: a refused run opens no job"
        );
    }
}
