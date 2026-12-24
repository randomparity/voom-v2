use serde_json::json;
use voom_core::{JobId, TicketOperation};
use voom_policy::TargetRef;
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::tickets::{NewTicket, WorkflowPhaseScope};
use voom_store::repo::execution::workflow_summaries::FilePhaseOutcome;

use crate::cases::cp;
use crate::cases::policy::compliance::ComplianceExecutionOptions;
use crate::workflow::execution::executor::WorkflowFailureDisposition;

use crate::workflow::coordinator::PhaseDispatchFailure;
use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::admission::FileAdmissionGate;
use crate::workflow::coordinator::dispositions::Disposition;
use crate::workflow::coordinator::phase_loop::PhaseLoop;
use crate::workflow::coordinator::run_starts_for_files;
use crate::workflow::coordinator::should_continue_after_dispatch_failure;
use crate::workflow::coordinator::tests::*;

#[test]
fn continue_strategy_rejects_fatal_failure_without_durable_job_transition() {
    let fatal = PhaseDispatchFailure {
        source: voom_core::VoomError::Internal("fatal".to_owned()),
        run_summary: None,
        job_failed: false,
        disposition: WorkflowFailureDisposition::Fatal,
    };
    let isolated = PhaseDispatchFailure {
        source: voom_core::VoomError::Internal("isolated".to_owned()),
        run_summary: None,
        job_failed: false,
        disposition: WorkflowFailureDisposition::IsolatedTicket,
    };

    assert!(!should_continue_after_dispatch_failure(
        &fatal,
        voom_policy::ErrorStrategy::Continue,
    ));
    assert!(should_continue_after_dispatch_failure(
        &isolated,
        voom_policy::ErrorStrategy::Continue,
    ));
}

#[tokio::test]
async fn phase_planning_applies_each_files_modified_gate_decision() {
    let (cp, _tmp) = cp().await;
    let first = seed_version(
        &cp,
        "/lib/gate-plan/first.mkv",
        "hash-gate-plan-first",
        reprobe_payload("h264"),
    )
    .await;
    let second = seed_version(
        &cp,
        "/lib/gate-plan/second.mkv",
        "hash-gate-plan-second",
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
    let mut policy = policy_with_run_if(voom_policy::RunIfTrigger::Modified);
    policy.phases[1].operations = vec![voom_policy::CompiledOperation::ClearTags(
        voom_policy::compiled::CompiledClearTagsOperation {},
    )];
    let phase_loop = PhaseLoop::new(
        &cp,
        PhaseLoopInputs {
            job_id: JobId(1),
            policy,
            context: voom_plan::PlanningContext::default(),
            base_draft: file_draft(
                "gate-planning",
                &files
                    .iter()
                    .map(|file| file.snapshot.clone())
                    .collect::<Vec<_>>(),
            ),
            files: files.clone(),
            seed_file_phases: Vec::new(),
            options: ComplianceExecutionOptions::default(),
            runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
        },
        std::path::PathBuf::new(),
        None,
        FileAdmissionGate::new(),
    );

    let planned = phase_loop
        .plan_phase_for_files("normalize", &files, phase_loop.context.clone())
        .unwrap()
        .planned
        .unwrap();

    assert!(
        planned.plan.nodes.iter().all(|node| {
            let TargetRef::FileVersion { id } = node.target else {
                return false;
            };
            id == first
        }),
        "only the modified file should have phase nodes"
    );
    let Disposition::Skipped = &planned.dispositions[1] else {
        panic!("the unmodified file must be classified as skipped");
    };
}

#[tokio::test]
async fn phase_planning_reports_zero_checks_when_no_files_pass_the_gate() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/gate-plan/unmodified.mkv",
        "hash-gate-plan-unmodified",
        reprobe_payload("h264"),
    )
    .await;
    let mut file = phase_file(&cp, version, "unmodified").await;
    file.phase_history.insert(0, FilePhaseOutcome::Skipped);
    let files = vec![file];
    let mut policy = policy_with_run_if(voom_policy::RunIfTrigger::Modified);
    policy.phases[1].operations = vec![voom_policy::CompiledOperation::ClearTags(
        voom_policy::compiled::CompiledClearTagsOperation {},
    )];
    let phase_loop = PhaseLoop::new(
        &cp,
        PhaseLoopInputs {
            job_id: JobId(1),
            policy,
            context: voom_plan::PlanningContext::default(),
            base_draft: file_draft("gate-planning-none", &[files[0].snapshot.clone()]),
            files: files.clone(),
            seed_file_phases: Vec::new(),
            options: ComplianceExecutionOptions::default(),
            runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
        },
        std::path::PathBuf::new(),
        None,
        FileAdmissionGate::new(),
    );

    let planned = phase_loop
        .plan_phase_for_files("normalize", &files, phase_loop.context.clone())
        .unwrap()
        .planned
        .unwrap();

    assert!(planned.plan.nodes.is_empty());
    assert_eq!(planned.report.summary.total_check_count, 0);
    let Disposition::Skipped = &planned.dispositions[0] else {
        panic!("the unmodified file must be classified as skipped");
    };
}

