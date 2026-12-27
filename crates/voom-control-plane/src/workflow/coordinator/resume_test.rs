use std::collections::BTreeMap;

use serde_json::{Value, json};
use time::format_description::well_known::Iso8601;
use voom_core::{FileVersionId, JobId};
use voom_policy::load_policy_fixture;
use voom_store::repo::execution::tickets::TicketState;
use voom_store::repo::execution::workflow_progress::{
    FileAdmissionTier, FileProgressState, NewFileProgress,
};
use voom_store::repo::execution::workflow_summaries::{
    FilePhaseOutcome, NewFileRunHistory, NewFileRunStart,
};
use voom_store::repo::media::identity::{NewFileVersion, ProducedBy};

use crate::cases::cp;
use crate::cases::policy::compliance::ComplianceExecutionOptions;

use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::PreparedResumeRunInputs;
use crate::workflow::coordinator::finalize::ProducedRefs;
use crate::workflow::coordinator::resume::{PreparedResumeSeed, ResumedJob};
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn active_version_with_snapshot_picks_latest_committed_tip() {
    let (cp, _tmp) = crate::cases::cp().await;
    let v1 = seed_version(&cp, "/srv/b.mkv", "hash-b1", reprobe_payload("hevc")).await;
    let asset_id = cp
        .identity()
        .get_file_version(v1)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let v2 = cp
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash: "hash-b2".to_owned(),
            size_bytes: 2048,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(v1),
            created_at: T0,
        })
        .await
        .unwrap();
    let v2_snapshot = cp
        .record_media_snapshot(v2.id, None, reprobe_payload("h264"), T0)
        .await
        .unwrap();

    let (tip, snapshot) = cp
        .identity()
        .get_active_version_with_snapshot(asset_id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(tip.id, v2.id);
    assert_eq!(snapshot.id, v2_snapshot.id);
    assert_eq!(snapshot.payload["streams"][0]["codec_name"], "h264");
}

#[tokio::test]
async fn active_version_with_snapshot_skips_retired_tip() {
    let (cp, _tmp) = cp().await;
    let v1 = seed_version(&cp, "/srv/c.mkv", "hash-c1", reprobe_payload("hevc")).await;
    let v1_snapshot = latest_snapshot(&cp, v1).await;
    let asset_id = cp
        .identity()
        .get_file_version(v1)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let v2 = cp
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash: "hash-c2".to_owned(),
            size_bytes: 2048,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(v1),
            created_at: T0,
        })
        .await
        .unwrap();
    cp.record_media_snapshot(v2.id, None, reprobe_payload("h264"), T0)
        .await
        .unwrap();
    let retired_at = T0.format(&Iso8601::DEFAULT).unwrap();
    sqlx::query("UPDATE file_versions SET retired_at = ? WHERE id = ?")
        .bind(&retired_at)
        .bind(i64::try_from(v2.id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();

    let (tip, snapshot) = cp
        .identity()
        .get_active_version_with_snapshot(asset_id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(tip.id, v1);
    assert_eq!(snapshot.id, v1_snapshot.id);
}

#[tokio::test]
async fn active_version_with_snapshot_returns_none_for_unknown_asset() {
    let (cp, _tmp) = cp().await;

    let result = cp
        .identity()
        .get_active_version_with_snapshot(voom_core::FileAssetId(9_999))
        .await
        .unwrap();

    assert!(result.is_none());
}

#[tokio::test]
async fn reconcile_resume_resumes_after_highest_recorded_phase() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await;
    let v = seed_version(&cp, "/lib/r/movie.mkv", "hash-r1", reprobe_payload("h264")).await;
    record_run_start(&cp, prior, "movie", v, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Committed, Some(v)).await;
    record_file_phase(&cp, prior, 1, "movie", FilePhaseOutcome::Committed, Some(v)).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, v, "movie").await], 4)
        .await
        .unwrap();

    assert_eq!(prepared.files.len(), 1);
    assert_eq!(
        prepared.files[0].resume_ordinal, 2,
        "highest recorded (1) + 1"
    );
    assert_eq!(
        prepared.seeds.len(),
        2,
        "terminalization retains both committed phase rows"
    );
    assert_eq!(prepared.run_starts[0].starting_phase_ordinal, 2);
}

#[tokio::test]
async fn resume_carries_phase_history_across_repeated_new_jobs() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await;
    let version = seed_version(
        &cp,
        "/lib/history-carry/movie.mkv",
        "hash-history-carry",
        reprobe_payload("h264"),
    )
    .await;
    record_run_start(&cp, prior, "movie", version, 0).await;
    record_file_phase(
        &cp,
        prior,
        0,
        "movie",
        FilePhaseOutcome::Committed,
        Some(version),
    )
    .await;
    record_file_phase(&cp, prior, 1, "movie", FilePhaseOutcome::Skipped, None).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 4)
        .await
        .unwrap();
    assert_eq!(
        prepared.files[0].phase_history,
        BTreeMap::from([
            (0, FilePhaseOutcome::Committed),
            (1, FilePhaseOutcome::Skipped),
        ])
    );
    assert_eq!(
        prepared.history,
        vec![
            NewFileRunHistory {
                branch_id: "movie".to_owned(),
                phase_ordinal: 0,
                outcome: FilePhaseOutcome::Committed,
            },
            NewFileRunHistory {
                branch_id: "movie".to_owned(),
                phase_ordinal: 1,
                outcome: FilePhaseOutcome::Skipped,
            },
        ]
    );

    let (next_job, _) = cp
        .open_sliding_file_job(
            &prepared.run_starts,
            prepared.history.clone(),
            prepared.seeds,
            &prepared.files,
            4,
        )
        .await
        .unwrap();
    let repeated = cp
        .prepare_resume(
            next_job.id,
            vec![phase_file(&cp, version, "movie").await],
            4,
        )
        .await
        .unwrap();

    assert_eq!(
        repeated.files[0].phase_history,
        prepared.files[0].phase_history
    );
    assert_eq!(repeated.history, prepared.history);
    assert_eq!(repeated.files[0].resume_ordinal, 2);
}

