use serde_json::json;
use voom_core::FileVersionId;
use voom_policy::TargetRef;
use voom_store::repo::execution::workflow_progress::NewFilePhaseEntry;
use voom_store::repo::execution::workflow_summaries::{FilePhaseOutcome, PhaseOutcome};
use voom_store::repo::media::identity::MediaSnapshot;

use crate::cases::cp;
use crate::cases::policy::compliance::ComplianceExecutionOptions;

use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::dispositions::Disposition;
use crate::workflow::coordinator::planning::classify_phase;
use crate::workflow::coordinator::planning::regenerate_phase_report;
use crate::workflow::coordinator::planning::reject_unpublished_on_error;
use crate::workflow::coordinator::run_starts_for_files;
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn project_media_snapshot_input_round_trips_committed_facts() {
    let (cp, _tmp) = crate::cases::cp().await;
    let version = seed_version(&cp, "/srv/a.mp4", "hash-a", reprobe_payload("h264")).await;
    let snapshot = latest_snapshot(&cp, version).await;

    let input = crate::media_snapshot::planning_input(7, &snapshot);

    assert_eq!(input.ordinal, 7);
    assert_eq!(input.target, TargetRef::FileVersion { id: version });
    assert_eq!(input.container.as_deref(), Some("mp4"));
    assert_eq!(input.video_codec.as_deref(), Some("h264"));
    assert_eq!(input.width, Some(1920));
    assert_eq!(input.height, Some(1080));
    assert_eq!(input.existing_media_snapshot_id, Some(snapshot.id));
    assert_eq!(input.hdr, None);
    assert_eq!(input.bitrate, None);
    assert_eq!(input.duration_millis, None);
    // stream_summary forwards the streams verbatim for the planner's per-stream readers.
    assert_eq!(input.stream_summary["video_stream_count"], json!(1));
    assert_eq!(input.stream_summary["streams"][0]["codec_name"], "h264");
    assert_eq!(input.stream_summary["streams"][1]["kind"], "audio");
}

#[test]
fn project_media_snapshot_input_preserves_missing_stream_inventory() {
    let snapshot = MediaSnapshot {
        id: voom_core::MediaSnapshotId(1),
        file_version_id: FileVersionId(1),
        probed_by: None,
        probed_at: T0,
        payload: json!({}),
    };

    let input = crate::media_snapshot::planning_input(1, &snapshot);

    assert!(input.stream_summary.get("streams").is_none());
    assert_eq!(input.stream_summary["video_stream_count"], 0);
}

#[test]
fn regenerated_phase_report_canonicalizes_probe_container() {
    let snapshot = MediaSnapshot {
        id: voom_core::MediaSnapshotId(1),
        file_version_id: FileVersionId(1),
        probed_by: None,
        probed_at: T0,
        payload: json!({
            "container": {"format_name": "matroska,webm"},
            "streams": [
                {"id": "stream-0", "index": 0, "kind": "video", "codec_name": "h264"}
            ]
        }),
    };
    let policy = voom_policy::compile_policy(
        "policy \"canonical container\" { phase normalize { container mkv } }",
    )
    .unwrap()
    .policy;
    let report = regenerate_phase_report(
        &policy,
        &voom_plan::PlanningContext::default(),
        &file_draft(
            "canonical-container-report",
            std::slice::from_ref(&snapshot),
        ),
        "normalize",
        &[(1, snapshot)],
        &[true],
    )
    .unwrap();
    let check = &report.report["checks"][0];

    assert_eq!(check["check_status"], "compliant");
    assert_eq!(check["observed_state"]["container"], "mkv");
}

#[test]
fn regenerated_phase_report_blocks_malformed_probe_container() {
    let snapshot = MediaSnapshot {
        id: voom_core::MediaSnapshotId(1),
        file_version_id: FileVersionId(1),
        probed_by: None,
        probed_at: T0,
        payload: json!({
            "container": {"format_name": 42},
            "streams": [
                {"id": "stream-0", "index": 0, "kind": "video", "codec_name": "h264"}
            ]
        }),
    };
    let policy = voom_policy::compile_policy(
        "policy \"malformed container\" { phase normalize { container mkv } }",
    )
    .unwrap()
    .policy;
    let report = regenerate_phase_report(
        &policy,
        &voom_plan::PlanningContext::default(),
        &file_draft(
            "malformed-container-report",
            std::slice::from_ref(&snapshot),
        ),
        "normalize",
        &[(1, snapshot)],
        &[true],
    )
    .unwrap();
    let check = &report.report["checks"][0];

    assert_eq!(check["check_status"], "blocked");
    assert_eq!(check["reason"], "snapshot container is unknown");
    assert_eq!(check["execution_eligibility"], "blocked");
}