#[tokio::test]
async fn a_phase_that_cannot_run_as_planned_keeps_its_decisions() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/two-mutations/a.mkv",
        "hash-two-mutations",
        reprobe_payload("h264"),
    )
    .await;
    let files = vec![phase_file(&cp, version, "a").await];
    let policy = voom_policy::compile_policy(
        "policy \"p\" { phase normalize { transcode audio to opus container mkv } }",
    )
    .unwrap()
    .policy;
    let phase_loop = PhaseLoop::new(
        &cp,
        PhaseLoopInputs {
            job_id: JobId(1),
            policy,
            context: voom_plan::PlanningContext::default(),
            base_draft: file_draft("two-mutations", &[files[0].snapshot.clone()]),
            files: files.clone(),
            seed_file_phases: Vec::new(),
            options: ComplianceExecutionOptions::default(),
            runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
        },
        std::path::PathBuf::new(),
        None,
        FileAdmissionGate::new(),
    );

    let decided = phase_loop
        .plan_phase_for_files("normalize", &files, phase_loop.context.clone())
        .unwrap();

    let Err(error) = decided.planned else {
        unreachable!("two file mutations in one phase must be refused");
    };
    assert!(error.to_string().contains("planned 2 file mutations"));
    assert_eq!(decided.decisions.len(), 2);
}

#[tokio::test]
async fn phase_finalization_records_skipped_survivors_gate_history() {
    let (cp, _tmp) = cp().await;
    let skipped_version = seed_version(
        &cp,
        "/lib/gate-finalize/skipped.mkv",
        "hash-gate-finalize-skipped",
        reprobe_payload("h264"),
    )
    .await;
    let committed_parent = seed_version(
        &cp,
        "/lib/gate-finalize/committed.mkv",
        "hash-gate-finalize-parent",
        reprobe_payload("h264"),
    )
    .await;
    let mut skipped = phase_file(&cp, skipped_version, "skipped").await;
    skipped.ordinal = 0;
    let mut committed = phase_file(&cp, committed_parent, "committed").await;
    committed.ordinal = 1;
    let mut files = vec![skipped, committed];
    let starts = run_starts_for_files(&files);
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &files, 2)
        .await
        .unwrap();
    cp.workflow_progress()
        .admit_next_file(job.id, T0)
        .await
        .unwrap()
        .unwrap();
    cp.workflow_progress()
        .admit_next_file(job.id, T0)
        .await
        .unwrap()
        .unwrap();

    cp.finalize_phase(
        job.id,
        0,
        &mut files,
        &[
            Disposition::Skipped,
            Disposition::Planned {
                node_ids: vec!["committed-node".to_owned()],
            },
        ],
    )
    .await
    .unwrap();

    assert_eq!(
        files[0].phase_history.get(&0),
        Some(&FilePhaseOutcome::Skipped)
    );
    assert_eq!(files[1].version_id, committed_parent);
    assert_eq!(
        files[1].phase_history.get(&0),
        Some(&FilePhaseOutcome::Skipped)
    );
}