#[tokio::test]
async fn repeated_resume_preserves_completed_and_incomplete_branch_sets() {
    let (cp, _tmp) = cp().await;
    let completed = seed_version(
        &cp,
        "/lib/repeated/completed.mkv",
        "hash-repeated-completed",
        reprobe_payload("h264"),
    )
    .await;
    let incomplete = seed_version(
        &cp,
        "/lib/repeated/incomplete.mkv",
        "hash-repeated-incomplete",
        reprobe_payload("h264"),
    )
    .await;
    let first_job = open_workflow_job(&cp).await;
    record_run_starts(
        &cp,
        first_job,
        vec![
            NewFileRunStart {
                branch_id: "completed".to_owned(),
                starting_file_version_id: completed,
                starting_phase_ordinal: 0,
            },
            NewFileRunStart {
                branch_id: "incomplete".to_owned(),
                starting_file_version_id: incomplete,
                starting_phase_ordinal: 0,
            },
        ],
    )
    .await;
    record_file_phase(
        &cp,
        first_job,
        0,
        "completed",
        FilePhaseOutcome::Blocked,
        None,
    )
    .await;
    cp.workflow_progress()
        .begin_file_terminalization(first_job, "completed")
        .await
        .unwrap();
    cp.workflow_progress()
        .mark_file_terminal(first_job, "completed", T0)
        .await
        .unwrap();
    record_file_phase(
        &cp,
        first_job,
        0,
        "incomplete",
        FilePhaseOutcome::Committed,
        Some(incomplete),
    )
    .await;
    let first_preparation = cp
        .prepare_resume(
            first_job,
            vec![
                phase_file(&cp, completed, "completed").await,
                phase_file(&cp, incomplete, "incomplete").await,
            ],
            2,
        )
        .await
        .unwrap();
    assert_eq!(first_preparation.run_starts.len(), 2);
    assert_eq!(first_preparation.files.len(), 1);
    let (second_job, _) = cp
        .open_resumed_file_job(
            &first_preparation.run_starts,
            first_preparation.history,
            first_preparation.seeds,
            &first_preparation.files,
            Some(ResumedJob {
                prior_job_id: first_preparation.prior_job_id,
                terminal_progress: first_preparation.terminal_progress,
            }),
            4,
        )
        .await
        .unwrap();

    let repeated = cp
        .prepare_resume(
            second_job.id,
            vec![
                phase_file(&cp, completed, "completed").await,
                phase_file(&cp, incomplete, "incomplete").await,
            ],
            2,
        )
        .await
        .unwrap();

    assert_eq!(repeated.run_starts.len(), 2);
    assert_eq!(repeated.files.len(), 1);
    assert_eq!(repeated.files[0].branch_id, "incomplete");
}

/// Gives the blocked row of `branch` a ticket in `state` and finishes the file.
async fn end_with_ticket(
    cp: &crate::ControlPlane,
    job: JobId,
    (phase, branch): (u32, &str),
    version: FileVersionId,
    state: TicketState,
) {
    let ticket = phase_node_ticket(cp, job, phase, branch, version.0, state).await;
    let updated = sqlx::query(
        "UPDATE workflow_file_phase_summaries SET ticket_ids = json_array(?) \
         WHERE job_id = ? AND branch_id = ? AND phase_ordinal = ?",
    )
    .bind(i64::try_from(ticket.0).unwrap())
    .bind(i64::try_from(job.0).unwrap())
    .bind(branch)
    .bind(phase)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let progress = cp.workflow_progress();
    progress
        .begin_file_terminalization(job, branch)
        .await
        .unwrap();
    progress.mark_file_terminal(job, branch, T0).await.unwrap();
}

/// #1313: only a file whose step failed is tried again, from the phase of that step.
#[tokio::test]
async fn a_failed_step_is_tried_again_after_the_finished_phases() {
    let (cp, _tmp) = cp().await;
    let mut versions = Vec::new();
    let mut starts = Vec::new();
    for (branch, starting_phase_ordinal) in [("failed", 0), ("refused", 0)] {
        let path = format!("/lib/again/{branch}.mkv");
        let version = seed_version(&cp, &path, branch, reprobe_payload("h264")).await;
        versions.push(version);
        starts.push(NewFileRunStart {
            branch_id: branch.to_owned(),
            starting_file_version_id: version,
            starting_phase_ordinal,
        });
    }
    let prior = open_workflow_job(&cp).await;
    record_run_starts(&cp, prior, starts).await;
    for branch in ["failed", "refused"] {
        record_file_phase(&cp, prior, 0, branch, FilePhaseOutcome::Skipped, None).await;
        record_file_phase(&cp, prior, 1, branch, FilePhaseOutcome::Blocked, None).await;
    }
    end_with_ticket(&cp, prior, (1, "failed"), versions[0], TicketState::Failed).await;
    // The policy refused the other one before any step was planned.
    let progress = cp.workflow_progress();
    progress
        .begin_file_terminalization(prior, "refused")
        .await
        .unwrap();
    progress
        .mark_file_terminal(prior, "refused", T0)
        .await
        .unwrap();
    let files = vec![
        phase_file(&cp, versions[0], "failed").await,
        phase_file(&cp, versions[1], "refused").await,
    ];

    let prepared = cp.prepare_resume(prior, files, 3).await.unwrap();

    let [file] = &prepared.files[..] else {
        unreachable!("one file is tried again: {:?}", prepared.files)
    };
    assert_eq!(
        (file.branch_id.as_str(), file.resume_ordinal),
        ("failed", 1)
    );
    assert_eq!(
        file.phase_history,
        BTreeMap::from([(0, FilePhaseOutcome::Skipped)])
    );
    assert_eq!(prepared.terminal_progress.len(), 1);
    assert_eq!(prepared.terminal_progress[0].branch_id, "refused");
    let seeds: Vec<_> = prepared
        .seeds
        .iter()
        .map(|seed| (seed.branch_id.as_str(), seed.phase_ordinal, seed.outcome))
        .collect();
    assert_eq!(
        seeds,
        [
            ("failed", 0, FilePhaseOutcome::Skipped),
            ("refused", 0, FilePhaseOutcome::Skipped),
            ("refused", 1, FilePhaseOutcome::Blocked),
        ]
    );
    assert_eq!(prepared.history.len(), 3);
    let starts: Vec<_> = prepared
        .run_starts
        .iter()
        .map(|start| start.starting_phase_ordinal)
        .collect();
    assert_eq!(starts, [1, 3]);

    // The run that this opens can be interrupted and resumed as well.
    let (next, _) = cp
        .open_resumed_file_job(
            &prepared.run_starts,
            prepared.history,
            prepared.seeds,
            &prepared.files,
            Some(ResumedJob {
                prior_job_id: prepared.prior_job_id,
                terminal_progress: prepared.terminal_progress,
            }),
            4,
        )
        .await
        .unwrap();
    let files = vec![
        phase_file(&cp, versions[0], "failed").await,
        phase_file(&cp, versions[1], "refused").await,
    ];
    let again = cp.prepare_resume(next.id, files, 3).await.unwrap();
    assert_eq!(again.files.len(), 1);
    assert_eq!(again.files[0].resume_ordinal, 1);
}