#[tokio::test]
async fn classify_phase_keeps_later_planned_operation_after_earlier_no_op() {
    let (cp, _tmp) = crate::cases::cp().await;
    let payload = json!({
        "format": "sprint16-v1",
        "probe": { "provider": "ffprobe", "provider_version": "7.0" },
        "container": { "format_name": "mkv" },
        "streams": [
            {
                "id": "stream-0",
                "index": 0,
                "kind": "video",
                "codec_name": "hevc"
            },
            {
                "id": "stream-1",
                "index": 1,
                "kind": "audio",
                "codec_name": "eac3",
                "channels": 6,
                "language": "eng"
            }
        ]
    });
    let version = seed_version(&cp, "/srv/multi-operation.mkv", "multi-operation", payload).await;
    let file = phase_file(&cp, version, "multi-operation").await;
    let policy = voom_policy::compile_policy(
        "policy \"multi operation\" { phase audio { \
         transcode audio to eac3 where language in [\"eng\"] \
         synthesize audio from channels >= 6 { codec aac channels 2 } \
         } }",
    )
    .unwrap()
    .policy;
    let plan = voom_plan::plan_phase(
        voom_plan::PlanningRequest {
            policy,
            input: file_draft("multi-operation", std::slice::from_ref(&file.snapshot)),
            context: voom_plan::PlanningContext::default(),
        },
        "audio",
    )
    .unwrap();

    let dispositions = classify_phase(std::slice::from_ref(&file), &plan).unwrap();

    let Disposition::Planned { node_ids } = &dispositions[0] else {
        panic!("a later planned operation must make the file planned");
    };
    assert_eq!(node_ids.len(), 1);
    assert_eq!(
        plan.nodes
            .iter()
            .find(|node| node.node_id == node_ids[0])
            .unwrap()
            .status,
        voom_plan::NodeStatus::Planned
    );
}

#[tokio::test]
async fn synthesis_without_a_matching_source_skips_the_file_instead_of_blocking_it() {
    let (cp, _tmp) = cp().await;
    let payload = json!({
        "format": "sprint16-v1",
        "probe": { "provider": "ffprobe", "provider_version": "7.0" },
        "container": { "format_name": "mkv" },
        "streams": [
            { "id": "stream-0", "index": 0, "kind": "video", "codec_name": "hevc" },
            {
                "id": "stream-1",
                "index": 1,
                "kind": "audio",
                "codec_name": "eac3",
                "channels": 2,
                "language": "eng"
            }
        ]
    });
    let version = seed_version(&cp, "/srv/stereo.mkv", "stereo", payload).await;
    let file = phase_file(&cp, version, "stereo").await;
    let policy = voom_policy::compile_policy(
        "policy \"stereo companion\" { phase audio { \
         synthesize audio from channels >= 6 { codec aac channels 2 } \
         } }",
    )
    .unwrap()
    .policy;
    let plan = voom_plan::plan_phase(
        voom_plan::PlanningRequest {
            policy,
            input: file_draft("stereo", std::slice::from_ref(&file.snapshot)),
            context: voom_plan::PlanningContext::default(),
        },
        "audio",
    )
    .unwrap();

    let dispositions = classify_phase(std::slice::from_ref(&file), &plan).unwrap();

    let [Disposition::Skipped] = dispositions.as_slice() else {
        panic!("a file without a matching source must survive to later phases");
    };
}

#[test]
fn reject_unpublished_on_error_rejects_skip() {
    let err = reject_unpublished_on_error(&policy_with_on_error(Some(
        voom_policy::ErrorStrategy::Skip,
    )))
    .unwrap_err();
    assert_eq!(err.code(), "POLICY_VALIDATION_ERROR");
    assert!(err.to_string().contains("normalize"));
    assert!(err.to_string().contains("skip"));
}

#[test]
fn reject_unpublished_on_error_allows_published_strategies_and_unset() {
    assert!(
        reject_unpublished_on_error(&policy_with_on_error(Some(
            voom_policy::ErrorStrategy::Continue
        )))
        .is_ok()
    );
    assert!(
        reject_unpublished_on_error(&policy_with_on_error(Some(
            voom_policy::ErrorStrategy::Abort
        )))
        .is_ok()
    );
    assert!(reject_unpublished_on_error(&policy_with_on_error(None)).is_ok());
}