#[tokio::test]
async fn phase_ticket_lookup_ignores_matching_nodes_from_other_invocations() {
    let (cp, _db) = cp().await;
    let job = cp
        .open_job(NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let mut tickets = Vec::new();
    for workflow_id in [
        format!("workflow-{}-phase-0", job.id.0),
        format!("workflow-{}-phase-1", job.id.0),
    ] {
        tickets.push(
            cp.create_ticket(NewTicket {
                job_id: Some(job.id),
                kind: TicketOperation::new("synthetic.workflow.operation.test").unwrap(),
                priority: 0,
                payload: json!({
                    "workflow_id": workflow_id,
                    "node_id": "policy-node-normalize"
                }),
                max_attempts: 1,
                created_at: T0,
            })
            .await
            .unwrap(),
        );
    }

    let (workflow_id, workflow_pattern) =
        crate::workflow::coordinator::finalize::phase_workflow_scope(job.id, 1);
    let found = cp
        .tickets()
        .ticket_refs_for_workflow_phase(&WorkflowPhaseScope {
            job_id: job.id,
            exact_workflow_id: &workflow_id,
            file_workflow_pattern: &workflow_pattern,
        })
        .await
        .unwrap();

    assert_eq!(
        found
            .iter()
            .map(|r| (r.ticket_id, r.node_id.as_deref()))
            .collect::<Vec<_>>(),
        vec![(tickets[1].id, Some("policy-node-normalize"))]
    );
}

#[tokio::test]
async fn a_kept_original_is_planned_again_only_with_retest() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/kept/movie.mkv",
        "hash-kept",
        reprobe_payload("h264"),
    )
    .await;
    let files = vec![phase_file(&cp, version, "movie").await];
    let policy = transcode_hevc_policy();
    let Some(voom_policy::CompiledOperation::TranscodeVideo(step)) =
        policy.phases[0].operations.first()
    else {
        unreachable!("the policy starts with a video step")
    };
    let record = voom_store::repo::execution::kept_originals::KeptOriginalRecord {
        file_version_id: version,
        settings: voom_plan::kept_video_settings(
            step.resolved_profile.as_ref().unwrap(),
            &step.container,
        )
        .unwrap(),
        kept: json!({"reason": "over_size_limit", "source_bytes": 1000, "result_bytes": 1100,
            "max_size_percent": 100}),
        ticket_id: voom_core::TicketId(1),
        created_at: T0,
    };
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    cp.kept_originals()
        .record_in_tx(&mut tx, &record)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    for retest in [false, true] {
        let phase_loop = PhaseLoop::new(
            &cp,
            PhaseLoopInputs {
                job_id: JobId(1),
                policy: policy.clone(),
                context: voom_plan::PlanningContext::default(),
                base_draft: file_draft("kept", &[files[0].snapshot.clone()]),
                files: files.clone(),
                seed_file_phases: Vec::new(),
                options: ComplianceExecutionOptions {
                    retest,
                    ..ComplianceExecutionOptions::default()
                },
                runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
            },
            std::path::PathBuf::new(),
            None,
            FileAdmissionGate::new(),
        );
        let context = phase_loop.phase_context(&files).await.unwrap();
        let planned = phase_loop
            .plan_phase_for_files(&policy.phases[0].name, &files, context)
            .unwrap()
            .planned
            .unwrap();

        let expected = if retest {
            voom_plan::NodeStatus::Planned
        } else {
            voom_plan::NodeStatus::NoOp
        };
        assert_eq!(planned.plan.nodes[0].status, expected, "retest: {retest}");
    }
}