/// Runs resumed before #1313 carried the failed row on instead of trying the step again.
#[tokio::test]
async fn a_failure_that_an_earlier_resume_carried_on_is_tried_again() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(&cp, "/lib/old/movie.mkv", "old", reprobe_payload("h264")).await;
    let first = open_workflow_job(&cp).await;
    let ticket = phase_node_ticket(&cp, first, 1, "movie", version.0, TicketState::Failed).await;
    let outcome = FilePhaseOutcome::Blocked;
    let (prior, _) = cp
        .open_resumed_file_job(
            &[NewFileRunStart {
                branch_id: "movie".to_owned(),
                starting_file_version_id: version,
                starting_phase_ordinal: 3,
            }],
            vec![NewFileRunHistory {
                branch_id: "movie".to_owned(),
                phase_ordinal: 1,
                outcome,
            }],
            vec![PreparedResumeSeed {
                phase_ordinal: 1,
                branch_id: "movie".to_owned(),
                ticket_ids: vec![ticket],
                produced: ProducedRefs::default(),
                outcome,
            }],
            &[],
            Some(ResumedJob {
                prior_job_id: first,
                terminal_progress: vec![NewFileProgress {
                    branch_id: "movie".to_owned(),
                    input_ordinal: 0,
                    admission_tier: FileAdmissionTier::Pending,
                    next_phase_ordinal: 3,
                }],
            }),
            4,
        )
        .await
        .unwrap();

    let prepared = cp
        .prepare_resume(prior.id, vec![phase_file(&cp, version, "movie").await], 3)
        .await
        .unwrap();

    assert_eq!(prepared.files[0].resume_ordinal, 1);
    assert!(prepared.history.is_empty());
    assert!(prepared.seeds.is_empty());
}

/// Files of a stopped run whose first phase made a new version. In that phase another step of
/// `recorded` failed, and one of `stopped` was still running. `next` had
/// nothing to do, but the run stopped before it was finished.
async fn seed_half_done_files(cp: &crate::ControlPlane) -> (JobId, Vec<FileVersionId>) {
    let branches = ["recorded", "stopped", "next"];
    let mut versions = Vec::new();
    let mut starts = Vec::new();
    for branch in branches {
        let path = format!("/lib/half/{branch}.mkv");
        let version = seed_version(cp, &path, branch, reprobe_payload("h264")).await;
        versions.push(version);
        starts.push(NewFileRunStart {
            branch_id: branch.to_owned(),
            starting_file_version_id: version,
            starting_phase_ordinal: 0,
        });
    }
    let prior = open_workflow_job(cp).await;
    record_run_starts(cp, prior, starts).await;
    record_file_phase(cp, prior, 0, "recorded", FilePhaseOutcome::Blocked, None).await;
    end_with_ticket(cp, prior, (0, "recorded"), versions[0], TicketState::Failed).await;
    for (node, state) in [
        ("made", TicketState::Succeeded),
        ("running", TicketState::Leased),
    ] {
        phase_node_ticket(cp, prior, 0, node, versions[1].0, state).await;
    }
    record_file_phase(cp, prior, 0, "next", FilePhaseOutcome::Skipped, None).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "next")
        .await
        .unwrap();
    for branch in 0..2 {
        let hash = format!("{}-new", branches[branch]);
        advance_chain_tip(cp, versions[branch], &hash, reprobe_payload("hevc")).await;
    }
    (prior, versions)
}

async fn half_done_phase_files(
    cp: &crate::ControlPlane,
    versions: &[FileVersionId],
) -> Vec<crate::workflow::coordinator::PhaseFile> {
    let mut files = Vec::new();
    for (version, branch) in versions.iter().zip(["recorded", "stopped", "next"]) {
        files.push(phase_file(cp, *version, branch).await);
    }
    files
}