#[tokio::test]
async fn phase_outcome_matches_completion_rows_to_entered_branches() {
    let (cp, _tmp) = cp().await;
    let seeded_version = seed_version(
        &cp,
        "/lib/report/seed.mkv",
        "hash-report-seed",
        reprobe_payload("h264"),
    )
    .await;
    let completed_version = seed_version(
        &cp,
        "/lib/report/completed.mkv",
        "hash-report-completed",
        reprobe_payload("h264"),
    )
    .await;
    let failed_version = seed_version(
        &cp,
        "/lib/report/failed.mkv",
        "hash-report-failed",
        reprobe_payload("h264"),
    )
    .await;
    let mut files = vec![
        phase_file(&cp, seeded_version, "seed").await,
        phase_file(&cp, completed_version, "completed").await,
        phase_file(&cp, failed_version, "failed").await,
    ];
    for (ordinal, file) in files.iter_mut().enumerate() {
        file.ordinal = u32::try_from(ordinal).unwrap();
    }
    let starts = run_starts_for_files(&files);
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &files, 4)
        .await
        .unwrap();
    for _ in &files {
        cp.workflow_progress()
            .admit_next_file(job.id, T0)
            .await
            .unwrap()
            .unwrap();
    }
    record_file_phase(
        &cp,
        job.id,
        0,
        "seed",
        FilePhaseOutcome::Committed,
        Some(seeded_version),
    )
    .await;
    record_file_phase(
        &cp,
        job.id,
        0,
        "completed",
        FilePhaseOutcome::Committed,
        Some(completed_version),
    )
    .await;
    for file in files.iter().filter(|file| file.branch_id != "seed") {
        cp.workflow_progress()
            .upsert_file_phase_entry(
                NewFilePhaseEntry {
                    job_id: job.id,
                    phase_ordinal: 0,
                    branch_id: file.branch_id.clone(),
                    media_snapshot_id: file.snapshot.id,
                    gate_admitted: true,
                },
                T0,
            )
            .await
            .unwrap();
    }
    let inputs = PhaseLoopInputs {
        job_id: job.id,
        policy: policy_with_on_error(None),
        context: voom_plan::PlanningContext::default(),
        base_draft: file_draft(
            "branch-keyed-outcomes",
            &files
                .iter()
                .map(|file| file.snapshot.clone())
                .collect::<Vec<_>>(),
        ),
        files,
        seed_file_phases: Vec::new(),
        options: ComplianceExecutionOptions::default(),
        runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
    };

    let (phases, _) = cp.persist_sliding_phase_summaries(&inputs).await.unwrap();

    assert_eq!(phases.len(), 1);
    assert_eq!(phases[0].outcome, PhaseOutcome::PartiallyCommitted);
}

async fn report_status_of_a_kept_video(kept_by_this_job: bool, retest: bool) -> String {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/report/kept.mkv",
        "hash-report-kept",
        reprobe_payload("h264"),
    )
    .await;
    let file = phase_file(&cp, version, "kept").await;
    let files = vec![file.clone()];
    let (job, _) = cp
        .open_sliding_file_job(
            &run_starts_for_files(&files),
            Vec::new(),
            Vec::new(),
            &files,
            1,
        )
        .await
        .unwrap();
    cp.workflow_progress()
        .upsert_file_phase_entry(
            NewFilePhaseEntry {
                job_id: job.id,
                phase_ordinal: 0,
                branch_id: file.branch_id.clone(),
                media_snapshot_id: file.snapshot.id,
                gate_admitted: true,
            },
            T0,
        )
        .await
        .unwrap();
    let ticket: i64 = sqlx::query_scalar(
        "INSERT INTO tickets (job_id, kind, state, payload, attempt, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         VALUES (?, 'test', 'succeeded', '{}', 1, 1, '1970-01-01T00:00:00Z', \
             '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z') RETURNING id",
    )
    .bind(i64::try_from(job.id.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    let ticket = u64::try_from(ticket).unwrap();
    let policy = transcode_hevc_policy();
    let kept_by = ticket + u64::from(!kept_by_this_job);
    remember_kept(&cp, &policy, version, voom_core::TicketId(kept_by)).await;
    let inputs = PhaseLoopInputs {
        job_id: job.id,
        policy,
        context: voom_plan::PlanningContext::default(),
        base_draft: file_draft("kept-report", std::slice::from_ref(&file.snapshot)),
        files,
        seed_file_phases: Vec::new(),
        options: ComplianceExecutionOptions {
            retest,
            ..ComplianceExecutionOptions::default()
        },
        runtimes: crate::workflow::WorkerRuntimeRegistry::new(),
    };

    let (phases, _) = cp.persist_sliding_phase_summaries(&inputs).await.unwrap();

    let report = phases[0].report.as_ref().unwrap();
    report.report["checks"][0]["check_status"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_retest_report_shows_only_what_this_job_kept() {
    for (kept_by_this_job, retest, expected) in [
        (false, false, "compliant"),
        (false, true, "noncompliant"),
        (true, true, "compliant"),
    ] {
        assert_eq!(
            report_status_of_a_kept_video(kept_by_this_job, retest).await,
            expected,
            "kept by this job: {kept_by_this_job}, retest: {retest}"
        );
    }
}