/// #1313: the missing step would begin with the new version, so only this file is left out. The
/// others go on, and the run tells why it did not finish all files.
#[tokio::test]
async fn a_half_done_file_is_left_out_of_each_resume_alone() {
    let (cp, _tmp) = cp().await;
    let (mut prior, versions) = seed_half_done_files(&cp).await;

    for attempt in 0..3 {
        let files = half_done_phase_files(&cp, &versions).await;
        let snapshot = files[2].snapshot.clone();
        let preparation = cp.prepare_resume(prior, files, 1).await.unwrap();
        // The other file is finished by the first resume. The later ones have nothing to do.
        assert_eq!(preparation.files.len(), usize::from(attempt == 0));
        assert!(
            preparation
                .files
                .iter()
                .all(|file| file.branch_id == "next")
        );

        let error = cp
            .run_prepared_resume_phase_barrier(
                PreparedResumeRunInputs {
                    policy: policy_with_on_error(None),
                    context: voom_plan::PlanningContext::default(),
                    base_draft: file_draft("half-done", &[snapshot]),
                    preparation,
                },
                ComplianceExecutionOptions::default(),
                crate::workflow::WorkerRuntimeRegistry::new(),
            )
            .await
            .unwrap_err();

        let reason = error.source.to_string();
        for branch in ["recorded", "stopped"] {
            let named = format!("file {branch} cannot be resumed: phase 0 made its version");
            assert!(reason.contains(&named), "{reason}");
        }
        let partial = error.partial.unwrap();
        let outcomes: BTreeMap<_, _> = partial
            .file_phases
            .iter()
            .map(|row| (row.branch_id.as_str(), row.outcome))
            .collect();
        assert_eq!(
            outcomes,
            BTreeMap::from([
                ("next", FilePhaseOutcome::Skipped),
                ("recorded", FilePhaseOutcome::Blocked),
                ("stopped", FilePhaseOutcome::Blocked),
            ])
        );
        let job = cp.jobs().get(partial.job_id).await.unwrap().unwrap();
        assert_eq!(
            job.state,
            voom_store::repo::execution::jobs::JobState::Failed
        );
        for branch in ["next", "recorded", "stopped"] {
            let progress = cp
                .workflow_progress()
                .file_progress(partial.job_id, branch)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(progress.state, FileProgressState::Terminal, "{branch}");
        }
        prior = partial.job_id;
    }

    // #1340: without the new versions the files are back at the start of the phase, also if a node
    // finished the running step in the meantime.
    sqlx::query("UPDATE tickets SET state = 'succeeded' WHERE state = 'leased'")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query("UPDATE file_versions SET retired_at = created_at WHERE id > ?")
        .bind(i64::try_from(versions[2].0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let files = half_done_phase_files(&cp, &versions).await;
    let preparation = cp.prepare_resume(prior, files, 1).await.unwrap();
    let going_on: Vec<_> = preparation
        .files
        .iter()
        .map(|file| (file.branch_id.as_str(), file.resume_ordinal))
        .collect();
    assert_eq!(going_on, [("recorded", 0), ("stopped", 0)]);
}

async fn retire_version(cp: &crate::ControlPlane, version: FileVersionId) {
    sqlx::query("UPDATE file_versions SET retired_at = created_at WHERE id = ?")
        .bind(i64::try_from(version.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

/// #1323: the file is back at its original, but its phases are recorded as done. The other files go
/// on, and a file that was finished stays finished.
#[tokio::test]
async fn a_file_whose_result_is_lost_is_left_out_of_each_resume() {
    let (cp, _tmp) = cp().await;
    let branches = ["finished", "unfinished", "next"];
    let mut versions = Vec::new();
    let mut starts = Vec::new();
    for branch in branches {
        let path = format!("/lib/lost/{branch}.mkv");
        let version = seed_version(&cp, &path, branch, reprobe_payload("h264")).await;
        versions.push(version);
        starts.push(NewFileRunStart {
            branch_id: branch.to_owned(),
            starting_file_version_id: version,
            starting_phase_ordinal: 0,
        });
    }
    let mut prior = open_workflow_job(&cp).await;
    record_run_starts(&cp, prior, starts).await;
    for (branch, version) in branches.iter().zip(&versions).take(2) {
        let hash = format!("{branch}-new");
        let made = advance_chain_tip(&cp, *version, &hash, reprobe_payload("hevc")).await;
        let committed = FilePhaseOutcome::Committed;
        record_file_phase(&cp, prior, 0, branch, committed, Some(made)).await;
        retire_version(&cp, made).await;
    }
    record_file_phase(&cp, prior, 0, "next", FilePhaseOutcome::Skipped, None).await;
    for branch in branches {
        cp.workflow_progress()
            .begin_file_terminalization(prior, branch)
            .await
            .unwrap();
    }
    cp.workflow_progress()
        .mark_file_terminal(prior, "finished", T0)
        .await
        .unwrap();

    for attempt in 0..3 {
        if attempt == 2 {
            // The result is there again. Its phases would never deliver it.
            sqlx::query("UPDATE file_versions SET retired_at = NULL WHERE id = 5")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            versions[1] = FileVersionId(5);
        }
        let mut files = Vec::new();
        for (version, branch) in versions.iter().zip(branches) {
            files.push(phase_file(&cp, *version, branch).await);
        }
        let snapshot = files[2].snapshot.clone();
        let preparation = cp.prepare_resume(prior, files, 1).await.unwrap();
        let going_on: Vec<_> = preparation
            .files
            .iter()
            .map(|file| &file.branch_id)
            .collect();
        let expected: &[&str] = if attempt == 0 { &["next"] } else { &[] };
        assert_eq!(going_on, expected);

        let error = cp
            .run_prepared_resume_phase_barrier(
                PreparedResumeRunInputs {
                    policy: policy_with_on_error(None),
                    context: voom_plan::PlanningContext::default(),
                    base_draft: file_draft("lost", &[snapshot]),
                    preparation,
                },
                ComplianceExecutionOptions::default(),
                crate::workflow::WorkerRuntimeRegistry::new(),
            )
            .await
            .unwrap_err();

        let reason = error.source.to_string();
        let expected = [
            "its converted file, version 5, is gone or has changed; a new run works on version 2 \
             again",
            "an earlier resume left it out, because the result of its phases was lost or outdated; \
             start a new run",
        ][attempt.min(1)];
        let expected = format!("file unfinished cannot be resumed: {expected}");
        assert!(reason.contains(&expected), "{reason}");
        prior = error.partial.unwrap().job_id;
        for branch in branches {
            let progress = cp.workflow_progress().file_progress(prior, branch).await;
            let state = progress.unwrap().unwrap().state;
            assert_eq!(state, FileProgressState::Terminal, "{branch}");
        }
    }
}

/// Issue #1341: the output of a new run names a film to finish with a resume of the old job. That
/// resume was refused when the new run had converted another film of the job.
#[tokio::test]
async fn a_resume_leaves_out_files_that_another_job_has_converted_since() {
    let (cp, _tmp) = cp().await;
    let branches = ["finished", "next", "waiting", "done"];
    let mut versions = Vec::new();
    let mut starts = Vec::new();
    for branch in branches {
        let path = format!("/lib/since/{branch}.mkv");
        let version = seed_version(&cp, &path, branch, reprobe_payload("h264")).await;
        versions.push(version);
        starts.push(NewFileRunStart {
            branch_id: branch.to_owned(),
            starting_file_version_id: version,
            starting_phase_ordinal: 0,
        });
    }
    let mut prior = open_workflow_job(&cp).await;
    record_run_starts(&cp, prior, starts.clone()).await;
    for branch in &branches[..2] {
        record_file_phase(&cp, prior, 0, branch, FilePhaseOutcome::Skipped, None).await;
    }
    let other = open_workflow_job(&cp).await;
    record_run_starts(&cp, other, starts).await;
    for (job, branch) in [(prior, "finished"), (other, "done")] {
        let progress = cp.workflow_progress();
        progress
            .begin_file_terminalization(job, branch)
            .await
            .unwrap();
        progress.mark_file_terminal(job, branch, T0).await.unwrap();
    }
    sqlx::query(
        "UPDATE workflow_file_progress SET next_phase_ordinal = 1 WHERE state = 'terminal'",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    for index in [0, 2, 3] {
        let hash = format!("{index}-new");
        let made = advance_chain_tip(&cp, versions[index], &hash, reprobe_payload("hevc")).await;
        let committed = FilePhaseOutcome::Committed;
        record_file_phase(&cp, other, 0, branches[index], committed, Some(made)).await;
        versions[index] = made;
    }

    // The second resume starts from the job that left the files out.
    for attempt in 0..2 {
        let mut files = Vec::new();
        for (version, branch) in versions.iter().zip(branches) {
            files.push(phase_file(&cp, *version, branch).await);
        }
        let snapshot = files[1].snapshot.clone();
        sqlx::query("UPDATE jobs SET policy_version_id = 1")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let preparation = cp.prepare_resume(prior, files, 1).await.unwrap();
        let going_on = preparation.files.iter().map(|file| &file.branch_id);
        let going_on: Vec<_> = going_on.collect();
        let expected: &[&str] = if attempt == 0 { &["next"] } else { &[] };
        assert_eq!(going_on, expected);

        let error = cp
            .run_prepared_resume_phase_barrier(
                PreparedResumeRunInputs {
                    policy: policy_with_on_error(None),
                    context: voom_plan::PlanningContext::default(),
                    base_draft: file_draft("since", &[snapshot]),
                    preparation,
                },
                ComplianceExecutionOptions::default(),
                crate::workflow::WorkerRuntimeRegistry::new(),
            )
            .await
            .unwrap_err();
        let reason = error.source.to_string();
        let expected = format!(
            "file waiting cannot be resumed: job {other} recorded a newer version of it, {}; resume \
             that job if it was interrupted, otherwise start a new run",
            versions[2]
        );
        assert!(reason.contains(&expected), "{reason}");
        assert!(!reason.contains("file done"), "{reason}");
        prior = error.partial.unwrap().job_id;
    }
}

/// #1323, #1340: the phase that would have come next is recorded as blocked. The cursor goes back to
/// the first phase, so that each later resume names the file again.
#[tokio::test]
async fn a_lost_result_blocks_the_phase_after_it() {
    let (cp, _tmp) = cp().await;
    let source = seed_version(&cp, "/lib/lost/movie.mkv", "lost", reprobe_payload("h264")).await;
    let made = advance_chain_tip(&cp, source, "lost-first", reprobe_payload("hevc")).await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", source, 0).await;
    let (committed, blocked) = (FilePhaseOutcome::Committed, FilePhaseOutcome::Blocked);
    record_file_phase(&cp, prior, 0, "movie", committed, Some(made)).await;
    retire_version(&cp, made).await;
    // An earlier job made the version that the file is back at.
    let earlier = open_workflow_job(&cp).await;
    record_file_phase(&cp, earlier, 0, "movie", committed, Some(source)).await;

    // The run was interrupted, the policy blocked the file, or a step failed.
    for run in ["interrupted", "blocked", "failed"] {
        if run == "blocked" {
            record_file_phase(&cp, prior, 1, "movie", blocked, None).await;
            let progress = cp.workflow_progress();
            progress
                .begin_file_terminalization(prior, "movie")
                .await
                .unwrap();
            progress
                .mark_file_terminal(prior, "movie", T0)
                .await
                .unwrap();
        }
        if run == "failed" {
            let state = TicketState::Failed;
            let ticket = phase_node_ticket(&cp, prior, 1, "movie", made.0, state).await;
            sqlx::query(
                "UPDATE workflow_file_phase_summaries SET ticket_ids = json_array(?) \
                 WHERE phase_ordinal = 1",
            )
            .bind(i64::try_from(ticket.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
        let prepared = cp
            .prepare_resume(prior, vec![phase_file(&cp, source, "movie").await], 3)
            .await
            .unwrap();

        assert!(prepared.files.is_empty(), "{run}");
        assert_eq!(prepared.left_out.is_some(), run != "blocked", "{run}");
        if let Some(left_out) = &prepared.left_out {
            assert!(
                left_out.to_string().contains("is gone or has changed"),
                "{left_out}"
            );
        }
        assert_eq!(prepared.run_starts[0].starting_file_version_id, made);
        let seeds: Vec<_> = prepared
            .seeds
            .iter()
            .map(|seed| (seed.phase_ordinal, seed.outcome))
            .collect();
        assert_eq!(seeds, [(0, committed), (1, blocked)], "{run}");
        let cursor = prepared.terminal_progress[0].next_phase_ordinal;
        assert_eq!(cursor, if run == "blocked" { 3 } else { 0 }, "{run}");
    }
}

/// #1341: the result of the other job can be lost later. The version that this job left half finished
/// must not count as finished then.
#[tokio::test]
async fn a_half_done_file_that_another_job_finished_is_not_recorded_as_finished() {
    let (cp, _tmp) = cp().await;
    let source = seed_version(&cp, "/lib/two/movie.mkv", "two", reprobe_payload("h264")).await;
    let half = advance_chain_tip(&cp, source, "two-half", reprobe_payload("hevc")).await;
    let (prior, other) = (open_workflow_job(&cp).await, open_workflow_job(&cp).await);
    record_run_start(&cp, prior, "movie", source, 0).await;
    let (committed, blocked) = (FilePhaseOutcome::Committed, FilePhaseOutcome::Blocked);
    record_file_phase(&cp, prior, 0, "movie", committed, Some(half)).await;
    let done = advance_chain_tip(&cp, half, "two-done", reprobe_payload("hevc")).await;
    record_run_start(&cp, other, "movie", half, 0).await;
    record_file_phase(&cp, other, 1, "movie", committed, Some(done)).await;
    let progress = cp.workflow_progress();
    progress
        .begin_file_terminalization(other, "movie")
        .await
        .unwrap();
    progress
        .mark_file_terminal(other, "movie", T0)
        .await
        .unwrap();
    sqlx::raw_sql(
        "UPDATE workflow_file_progress SET next_phase_ordinal = 2 WHERE state = 'terminal'; \
         UPDATE jobs SET policy_version_id = 1",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, done, "movie").await], 2)
        .await
        .unwrap();

    assert!(prepared.files.is_empty());
    assert!(prepared.left_out.is_none());
    let seeds: Vec<_> = prepared
        .seeds
        .iter()
        .map(|seed| (seed.phase_ordinal, seed.outcome))
        .collect();
    assert_eq!(seeds, [(0, committed), (1, blocked)]);
    assert_eq!(prepared.terminal_progress[0].next_phase_ordinal, 0);
}

/// The phases that a half-done file had finished before stay recorded.
#[tokio::test]
async fn a_half_done_file_keeps_its_finished_phases() {
    let (cp, _tmp) = cp().await;
    let source = seed_version(&cp, "/lib/kept/movie.mkv", "kept", reprobe_payload("h264")).await;
    let first = advance_chain_tip(&cp, source, "kept-first", reprobe_payload("hevc")).await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", source, 0).await;
    let committed = FilePhaseOutcome::Committed;
    record_file_phase(&cp, prior, 0, "movie", committed, Some(first)).await;
    phase_node_ticket(&cp, prior, 1, "movie", first.0, TicketState::Ready).await;
    advance_chain_tip(&cp, first, "kept-second", reprobe_payload("hevc")).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, source, "movie").await], 3)
        .await
        .unwrap();

    assert!(prepared.files.is_empty());
    assert!(prepared.left_out.is_some());
    assert_eq!(prepared.run_starts[0].starting_file_version_id, first);
    let seeds: Vec<_> = prepared
        .seeds
        .iter()
        .map(|seed| (seed.phase_ordinal, seed.outcome))
        .collect();
    assert_eq!(seeds, [(0, committed), (1, FilePhaseOutcome::Blocked)]);
}

#[tokio::test]
async fn reconcile_resume_keeps_blocked_file_until_terminalization_replays() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await;
    let v = seed_version(&cp, "/lib/b/movie.mkv", "hash-b1", reprobe_payload("h264")).await;
    record_run_start(&cp, prior, "movie", v, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Blocked, None).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, v, "movie").await], 4)
        .await
        .unwrap();

    assert_eq!(
        prepared.files[0].resume_ordinal, 4,
        "blocked phase work is complete but terminalization is not"
    );
    assert_eq!(prepared.seeds.len(), 1);
    assert_eq!(prepared.seeds[0].outcome, FilePhaseOutcome::Blocked);
    assert_eq!(prepared.run_starts[0].starting_phase_ordinal, 4);
}

#[tokio::test]
async fn reconcile_resume_keeps_fully_recorded_file_until_terminalization_replays() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await;
    let v = seed_version(&cp, "/lib/c/movie.mkv", "hash-c1", reprobe_payload("h264")).await;
    record_run_start(&cp, prior, "movie", v, 0).await;
    for ordinal in 0..2 {
        record_file_phase(
            &cp,
            prior,
            ordinal,
            "movie",
            FilePhaseOutcome::Committed,
            Some(v),
        )
        .await;
    }
    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, v, "movie").await], 2)
        .await
        .unwrap();
    assert_eq!(prepared.files[0].resume_ordinal, 2);
    assert_eq!(prepared.run_starts[0].starting_phase_ordinal, 2);
}

#[tokio::test]
async fn resume_validates_window_cursor_and_terminalization_state() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/cursor/missing.mkv",
        "hash-cursor-missing",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "missing", version, 0).await;
    sqlx::query("DELETE FROM workflow_file_progress WHERE job_id = ?")
        .bind(i64::try_from(prior.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    assert_resume_incomplete(
        &cp.prepare_resume(prior, vec![phase_file(&cp, version, "missing").await], 2)
            .await
            .unwrap_err(),
    );

    let (cp, _tmp) = crate::cases::cp().await;
    let version = seed_version(
        &cp,
        "/lib/cursor/disagree.mkv",
        "hash-cursor-disagree",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "disagree", version, 0).await;
    sqlx::query("UPDATE workflow_file_progress SET next_phase_ordinal = 1 WHERE job_id = ?")
        .bind(i64::try_from(prior.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    assert_resume_incomplete(
        &cp.prepare_resume(prior, vec![phase_file(&cp, version, "disagree").await], 2)
            .await
            .unwrap_err(),
    );

    let (cp, _tmp) = crate::cases::cp().await;
    let version = seed_version(
        &cp,
        "/lib/cursor/terminalizing.mkv",
        "hash-cursor-terminalizing",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "terminalizing", version, 0).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "terminalizing")
        .await
        .unwrap();
    assert_resume_incomplete(
        &cp.prepare_resume(
            prior,
            vec![phase_file(&cp, version, "terminalizing").await],
            2,
        )
        .await
        .unwrap_err(),
    );

    // Only a file that a resume left out can be back at the first phase after a recorded one.
    let (cp, _tmp) = crate::cases::cp().await;
    let version = seed_version(&cp, "/lib/cursor/back.mkv", "back", reprobe_payload("h264")).await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "back", version, 0).await;
    record_file_phase(&cp, prior, 0, "back", FilePhaseOutcome::Skipped, None).await;
    sqlx::query("UPDATE workflow_file_progress SET next_phase_ordinal = 0 WHERE job_id = ?")
        .bind(i64::try_from(prior.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    assert_resume_incomplete(
        &cp.prepare_resume(prior, vec![phase_file(&cp, version, "back").await], 2)
            .await
            .unwrap_err(),
    );
}

#[tokio::test]
async fn terminalizing_completed_branch_replays_but_terminal_branch_does_not() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/terminalize/movie.mkv",
        "hash-terminalize",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", version, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Blocked, None).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "movie")
        .await
        .unwrap();

    let replay = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 2)
        .await
        .unwrap();
    assert_eq!(replay.files[0].resume_ordinal, 2);

    cp.workflow_progress()
        .mark_file_terminal(prior, "movie", T0)
        .await
        .unwrap();
    let completed = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 2)
        .await
        .unwrap();
    assert!(completed.files.is_empty());
}

#[tokio::test]
async fn terminalizing_skipped_branch_replays_through_resume_runner() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/terminalize/skipped.mkv",
        "hash-terminalize-skipped",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "skipped", version, 0).await;
    record_file_phase(&cp, prior, 0, "skipped", FilePhaseOutcome::Skipped, None).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "skipped")
        .await
        .unwrap();
    let file = phase_file(&cp, version, "skipped").await;
    let snapshot = file.snapshot.clone();
    let policy = policy_with_on_error(None);
    let preparation = cp.prepare_resume(prior, vec![file], 1).await.unwrap();

    let outcome = cp
        .run_prepared_resume_phase_barrier(
            PreparedResumeRunInputs {
                policy,
                context: voom_plan::PlanningContext::default(),
                base_draft: file_draft("terminalization-replay", &[snapshot]),
                preparation,
            },
            ComplianceExecutionOptions::default(),
            crate::workflow::WorkerRuntimeRegistry::new(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.file_phases.len(), 1);
    assert_eq!(outcome.file_phases[0].outcome, FilePhaseOutcome::Skipped);
    let progress = cp
        .workflow_progress()
        .file_progress(outcome.job_id, "skipped")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(progress.state, FileProgressState::Terminal);
}

#[tokio::test]
async fn terminalizing_blocked_resume_does_not_promote_committed_intermediate() {
    let (cp, _db) = cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let staging_root = root.join("stage");
    let working = staging_root.join(".committed").join("transcode");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&working).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    let artifact_path = working.join("Movie.phase-zero.mkv");
    std::fs::write(&artifact_path, b"withheld-blocked-output").unwrap();
    let version = seed_version(
        &cp,
        &artifact_path.display().to_string(),
        "hash-terminalizing-blocked",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "Movie", version, 0).await;
    record_file_phase(
        &cp,
        prior,
        0,
        "Movie",
        FilePhaseOutcome::Committed,
        Some(version),
    )
    .await;
    record_file_phase(&cp, prior, 1, "Movie", FilePhaseOutcome::Blocked, None).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "Movie")
        .await
        .unwrap();
    let file = phase_file(&cp, version, "Movie").await;
    let snapshot = file.snapshot.clone();
    let preparation = cp.prepare_resume(prior, vec![file], 2).await.unwrap();
    let options = ComplianceExecutionOptions {
        output_dir: Some(out_dir.clone()),
        ..ComplianceExecutionOptions::default()
    };

    cp.run_prepared_resume_phase_barrier(
        PreparedResumeRunInputs {
            policy: policy_with_run_if(voom_policy::RunIfTrigger::Completed),
            context: voom_plan::PlanningContext::default(),
            base_draft: file_draft("terminalizing-blocked", &[snapshot]),
            preparation,
        },
        options,
        crate::workflow::WorkerRuntimeRegistry::new(),
    )
    .await
    .unwrap();

    assert!(
        artifact_path.is_file(),
        "terminalizing blocked output must remain withheld"
    );
    assert!(
        !out_dir.join("Movie.phase-zero.mkv").exists(),
        "terminalizing replay must not publish a blocked branch"
    );
}

#[tokio::test]
async fn phase_complete_terminalizing_resume_rejects_unrelated_chain_tip() {
    let (cp, _tmp) = cp().await;
    let original = seed_version(
        &cp,
        "/lib/terminalize/unrelated.mkv",
        "hash-terminalize-original",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "unrelated", original, 0).await;
    record_file_phase(
        &cp,
        prior,
        0,
        "unrelated",
        FilePhaseOutcome::Committed,
        Some(original),
    )
    .await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "unrelated")
        .await
        .unwrap();
    let unrelated = advance_chain_tip(
        &cp,
        original,
        "hash-terminalize-unrelated",
        reprobe_payload("av1"),
    )
    .await;

    let error = cp
        .prepare_resume(
            prior,
            vec![phase_file(&cp, unrelated, "unrelated").await],
            1,
        )
        .await
        .unwrap_err();

    assert_resume_incomplete(&error);
    assert!(
        error
            .to_string()
            .contains("phase-complete branch unrelated")
    );
}

#[tokio::test]
async fn reconcile_resume_rejects_unproven_committed_tip_without_row() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await;
    let v0 = seed_version(&cp, "/lib/d/movie.mkv", "hash-d0", reprobe_payload("h264")).await;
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
    let v1 = advance_chain_tip(&cp, v0, "hash-d1", reprobe_payload("hevc")).await;

    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, v0, "movie").await], 4)
        .await
        .unwrap_err();

    assert_resume_incomplete(&error);
    assert!(
        error
            .to_string()
            .contains("without committed prior-job evidence")
    );
    assert_eq!(active_version_id(&cp, v0).await, v1);
}

#[tokio::test]
async fn reconcile_resume_zero_rows_rejects_unproven_advanced_tip() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await; // no rows at all under this job
    let v0 = seed_version(&cp, "/lib/e/movie.mkv", "hash-e0", reprobe_payload("h264")).await;
    record_run_start(&cp, prior, "movie", v0, 0).await;
    let _v1 = advance_chain_tip(&cp, v0, "hash-e1", reprobe_payload("hevc")).await;

    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, v0, "movie").await], 4)
        .await
        .unwrap_err();

    assert_resume_incomplete(&error);
    assert!(
        error
            .to_string()
            .contains("without committed prior-job evidence")
    );
}

#[tokio::test]
async fn resume_uses_durable_start_instead_of_historical_input_selection() {
    let (cp, _tmp) = cp().await;
    let v0 = seed_version(
        &cp,
        "/lib/history/movie.mkv",
        "hash-h0",
        reprobe_payload("h264"),
    )
    .await;
    let v1 = advance_chain_tip(&cp, v0, "hash-h1", reprobe_payload("hevc")).await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", v1, 0).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, v0, "movie").await], 4)
        .await
        .unwrap();

    assert!(prepared.seeds.is_empty());
    assert_eq!(prepared.files[0].version_id, v1);
    assert_eq!(prepared.files[0].resume_ordinal, 0);
}

#[tokio::test]
async fn empty_resumed_run_retains_nonzero_starting_ordinal() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/chained/movie.mkv",
        "hash-chain",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", version, 2).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 4)
        .await
        .unwrap();

    assert!(prepared.seeds.is_empty());
    assert_eq!(prepared.files[0].resume_ordinal, 2);
    assert_eq!(prepared.run_starts[0].starting_phase_ordinal, 2);
}

#[tokio::test]
async fn resume_rejects_pre_migration_file_job_without_opening_another_job() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/legacy/movie.mkv",
        "hash-legacy",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;

    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 4)
        .await
        .unwrap_err();

    assert_resume_incomplete(&error);
    let job_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(job_count, 1);
}

#[tokio::test]
async fn resume_rejects_mismatched_current_and_prior_branch_sets() {
    let (cp, _tmp) = cp().await;
    let a = seed_version(&cp, "/lib/set/a.mkv", "hash-set-a", reprobe_payload("h264")).await;
    let b = seed_version(&cp, "/lib/set/b.mkv", "hash-set-b", reprobe_payload("h264")).await;
    let c = seed_version(&cp, "/lib/set/c.mkv", "hash-set-c", reprobe_payload("h264")).await;
    let prior = open_workflow_job(&cp).await;
    record_run_starts(
        &cp,
        prior,
        vec![
            NewFileRunStart {
                branch_id: "a".to_owned(),
                starting_file_version_id: a,
                starting_phase_ordinal: 0,
            },
            NewFileRunStart {
                branch_id: "c".to_owned(),
                starting_file_version_id: c,
                starting_phase_ordinal: 0,
            },
        ],
    )
    .await;

    let error = cp
        .prepare_resume(
            prior,
            vec![phase_file(&cp, a, "a").await, phase_file(&cp, b, "b").await],
            4,
        )
        .await
        .unwrap_err();

    assert_resume_incomplete(&error);
}

#[tokio::test]
async fn resume_rejects_gapped_and_out_of_range_phase_rows() {
    for (start, row, phase_count) in [(0, 1, 4), (0, 2, 2), (2, 0, 4)] {
        let (cp, _tmp) = cp().await;
        let version = seed_version(
            &cp,
            &format!("/lib/shape/{start}-{row}.mkv"),
            &format!("hash-shape-{start}-{row}"),
            reprobe_payload("h264"),
        )
        .await;
        let prior = open_workflow_job(&cp).await;
        record_run_start(&cp, prior, "movie", version, start).await;
        record_file_phase(&cp, prior, row, "movie", FilePhaseOutcome::Skipped, None).await;

        let error = cp
            .prepare_resume(
                prior,
                vec![phase_file(&cp, version, "movie").await],
                phase_count,
            )
            .await
            .unwrap_err();
        assert_resume_incomplete(&error);
    }
}

#[tokio::test]
async fn resume_rejects_rows_after_blocked_and_invalid_seed_shape() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/shape/blocked.mkv",
        "hash-blocked",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", version, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Blocked, None).await;
    record_file_phase(&cp, prior, 1, "movie", FilePhaseOutcome::Skipped, None).await;
    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 4)
        .await
        .unwrap_err();
    assert_resume_incomplete(&error);

    let (cp, _tmp) = crate::cases::cp().await;
    let version = seed_version(
        &cp,
        "/lib/shape/seed.mkv",
        "hash-seed",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", version, 2).await;
    record_file_phase(
        &cp,
        prior,
        1,
        "movie",
        FilePhaseOutcome::Committed,
        Some(version),
    )
    .await;
    sqlx::query(
        "UPDATE workflow_file_phase_summaries SET ticket_ids = '[1]' \
         WHERE job_id = ? AND branch_id = 'movie'",
    )
    .bind(i64::try_from(prior.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, version, "movie").await], 4)
        .await
        .unwrap_err();
    assert_resume_incomplete(&error);
}

#[tokio::test]
async fn resume_rejects_start_beyond_phase_count_and_cross_lineage_versions() {
    let (cp, _tmp) = cp().await;
    let a = seed_version(
        &cp,
        "/lib/lineage/a.mkv",
        "hash-lineage-a",
        reprobe_payload("h264"),
    )
    .await;
    let b = seed_version(
        &cp,
        "/lib/lineage/b.mkv",
        "hash-lineage-b",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", a, 5).await;
    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, a, "movie").await], 4)
        .await
        .unwrap_err();
    assert_resume_incomplete(&error);

    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", b, 0).await;
    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, a, "movie").await], 4)
        .await
        .unwrap_err();
    assert_resume_incomplete(&error);
}

#[tokio::test]
async fn resume_rejects_cross_lineage_committed_row_and_changed_terminal_tip() {
    let (cp, _tmp) = cp().await;
    let a = seed_version(
        &cp,
        "/lib/row-lineage/a.mkv",
        "hash-row-a",
        reprobe_payload("h264"),
    )
    .await;
    let b = seed_version(
        &cp,
        "/lib/row-lineage/b.mkv",
        "hash-row-b",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", a, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Committed, Some(b)).await;
    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, a, "movie").await], 4)
        .await
        .unwrap_err();
    assert_resume_incomplete(&error);

    let (cp, _tmp) = crate::cases::cp().await;
    let v0 = seed_version(
        &cp,
        "/lib/terminal/movie.mkv",
        "hash-terminal-0",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "movie", v0, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Blocked, None).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "movie")
        .await
        .unwrap();
    cp.workflow_progress()
        .mark_file_terminal(prior, "movie", T0)
        .await
        .unwrap();
    let _v1 = advance_chain_tip(&cp, v0, "hash-terminal-1", reprobe_payload("hevc")).await;
    let error = cp
        .prepare_resume(prior, vec![phase_file(&cp, v0, "movie").await], 4)
        .await
        .unwrap_err();
    assert_resume_incomplete(&error);
}

#[tokio::test]
async fn zero_survivor_resume_does_not_promote_blocked_branch() {
    use crate::workflow::execution::WorkerRuntimeRegistry;

    let (cp, _db) = cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let staging_root = root.join("stage");
    let working = staging_root.join(".committed").join("transcode");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&working).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    let artifact_path = working.join("Movie.phase-zero.mkv");
    std::fs::write(&artifact_path, b"incomplete-phase-zero").unwrap();

    let version = seed_version(
        &cp,
        &artifact_path.display().to_string(),
        "hash-blocked-zero-survivor",
        reprobe_payload("h264"),
    )
    .await;
    let prior = open_workflow_job(&cp).await;
    record_run_start(&cp, prior, "Movie", version, 0).await;
    record_file_phase(
        &cp,
        prior,
        0,
        "Movie",
        FilePhaseOutcome::Committed,
        Some(version),
    )
    .await;
    record_file_phase(&cp, prior, 1, "Movie", FilePhaseOutcome::Blocked, None).await;
    cp.workflow_progress()
        .begin_file_terminalization(prior, "Movie")
        .await
        .unwrap();
    cp.workflow_progress()
        .mark_file_terminal(prior, "Movie", T0)
        .await
        .unwrap();
    let seed_file_phases = cp
        .workflow_summaries()
        .file_phases_for_job(prior)
        .await
        .unwrap();
    let options = ComplianceExecutionOptions {
        output_dir: Some(out_dir.clone()),
        ..ComplianceExecutionOptions::default()
    };
    let runner = cp.clone();

    cp.with_phase_barrier_job(move |job_id| {
        Box::pin(async move {
            runner
                .drive_phase_loop(
                    PhaseLoopInputs {
                        job_id,
                        policy: policy_with_on_error(None),
                        context: voom_plan::PlanningContext::default(),
                        base_draft: file_draft("blocked-zero-survivor", &[]),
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
        "a terminal blocked branch must keep its withheld intermediate"
    );
    assert!(
        !out_dir.join("Movie.phase-zero.mkv").exists(),
        "a zero-survivor resume must not publish a blocked branch"
    );
}

#[tokio::test]
async fn reconcile_resume_resumes_after_skipped_phase() {
    let (cp, _tmp) = cp().await;
    let prior = open_workflow_job(&cp).await;
    let v = seed_version(&cp, "/lib/pt/movie.mkv", "hash-pt", reprobe_payload("h264")).await;
    record_run_start(&cp, prior, "movie", v, 0).await;
    record_file_phase(&cp, prior, 0, "movie", FilePhaseOutcome::Skipped, None).await;

    let prepared = cp
        .prepare_resume(prior, vec![phase_file(&cp, v, "movie").await], 4)
        .await
        .unwrap();
    assert_eq!(
        prepared.files[0].resume_ordinal, 1,
        "skipped row at 0 => resume at 1"
    );
    assert_eq!(prepared.seeds.len(), 1);
    assert_eq!(prepared.seeds[0].outcome, FilePhaseOutcome::Skipped);
}

#[tokio::test]
async fn resume_phase_barrier_rejects_unknown_prior_job() {
    let (cp, _tmp) = cp().await;
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    let v = seed_version(&cp, "/lib/u/movie.mkv", "hash-u1", reprobe_payload("h264")).await;
    let s = latest_snapshot(&cp, v).await;
    let input = cp
        .create_policy_input_set(file_draft("unknown-prior", &[s]))
        .await
        .unwrap();

    let err = cp
        .resume_phase_barrier(
            JobId(999_999),
            created.version.id,
            input.id,
            ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.source.code(), "NOT_FOUND");
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(jobs, 0, "no job opens when the prior job is unknown");
}

#[tokio::test]
async fn resume_loads_legacy_continue_before_resume_state_validation() {
    let (cp, _tmp) = cp().await;
    let source = "policy \"on-error-guard\" {\n  config {\n    \
        languages: [\"eng\"]\n    on_error: continue\n  }\n  \
        phase normalize {\n    container mkv\n  }\n  \
        phase finalize {\n    depends_on: [normalize]\n    on_error: abort\n  }\n}\n";
    let created = cp
        .create_policy_document("on-error-guard", source)
        .await
        .unwrap();
    let mut legacy = created.version.compiled_json;
    legacy["config"] = json!({
        "languages": "languages audio: [eng]",
        "on_error": "on_error continue"
    });
    legacy["phases"][0]["on_error"] = Value::Null;
    // Simulate a row created by an older binary. Production rows are immutable
    // after insertion, including across binary upgrades.
    sqlx::query("DROP TRIGGER policy_versions_are_immutable")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query("UPDATE policy_versions SET compiled_json = ? WHERE id = ?")
        .bind(serde_json::to_string(&legacy).unwrap())
        .bind(i64::try_from(created.version.id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let stored = cp
        .get_policy_version(created.version.id)
        .await
        .unwrap()
        .unwrap();
    let loaded = cp.compiled_policy_for_version(&stored).await.unwrap();
    assert_eq!(
        loaded.phases[0].on_error,
        Some(voom_policy::ErrorStrategy::Continue)
    );
    assert_eq!(
        loaded.phases[1].on_error,
        Some(voom_policy::ErrorStrategy::Abort)
    );
    let v = seed_version(&cp, "/lib/o/movie.mkv", "hash-o1", reprobe_payload("h264")).await;
    let s = latest_snapshot(&cp, v).await;
    let input = cp
        .create_policy_input_set(file_draft("on-error", &[s]))
        .await
        .unwrap();
    let prior = open_workflow_job(&cp).await;

    let err = cp
        .resume_phase_barrier(
            prior,
            created.version.id,
            input.id,
            ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.source.code(), "POLICY_EXECUTION_ERROR");
    assert!(err.source.to_string().contains("resume state"));
    // Resume validation still precedes opening the replacement job, so only the
    // pre-existing prior job remains.
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(jobs, 1, "resume opened no job beyond the prior one");
}
