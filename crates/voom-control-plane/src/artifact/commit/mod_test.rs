use super::*;

use std::path::{Path, PathBuf};
use voom_store::StorePool;

use async_trait::async_trait;
use time::OffsetDateTime;
use voom_core::ids::{ArtifactCommitIntentId, ArtifactCommitRecordId, ArtifactVerificationId};
use voom_core::{
    ArtifactHandleId, AudioExtractOperationId, ErrorCode, FailureClass, FileVersionId, NodeId,
    StorageRootId, VoomError, rng_test_support::FrozenRng,
};
use voom_events::EventKind;
use voom_store::repo::audit::events::{EventFilter, Page};
use voom_store::repo::media::artifacts::{
    ArtifactCommitFailure, ArtifactCommitState, ArtifactLocationKind, CommitPlacementState,
    NewArtifactCommitRecord, NewArtifactLocation,
};
use voom_store::repo::media::identity::{
    DiscoveredFile, IngestOutcome, LocationProof, NewFileLocation, NewFileVersion, ProducedBy,
};
use voom_store::test_support::{ArtifactRepoTestExt as _, IdentityRepoTestExt as _};

use crate::ControlPlane;
use crate::artifact::verify::{
    NoVerifyArtifactHooks, VerifyArtifactDispatcher, VerifyArtifactInput,
    verify_artifact_with_dispatcher,
};
use crate::cases::on_one_connection;
use voom_worker_protocol::{
    ObservedFileFacts, VerifyArtifactRequest, VerifyArtifactResult, VerifyArtifactStatus,
};

use secrecy::ExposeSecret;
use voom_test_support::commit_node::SimulatedOwnerNode;

use crate::artifact::commit::intent::{
    AppliedEvidence, CommitOutcomeEvidence, MismatchedEvidence, OutcomeUnknownEvidence,
    RESOLVED_NOT_APPLIED_REASON,
};

#[tokio::test]
async fn unverified_commit_is_rejected_before_pending_record() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    let err = cp
        .commit_artifact(CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert_eq!(err.pre_mutation_report().unwrap().verification_id, None);
    assert_no_commit_records(&cp, staged.artifact_handle_id).await;
    assert_eq!(
        count_events(&cp, EventKind::ArtifactCommitFailedPreMutation).await,
        1
    );
    assert!(!target.exists());
}

#[tokio::test]
async fn stale_verification_for_retired_or_different_staging_location_is_rejected() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    cp.artifacts()
        .retire_location(staged.artifact_location_id, OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    let replacement_staging = dir.path().join("replacement-staged.bin");
    std::fs::write(&replacement_staging, b"source bytes").unwrap();
    cp.artifacts()
        .record_location(NewArtifactLocation {
            artifact_handle_id: staged.artifact_handle_id,
            kind: ArtifactLocationKind::Staging,
            value: replacement_staging.display().to_string(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();

    let err = cp
        .commit_artifact(CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: dir.path().join("target.bin"),
            placement_intent: CommitPlacementIntent::Retained,
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert_no_commit_records(&cp, staged.artifact_handle_id).await;
    assert_eq!(
        count_events(&cp, EventKind::ArtifactCommitFailedPreMutation).await,
        1
    );
}

#[tokio::test]
async fn staged_byte_drift_is_detected_by_the_node_and_requires_recovery() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let _driver = crate::artifact::commit::commit_test_support::spawn_auto_driver(&cp, &node);
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    std::fs::write(&staged.staging_path, b"changed bytes").unwrap();
    let target = dir.path().join("target.bin");

    let err = cp
        .commit_artifact(CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        })
        .await
        .unwrap_err();

    // The control plane is byte-blind at prepare (ADR 0074): the drift is
    // caught by the node's staging re-observation and journaled as a
    // mismatched receipt.
    assert_eq!(err.code(), ErrorCode::ArtifactChecksumMismatch);
    assert!(!target.exists());
    let report = err.commit_report().unwrap();
    assert_eq!(report.state, ArtifactCommitState::RecoveryRequired);
}

#[tokio::test]
async fn existing_target_is_rejected_before_pending_record() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    std::fs::write(&target, b"already here").unwrap();

    let err = cp
        .commit_artifact(CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert_no_commit_records(&cp, staged.artifact_handle_id).await;
    assert_eq!(std::fs::read(&target).unwrap(), b"already here");
    assert_eq!(
        count_events(&cp, EventKind::ArtifactCommitFailedPreMutation).await,
        1
    );
}

#[tokio::test]
async fn conflicting_target_is_reported_mismatched_and_requires_recovery() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    // The node finds a concurrent writer's bytes already at the target,
    // reports typed mismatch evidence, and stops before completing.
    let task_cp = cp.clone();
    let task_target = target.clone();
    let driver = tokio::spawn(async move {
        task_cp
            .commit_artifact(CommitArtifactInput {
                artifact_handle_id: staged.artifact_handle_id,
                target_path: task_target,
                placement_intent: CommitPlacementIntent::Retained,
            })
            .await
    });
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    node_authorize(&cp, &node, intent_id).await.unwrap();
    node_report_applying(&cp, &node, intent_id).await.unwrap();
    std::fs::write(&target, b"concurrent writer").unwrap();
    let conflicting = std::fs::read(&target).unwrap();
    let report = node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
            reason: "target already exists with different bytes".to_owned(),
            observed: Some(voom_test_support::commit_node::observed_facts(&conflicting)),
        }),
    );
    on_one_connection(&cp, report).await.unwrap();

    let err = driver.await.unwrap().unwrap_err();
    assert_eq!(err.code(), ErrorCode::ArtifactChecksumMismatch);
    assert_eq!(std::fs::read(&target).unwrap(), b"concurrent writer");
    let report = err.commit_report().unwrap();
    assert_eq!(report.state, ArtifactCommitState::RecoveryRequired);
    assert_eq!(report.result_file_version_id, None);
    assert_eq!(
        count_commit_records(&cp, staged.artifact_handle_id).await,
        1
    );
    assert_eq!(
        count_events(&cp, EventKind::ArtifactCommitRecoveryRequired).await,
        1
    );

    // Mismatched evidence is unresolved: recovery requires an operator.
    let recovery_error = cp
        .recover_commit(staged.artifact_handle_id)
        .await
        .unwrap_err();
    assert_eq!(recovery_error.error_code(), ErrorCode::Conflict);
    assert_eq!(
        record_state(&cp, report.commit_record_id).await,
        "recovery_required"
    );
}

#[tokio::test]
async fn successful_commit_promotes_target_records_identity_retires_staging_and_emits_events() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    let report = commit_with_node(
        &cp,
        &node,
        CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        },
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&target).unwrap(), b"source bytes");
    assert_eq!(report.artifact_handle_id, staged.artifact_handle_id);
    assert_eq!(report.state, ArtifactCommitState::Committed);
    assert_eq!(report.target_path, target.canonicalize().unwrap());
    assert_eq!(report.recovery_required, None);
    let result_version_id = report.result_file_version_id.unwrap();
    let result_location_id = report.result_file_location_id.unwrap();

    let version = cp
        .identity()
        .get_file_version(result_version_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(version.produced_by, ProducedBy::StagedCommit);
    assert_eq!(
        version.produced_from_version_id,
        Some(staged.source_file_version_id)
    );
    assert_eq!(version.content_hash, blake3_checksum(b"source bytes"));
    assert_eq!(version.size_bytes, 12);

    let location = cp
        .identity()
        .get_file_location(result_location_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(location.file_version_id, result_version_id);
    assert_eq!(
        location.rooted_address().unwrap(),
        (
            voom_store::test_support::TEST_STORAGE_ROOT_ID,
            &voom_store::test_support::test_relative_locator(
                &target.canonicalize().unwrap().display().to_string()
            )
        )
    );

    let locations = cp
        .artifacts()
        .list_locations_for_handle(staged.artifact_handle_id)
        .await
        .unwrap();
    assert_eq!(locations.len(), 0);
    let retired_at: Option<String> =
        sqlx::query_scalar("SELECT retired_at FROM artifact_locations WHERE id = ?")
            .bind(i64::try_from(staged.artifact_location_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    assert!(retired_at.is_some());

    let records = cp
        .artifacts()
        .list_commit_records(staged.artifact_handle_id)
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, report.commit_record_id);
    assert_eq!(records[0].state, ArtifactCommitState::Committed);
    assert_eq!(records[0].result_file_version_id, Some(result_version_id));
    assert_eq!(records[0].result_file_location_id, Some(result_location_id));

    assert_eq!(count_events(&cp, EventKind::ArtifactCommitStarted).await, 1);
    assert_eq!(
        count_events(&cp, EventKind::ArtifactCommitCompleted).await,
        1
    );
}

#[tokio::test]
async fn commit_accepts_relative_provider_locator_for_rooted_target() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let current_dir = std::env::current_dir().unwrap();
    let relative_root = dir.path().strip_prefix(&current_dir).unwrap();
    let relative_root_id = StorageRootId(9_000_002);
    insert_active_test_root(&cp, relative_root_id, relative_root).await;
    set_test_default_staging_root(&cp, relative_root_id).await;
    let target = dir.path().join("relative-root-target.bin");

    let report = commit_with_node(
        &cp,
        &node,
        CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        },
    )
    .await
    .unwrap();

    assert_eq!(report.state, ArtifactCommitState::Committed);
    assert_eq!(std::fs::read(target).unwrap(), b"source bytes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_independent_commits_all_complete() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let cp = std::sync::Arc::new(cp);
    let inputs = [
        b"concurrent source a".as_slice(),
        b"concurrent source b".as_slice(),
        b"concurrent source c".as_slice(),
        b"concurrent source d".as_slice(),
        b"concurrent source e".as_slice(),
        b"concurrent source f".as_slice(),
    ];
    let mut commits = Vec::new();
    for (index, bytes) in inputs.iter().enumerate() {
        let staged = stage_and_verify_bytes(&cp, dir.path(), bytes).await;
        commits.push((
            staged.artifact_handle_id,
            dir.path().join(format!("concurrent-target-{index}.bin")),
        ));
    }

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(commits.len()));
    let mut tasks = tokio::task::JoinSet::new();
    for (artifact_handle_id, target_path) in commits {
        let cp = cp.clone();
        let node = node.clone();
        let barrier = barrier.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            let driver_cp = cp.clone();
            let driver_node = node.clone();
            let driver = tokio::spawn(async move {
                drive_pending_commit_local(&driver_cp, &driver_node, artifact_handle_id).await
            });
            let outcome = cp
                .commit_artifact(CommitArtifactInput {
                    artifact_handle_id,
                    target_path,
                    placement_intent: CommitPlacementIntent::Retained,
                })
                .await;
            driver.await.unwrap().unwrap();
            outcome
        });
    }

    let mut reports = Vec::new();
    while let Some(result) = tasks.join_next().await {
        reports.push(result.unwrap().unwrap());
    }
    assert_eq!(reports.len(), inputs.len());
    assert!(
        reports
            .iter()
            .all(|report| report.state == ArtifactCommitState::Committed)
    );
}

#[tokio::test]
async fn injected_failure_after_prepare_terminates_cleanly_without_recovery() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    let err = commit_artifact_with_hooks(
        &cp,
        CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        },
        &FailAfterPrepare,
    )
    .await
    .unwrap_err();

    // Nothing has mutated and the intent is still pending, so the hook
    // failure terminates both rows cleanly instead of requiring recovery.
    assert_eq!(err.code(), ErrorCode::CommitFailure);
    assert!(!target.exists());
    let report = err.commit_report().unwrap();
    assert_eq!(report.state, ArtifactCommitState::Failed);
    assert_eq!(report.recovery_required, None);
}

#[tokio::test]
async fn staged_drift_is_reported_mismatched_without_promotion() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    let task_cp = cp.clone();
    let task_target = target.clone();
    let driver = tokio::spawn(async move {
        task_cp
            .commit_artifact(CommitArtifactInput {
                artifact_handle_id: staged.artifact_handle_id,
                target_path: task_target,
                placement_intent: CommitPlacementIntent::Retained,
            })
            .await
    });
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;

    // The staged bytes drift after prepare; the node observes the pinned
    // facts no longer hold and reports mismatched without promoting.
    std::fs::write(&staged.staging_path, b"mutated staging bytes").unwrap();
    node_authorize(&cp, &node, intent_id).await.unwrap();
    node_report_applying(&cp, &node, intent_id).await.unwrap();
    let drifted = std::fs::read(&staged.staging_path).unwrap();
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
            reason: "staged bytes do not match the pinned expected facts".to_owned(),
            observed: Some(voom_test_support::commit_node::observed_facts(&drifted)),
        }),
    )
    .await
    .unwrap();

    let err = driver.await.unwrap().unwrap_err();
    assert_eq!(err.code(), ErrorCode::ArtifactChecksumMismatch);
    assert!(!target.exists());
    let report = err.commit_report().unwrap();
    assert_eq!(report.state, ArtifactCommitState::RecoveryRequired);
}

#[tokio::test]
async fn recover_commit_finalizes_directly_from_matching_applied_receipt() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    // The node promoted matching bytes but crashed before completing: the
    // applied receipt survives and recovery finalizes from it.
    let task_cp = cp.clone();
    let task_target = target.clone();
    let driver = tokio::spawn(async move {
        task_cp
            .commit_artifact(CommitArtifactInput {
                artifact_handle_id: staged.artifact_handle_id,
                target_path: task_target,
                placement_intent: CommitPlacementIntent::Retained,
            })
            .await
    });
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    drive_to_applied_not_completed(&cp, &node, intent_id, &target, &staged.staging_path).await;
    driver.abort();

    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();

    assert_eq!(report.state, ArtifactCommitState::Committed);
    assert!(report.result_file_version_id.is_some());
    assert_eq!(std::fs::read(&target).unwrap(), b"source bytes");
    // The single owner record was finalized, not duplicated.
    assert_eq!(
        count_commit_records(&cp, staged.artifact_handle_id).await,
        1
    );
    assert_eq!(
        count_events(&cp, EventKind::ArtifactCommitCompleted).await,
        1
    );
}

#[tokio::test]
async fn recovery_uses_prepared_rooted_target_after_default_changes() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let overlap = dir.path().join("overlap");
    std::fs::create_dir(&overlap).unwrap();
    let prepared_root_id = StorageRootId(9_000_002);
    let replacement_root_id = StorageRootId(9_000_003);
    insert_active_test_root(&cp, prepared_root_id, dir.path()).await;
    insert_active_test_root(&cp, replacement_root_id, &overlap).await;
    set_test_default_staging_root(&cp, prepared_root_id).await;

    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = overlap.join("target.bin");
    spawn_and_drive_to_applied_not_completed(&cp, &node, staged.artifact_handle_id, &target).await;

    // The default staging root changed after prepare; recovery must finalize
    // into the pinned target root, not the new default.
    set_test_default_staging_root(&cp, replacement_root_id).await;
    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();
    let location_id = report.result_file_location_id.unwrap();
    let stored_root_id: i64 =
        sqlx::query_scalar("SELECT storage_root_id FROM file_locations WHERE id = ?")
            .bind(i64::try_from(location_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();

    assert_eq!(report.state, ArtifactCommitState::Committed);
    assert_eq!(u64::try_from(stored_root_id).unwrap(), prepared_root_id.0);
    assert_eq!(std::fs::read(target).unwrap(), b"source bytes");
}

#[tokio::test]
async fn recover_commit_aborts_receiptless_authorized_and_reprepares() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    // Authorized but receipt-less: the node never mutated, so recovery may
    // safely abort and prepare a fresh successor generation.
    let (original_record_id, _) =
        spawn_and_drive_authorize_only(&cp, &node, staged.artifact_handle_id, &target).await;
    assert!(!target.exists());

    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();

    assert_eq!(report.state, ArtifactCommitState::Pending);
    assert_ne!(report.commit_record_id, original_record_id);
    assert!(!target.exists());
    // ADR 0103: the successor keeps its predecessor's placement intent.
    let successor = cp
        .artifacts()
        .get_commit_record(report.commit_record_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(successor.placement_intent, CommitPlacementIntent::Retained);
}

#[tokio::test]
async fn recovery_successor_inherits_staged_intent() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    let task = spawn_commit_task_with(
        &cp,
        staged.artifact_handle_id,
        &target,
        CommitPlacementIntent::Staged,
    );
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    node_authorize(&cp, &node, intent_id).await.unwrap();
    task.abort();

    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();

    let successor = cp
        .artifacts()
        .get_commit_record(report.commit_record_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(successor.placement_intent, CommitPlacementIntent::Staged);
    assert_eq!(successor.placement_state, None);
}

#[tokio::test]
async fn commit_records_the_requested_placement() {
    for intent in [
        CommitPlacementIntent::Retained,
        CommitPlacementIntent::Staged,
    ] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let report = commit_with_node(
            &cp,
            &node,
            CommitArtifactInput {
                artifact_handle_id: staged.artifact_handle_id,
                target_path: dir.path().join("target.bin"),
                placement_intent: intent,
            },
        )
        .await
        .unwrap();
        let record = cp
            .artifacts()
            .get_commit_record(report.commit_record_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.placement_intent, intent);
        let expected = match intent {
            CommitPlacementIntent::Staged => CommitPlacementState::Staged,
            CommitPlacementIntent::Retained => CommitPlacementState::Retained,
        };
        assert_eq!(record.placement_state, Some(expected));
    }
}

#[tokio::test]
async fn abort_commit_releases_retired_source_and_inactive_root_attempts() {
    for reason in ["source", "retired", "unavailable"] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let fence = if reason == "source" {
            None
        } else {
            Some(
                node_authorize(&cp, &node, prepared.intent_id)
                    .await
                    .unwrap()
                    .fence_hex,
            )
        };
        if reason == "source" {
            sqlx::query("UPDATE file_versions SET retired_at = ? WHERE id = ?")
                .bind("2026-11-27T00:00:00Z")
                .bind(i64::try_from(staged.source_file_version_id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE library_roots SET state = ?")
                .bind(reason)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        }
        assert!(cp.recover_commit(staged.artifact_handle_id).await.is_err());
        assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
        let report = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap();
        assert_eq!(report.state, ArtifactCommitState::Failed);
        assert_eq!(report.commit_record_id, prepared.record.id);
        assert!(!report.target_may_exist);
        assert_eq!(intent_state(&cp, prepared.intent_id).await, "aborted");
        assert!(
            file_location_retired(&cp, prepared.finalize.staging_file_location.unwrap().0).await
        );
        assert_eq!(
            count_commit_records(&cp, staged.artifact_handle_id).await,
            1
        );
        assert_eq!(
            std::fs::read(&staged.staging_path).unwrap(),
            b"source bytes"
        );
        assert!(!prepared.finalize.target_path.exists());
        let mut tx = voom_store::tx::begin_read_only(
            &StorePool::wrap(cp.pool_for_test()),
            "abort assertion",
        )
        .await
        .unwrap();
        assert!(
            cp.artifact_commit_intents()
                .list_open_for_roots_in_tx(&mut tx, node.node_id)
                .await
                .unwrap()
                .is_empty()
        );
        tx.commit().await.unwrap();
        if let Some(fence) = fence {
            // Restore availability so only the terminal generation fences the node.
            sqlx::query("UPDATE library_roots SET state = 'active'")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(
                node_report_applying(&cp, &node, prepared.intent_id)
                    .await
                    .unwrap_err()
                    .error_code(),
                ErrorCode::Conflict
            );
            assert_eq!(
                node_complete(&cp, &node, prepared.intent_id, &fence)
                    .await
                    .unwrap_err()
                    .error_code(),
                ErrorCode::Conflict
            );
            assert_abort_scope_lease_available(&cp, staged.source_file_version_id).await;
            // The released handle/target slots admit a deliberate later attempt.
            prepare_for_abort(&cp, &staged, dir.path()).await;
        }
    }
}

#[tokio::test]
async fn abort_commit_rejects_wrong_handle_receipts_and_stale_generation() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    assert_eq!(
        cp.abort_commit(
            ArtifactHandleId(staged.artifact_handle_id.0 + 1),
            prepared.intent_id
        )
        .await
        .unwrap_err()
        .error_code(),
        ErrorCode::Conflict
    );
    let successor = cp.recover_commit(staged.artifact_handle_id).await.unwrap();
    assert_eq!(
        cp.abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap_err()
            .error_code(),
        ErrorCode::Conflict
    );
    assert_eq!(
        record_state(&cp, successor.commit_record_id).await,
        "pending"
    );
    let mut tx =
        voom_store::tx::begin_read_only(&StorePool::wrap(cp.pool_for_test()), "abort successor")
            .await
            .unwrap();
    let intent = cp
        .artifact_commit_intents()
        .get_by_commit_record_in_tx(&mut tx, successor.commit_record_id)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    node_authorize(&cp, &node, intent.id).await.unwrap();
    node_report_applying(&cp, &node, intent.id).await.unwrap();
    let error = cp
        .abort_commit(staged.artifact_handle_id, intent.id)
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert!(error.to_string().contains("belongs to no job"), "{error}");
    assert_eq!(intent_state(&cp, intent.id).await, "authorized");
    assert_eq!(
        record_state(&cp, successor.commit_record_id).await,
        "pending"
    );
}

#[tokio::test]
async fn abort_commit_rejects_changed_epoch_substituted_address_and_corrupt_report() {
    for change in ["epoch", "source_location", "report"] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let location_id = prepared.finalize.staging_file_location.unwrap().0;
        match change {
            "epoch" => {
                sqlx::query("UPDATE file_locations SET epoch = epoch + 1 WHERE id = ?")
                    .bind(i64::try_from(location_id.0).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
            }
            "source_location" => {
                sqlx::query("UPDATE artifact_commit_intents SET staging_location_id = (SELECT id FROM file_locations WHERE file_version_id = ? AND id != ? LIMIT 1) WHERE id = ?")
                .bind(i64::try_from(staged.source_file_version_id.0).unwrap()).bind(i64::try_from(location_id.0).unwrap())
                .bind(i64::try_from(prepared.intent_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
            }
            _ => {
                sqlx::query("UPDATE artifact_commit_records SET report = json_set(report, '$.staging_rooted_address.storage_root_id', -1) WHERE id = ?")
                .bind(i64::try_from(prepared.record.id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
            }
        }
        let error = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap_err();
        assert_eq!(
            error.error_code(),
            if change == "epoch" {
                ErrorCode::Conflict
            } else {
                ErrorCode::DbUnreachable
            }
        );
        assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
        assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
        assert!(!file_location_retired(&cp, location_id).await);
    }
}

#[tokio::test]
async fn abort_commit_rolls_back_when_staging_retirement_fails() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    sqlx::query("CREATE TRIGGER fail_abort_retirement BEFORE UPDATE OF retired_at ON file_locations BEGIN SELECT RAISE(FAIL, 'abort retirement tripwire'); END")
        .execute(cp.pool_for_test()).await.unwrap();
    let error = cp
        .abort_commit(staged.artifact_handle_id, prepared.intent_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("abort retirement tripwire"));
    assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
    assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
    assert!(!file_location_retired(&cp, prepared.finalize.staging_file_location.unwrap().0).await);
}

#[tokio::test]
async fn abort_commit_rejects_retired_staging_without_an_epoch_advance() {
    for with_receipt in [false, true] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        if with_receipt {
            let node = simulated_node(&cp).await;
            node_authorize(&cp, &node, prepared.intent_id)
                .await
                .unwrap();
            node_report_applying(&cp, &node, prepared.intent_id)
                .await
                .unwrap();
        }
        let (id, _) = prepared.finalize.staging_file_location.unwrap();
        // Retirement advances the epoch atomically. A timestamp alone is corrupt
        // evidence and must not authorize an irreversible release of the intent.
        sqlx::query("UPDATE file_locations SET retired_at = '2026-11-27T00:00:00Z' WHERE id = ?")
            .bind(i64::try_from(id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let error = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
        assert!(error.to_string().contains("retired staging epoch"));
        assert_eq!(
            intent_state(&cp, prepared.intent_id).await,
            if with_receipt {
                "authorized"
            } else {
                "pending"
            }
        );
        assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
    }
}

#[tokio::test]
async fn abort_commit_checks_direct_retirement_observation_but_allows_an_intervening_update() {
    for with_update in [false, true] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let intent = cp
            .artifact_commit_intents()
            .require_intent(prepared.intent_id)
            .await
            .unwrap();
        let (id, epoch) = prepared.finalize.staging_file_location.unwrap();
        let observed_at = intent.requested_at + time::Duration::seconds(1);
        let mut tx = voom_store::tx::begin_read_then_write(
            &StorePool::wrap(cp.pool_for_test()),
            "retirement observation fixture",
        )
        .await
        .unwrap();
        if with_update {
            let location = cp
                .identity()
                .get_file_location_in_tx(&mut tx, id)
                .await
                .unwrap()
                .unwrap();
            let (root, locator) = location.rooted_address().unwrap();
            cp.identity()
                .update_file_location_address_in_tx(
                    &mut tx,
                    id,
                    epoch,
                    root,
                    locator.clone(),
                    observed_at,
                )
                .await
                .unwrap();
        }
        cp.identity()
            .retire_file_location_in_tx(
                &mut tx,
                id,
                observed_at + time::Duration::seconds(1),
                epoch + u64::from(with_update),
            )
            .await
            .unwrap();
        if !with_update {
            // A direct retirement preserves observation time. A changed value
            // at that epoch contradicts the writer and must not release slots.
            sqlx::query("UPDATE file_locations SET observed_at = ? WHERE id = ?")
                .bind(
                    observed_at
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap(),
                )
                .bind(i64::try_from(id.0).unwrap())
                .execute(&mut **tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        let result = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await;
        if with_update {
            assert_eq!(result.unwrap().state, ArtifactCommitState::Failed);
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
            assert!(error.to_string().contains("staging observation"));
            assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
            assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
        }
    }
}

#[tokio::test]
async fn abort_commit_rejects_a_later_live_replacement_substituted_for_its_pin() {
    for proof_bearing in [false, true] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let (id, epoch) = prepared.finalize.staging_file_location.unwrap();
        let intent = cp
            .artifact_commit_intents()
            .require_intent(prepared.intent_id)
            .await
            .unwrap();
        let mut tx = voom_store::tx::begin_read_then_write(
            &StorePool::wrap(cp.pool_for_test()),
            "live replacement fixture",
        )
        .await
        .unwrap();
        let original = cp
            .identity()
            .get_file_location_in_tx(&mut tx, id)
            .await
            .unwrap()
            .unwrap();
        let (root, locator) = original.rooted_address().unwrap();
        cp.identity()
            .retire_file_location_in_tx(&mut tx, id, cp.clock().now(), epoch)
            .await
            .unwrap();
        let replacement = cp
            .identity()
            .create_file_location_in_tx(
                &mut tx,
                NewFileLocation {
                    file_version_id: original.file_version_id,
                    storage_root_id: root,
                    provider_relative_locator: locator.clone(),
                    proof: proof_bearing.then_some(LocationProof::LocalFileIdGeneration {
                        file_id: 42,
                        generation: 1,
                    }),
                    observed_at: if proof_bearing {
                        intent.requested_at
                    } else {
                        intent.requested_at + time::Duration::seconds(1)
                    },
                },
            )
            .await
            .unwrap()
            .id;
        tx.commit().await.unwrap();
        // Only the foreign key is damaged. Address, version and initial epoch
        // match, but its observation or proof contradicts the prepare generation.
        sqlx::query("UPDATE artifact_commit_intents SET staging_location_id = ? WHERE id = ?")
            .bind(i64::try_from(replacement.0).unwrap())
            .bind(i64::try_from(prepared.intent_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let error = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
        assert!(error.to_string().contains(if proof_bearing {
            "staging proof"
        } else {
            "staging observation"
        }));
        assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
        assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
        assert!(!file_location_retired(&cp, replacement).await);
    }
}

#[tokio::test]
async fn abort_commit_accepts_matching_already_retired_staging() {
    for with_occupant in [false, true] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let (id, epoch) = prepared.finalize.staging_file_location.unwrap();
        let other_version = if with_occupant {
            let source = cp
                .identity()
                .get_file_version(staged.source_file_version_id)
                .await
                .unwrap()
                .unwrap();
            Some(
                cp.identity()
                    .create_file_version(NewFileVersion {
                        file_asset_id: source.file_asset_id,
                        content_hash: "other bytes".to_owned(),
                        size_bytes: 11,
                        produced_by: ProducedBy::Ingest,
                        produced_from_version_id: None,
                        created_at: cp.clock().now(),
                    })
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let mut tx = voom_store::tx::begin_write_first(
            &StorePool::wrap(cp.pool_for_test()),
            "retire staging fixture",
        )
        .await
        .unwrap();
        let retired = cp
            .identity()
            .retire_file_location_in_tx(&mut tx, id, cp.clock().now(), epoch)
            .await
            .unwrap();
        let occupant = if let Some(version) = other_version {
            let (root, locator) = retired.rooted_address().unwrap();
            Some(
                cp.identity()
                    .create_file_location_in_tx(
                        &mut tx,
                        NewFileLocation {
                            file_version_id: version.id,
                            storage_root_id: root,
                            provider_relative_locator: locator.clone(),
                            proof: None,
                            observed_at: cp.clock().now(),
                        },
                    )
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        tx.commit().await.unwrap();
        assert_eq!(
            cp.abort_commit(staged.artifact_handle_id, prepared.intent_id)
                .await
                .unwrap()
                .state,
            ArtifactCommitState::Failed
        );
        if let Some(occupant) = occupant {
            // A new version's valid address reuse must not strand the old intent
            // or retire the new occupant while releasing that intent's slots.
            let current = cp
                .identity()
                .get_file_location(occupant.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.id, occupant.id);
            assert_eq!(current.epoch, occupant.epoch);
            assert_eq!(current.file_version_id, occupant.file_version_id);
            assert!(current.retired_at.is_none());
        }
    }
}

async fn prepare_for_abort(
    cp: &ControlPlane,
    staged: &VerifiedStage,
    dir: &Path,
) -> PreparedCommit {
    let prepare = super::prepare::prepare_commit(
        cp,
        CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: dir.join("abandoned.bin"),
            placement_intent: CommitPlacementIntent::Retained,
        },
    );
    on_one_connection(cp, prepare).await.unwrap()
}

async fn assert_abort_scope_lease_available(cp: &ControlPlane, version: FileVersionId) {
    use voom_store::repo::media::use_leases::{
        BlockingMode, IssuerKind, LeaseScope, NewUseLease, UseLeaseKind,
    };
    cp.use_leases()
        .acquire(NewUseLease {
            kind: UseLeaseKind::Playback,
            scope: LeaseScope::Version(version),
            issuer_kind: IssuerKind::User,
            issuer_ref: "after explicit abandonment".to_owned(),
            blocking_mode: BlockingMode::Advisory,
            ttl: Some(time::Duration::seconds(30)),
            acquired_at: cp.clock().now(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_reprepare_keeps_the_old_attempt_recoverable_until_the_default_returns() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    let (old_record_id, old_intent_id) =
        spawn_and_drive_authorize_only(&cp, &node, staged.artifact_handle_id, &target).await;
    let old_staging_location_id = intent_staging_location_id(&cp, old_intent_id).await;

    // The operator cleared the staging default after prepare: the successor
    // cannot resolve its containment root (ADR 0097 fails closed). Recovery
    // must not durably abort the old attempt it cannot replace.
    clear_test_default_staging_root(&cp).await;
    let err = cp
        .recover_commit(staged.artifact_handle_id)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::CommitFailure);
    assert_eq!(intent_state(&cp, old_intent_id).await, "authorized");
    assert_eq!(record_state(&cp, old_record_id).await, "pending");
    assert!(!file_location_retired(&cp, old_staging_location_id).await);
    assert_eq!(
        count_commit_records(&cp, staged.artifact_handle_id).await,
        1
    );

    // Once the operator restores the default, the same recovery succeeds.
    set_test_default_staging_root(&cp, voom_store::test_support::TEST_STORAGE_ROOT_ID).await;
    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();

    assert_eq!(report.state, ArtifactCommitState::Pending);
    assert_ne!(report.commit_record_id, old_record_id);
    assert_eq!(intent_state(&cp, old_intent_id).await, "aborted");
    assert_eq!(record_state(&cp, old_record_id).await, "failed");
    assert!(file_location_retired(&cp, old_staging_location_id).await);
    assert!(!target.exists());
    // ADR 0074: the successor's expected facts are pinned from verification.
    let (size_bytes, content_hash) = successor_expected_facts(&cp, report.commit_record_id).await;
    assert_eq!(size_bytes, u64::try_from(b"source bytes".len()).unwrap());
    assert_eq!(content_hash, blake3_checksum(b"source bytes"));
}

#[tokio::test]
async fn recovery_fences_the_aborted_intent_after_reprepare() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    let task = spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let old_intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    let authorized = node_authorize(&cp, &node, old_intent_id).await.unwrap();
    task.abort();

    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();
    let new_intent_id: i64 =
        sqlx::query_scalar("SELECT id FROM artifact_commit_intents WHERE commit_record_id = ?")
            .bind(i64::try_from(report.commit_record_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let new_intent_id = ArtifactCommitIntentId(u64::try_from(new_intent_id).unwrap());

    // A node still holding the aborted intent's fence can neither journal
    // nor complete over the successor generation.
    let applying = node_report_applying(&cp, &node, old_intent_id)
        .await
        .unwrap_err();
    assert_eq!(applying.error_code(), ErrorCode::Conflict);
    let complete = node_complete(&cp, &node, old_intent_id, &authorized.fence_hex)
        .await
        .unwrap_err();
    assert_eq!(complete.error_code(), ErrorCode::Conflict);
    assert_eq!(intent_state(&cp, old_intent_id).await, "aborted");
    assert_eq!(intent_state(&cp, new_intent_id).await, "pending");
    assert!(!target.exists());
}

#[tokio::test]
async fn recovery_abort_fails_closed_when_a_receipt_lands_after_classification() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    // Classification snapshot: authorized, receipt-less, at its current epoch.
    let task_cp = cp.clone();
    let task_target = target.clone();
    let driver = tokio::spawn(async move {
        task_cp
            .commit_artifact(CommitArtifactInput {
                artifact_handle_id: staged.artifact_handle_id,
                target_path: task_target,
                placement_intent: CommitPlacementIntent::Retained,
            })
            .await
    });
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    node_authorize(&cp, &node, intent_id).await.unwrap();
    let record = cp
        .artifacts()
        .list_commit_records(staged.artifact_handle_id)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let classified = cp
        .artifact_commit_intents()
        .require_intent(intent_id)
        .await
        .unwrap();

    // A node journals its mutation gate AFTER the classification snapshot:
    // the abort must fail closed instead of overriding the live journal.
    node_report_applying(&cp, &node, intent_id).await.unwrap();

    let error = super::recovery::abort_and_reprepare_report(
        &cp,
        &record,
        &classified,
        classified.intent_epoch,
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert!(
        error
            .to_string()
            .contains("changed under recovery classification")
    );
    assert_eq!(record_state(&cp, record.id).await, "pending");
    assert_eq!(
        count_commit_records(&cp, staged.artifact_handle_id).await,
        1
    );
    driver.abort();
}

#[tokio::test]
async fn recover_commit_requires_operator_when_target_already_exists() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    // Authorized but receipt-less, yet the target already exists (a crashed
    // node wrote it before journaling): the fresh successor prepare fails
    // closed instead of clobbering the occupying file, and the old attempt
    // stays recoverable once the operator clears the target.
    let (_, old_intent_id) =
        spawn_and_drive_authorize_only(&cp, &node, staged.artifact_handle_id, &target).await;
    std::fs::write(&target, b"occupying bytes").unwrap();

    let err = cp
        .recover_commit(staged.artifact_handle_id)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::CommitFailure);
    assert_eq!(std::fs::read(&target).unwrap(), b"occupying bytes");
    assert_eq!(intent_state(&cp, old_intent_id).await, "authorized");

    std::fs::remove_file(&target).unwrap();
    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();
    assert_eq!(report.state, ArtifactCommitState::Pending);
}

#[tokio::test]
async fn mark_pending_committed_contends_at_the_opener() {
    let (cp, _db, dir) = fixture().await;
    let staged =
        std::sync::Arc::new(stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await);
    let verification_id = cp
        .artifacts()
        .list_verifications(staged.artifact_handle_id)
        .await
        .unwrap()[0]
        .id;
    let target = dir.path().join("target.bin").display().to_string();
    let pending = create_pending_commit(&cp, &staged, verification_id, &target).await;
    // busy_timeout is connection-local; hold every slot while configuring it.
    let mut connections = Vec::new();
    for _ in 0..cp.pool_for_test().options().get_max_connections() {
        let mut connection = cp.pool_for_test().acquire().await.unwrap();
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut *connection)
            .await
            .unwrap();
        connections.push(connection);
    }
    drop(connections);
    let writer = cp
        .pool_for_test()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    let task = tokio::spawn({
        let cp = cp.clone();
        let staged = std::sync::Arc::clone(&staged);
        let target = target.clone();
        async move { mark_pending_committed(&cp, pending.id, &staged, &target).await }
    });
    let failure = task.await.unwrap_err();
    writer.rollback().await.unwrap();
    let reason = failure.to_string();
    assert!(reason.contains("test: mark pending committed"), "{reason}");
    assert!(!reason.contains("file_versions insert"), "{reason}");
    // Anti-vacuity: without the writer, the helper must perform the commit.
    mark_pending_committed(&cp, pending.id, &staged, &target).await;
    let record = cp
        .artifacts()
        .get_commit_record(pending.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.state, ArtifactCommitState::Committed);
}

#[tokio::test]
async fn duplicate_pending_committed_and_recovery_owners_are_rejected_by_repo_constraints() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let verification_id = cp
        .artifacts()
        .list_verifications(staged.artifact_handle_id)
        .await
        .unwrap()[0]
        .id;
    let target_a = dir.path().join("target-a.bin").display().to_string();
    let target_b = dir.path().join("target-b.bin").display().to_string();

    let pending = create_pending_commit(&cp, &staged, verification_id, &target_a).await;
    let duplicate_pending = create_pending_commit_result(&cp, &staged, verification_id, &target_b)
        .await
        .unwrap_err();
    assert_eq!(duplicate_pending.error_code(), ErrorCode::Conflict);

    mark_pending_committed(&cp, pending.id, &staged, &target_a).await;
    let duplicate_committed =
        create_pending_commit_result(&cp, &staged, verification_id, &target_b)
            .await
            .unwrap_err();
    assert_eq!(duplicate_committed.error_code(), ErrorCode::Conflict);

    let second = stage_and_verify_bytes(&cp, dir.path(), b"second bytes").await;
    let second_verification_id = cp
        .artifacts()
        .list_verifications(second.artifact_handle_id)
        .await
        .unwrap()[0]
        .id;
    let recovery = create_pending_commit(
        &cp,
        &second,
        second_verification_id,
        &dir.path().join("target-c.bin").display().to_string(),
    )
    .await;
    mark_pending_recovery(&cp, recovery.id).await;
    let duplicate_recovery = create_pending_commit_result(
        &cp,
        &second,
        second_verification_id,
        &dir.path().join("target-d.bin").display().to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(duplicate_recovery.error_code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn blocking_use_lease_blocks_prepare_before_pending_record() {
    use voom_store::repo::media::use_leases::{
        BlockingMode, IssuerKind, LeaseScope, NewUseLease, UseLeaseKind,
    };
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;

    // A blocking lease on the affected scope is refused at prepare, before
    // any durable record exists.
    cp.use_leases()
        .acquire(NewUseLease {
            kind: UseLeaseKind::Playback,
            scope: LeaseScope::Version(staged.source_file_version_id),
            issuer_kind: IssuerKind::User,
            issuer_ref: "watcher".to_owned(),
            blocking_mode: BlockingMode::Blocking,
            ttl: Some(time::Duration::seconds(3600)),
            acquired_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();

    let err = cp
        .commit_artifact(CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: dir.path().join("target.bin"),
            placement_intent: CommitPlacementIntent::Retained,
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::BlockedByUseLease);
    assert_no_commit_records(&cp, staged.artifact_handle_id).await;
}

#[tokio::test]
async fn authorize_rejects_out_of_band_blocking_lease_and_aborts_intent() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let intent_id =
        spawn_and_wait_pending_intent(&cp, staged.artifact_handle_id, dir.path().join("t.bin"))
            .await;

    // A lease that appears after prepare can only come from out of band
    // (another plane instance); simulate it at the storage layer. The
    // authorize-time gate re-run must still fail closed.
    sqlx::query(
        "INSERT INTO asset_use_leases \
         (kind, scope_version_id, issuer_kind, issuer_ref, blocking_mode, ttl_bound, \
          acquired_at, expires_at, clock_source) \
         VALUES ('playback', ?, 'user', 'out-of-band', 'blocking', 1, \
                 '1970-01-01T00:00:00Z', '9999-01-01T00:00:00Z', 'control_plane')",
    )
    .bind(i64::try_from(staged.source_file_version_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let err = node_authorize(&cp, &node, intent_id).await.unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::BlockedByUseLease);
    assert_eq!(intent_state(&cp, intent_id).await, "aborted");
}

#[tokio::test]
async fn authorize_refusal_by_another_node_touches_nothing() {
    let (cp, _db, dir) = fixture().await;
    let wrong = install_second_remote_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;

    let err = node_authorize(&cp, &wrong, prepared.intent_id)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    // A node that neither holds the pin nor owns the root cannot end the attempt.
    assert_drift_settled(&cp, &prepared, ("pending", "pending", false)).await;
}

#[tokio::test]
async fn authorize_rejects_staging_location_epoch_bump_and_aborts_intent() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let intent_id =
        spawn_and_wait_pending_intent(&cp, staged.artifact_handle_id, dir.path().join("t.bin"))
            .await;

    sqlx::query(
        "UPDATE file_locations SET epoch = epoch + 1 WHERE id = \
                 (SELECT staging_location_id FROM artifact_commit_intents WHERE id = ?)",
    )
    .bind(i64::try_from(intent_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let err = node_authorize(&cp, &node, intent_id).await.unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(intent_state(&cp, intent_id).await, "aborted");
    // The record is settled, but a pin at another epoch is not this intent's
    // unchanged staging and stays live.
    let record_id = latest_record_id(&cp, staged.artifact_handle_id).await;
    assert_eq!(record_state(&cp, record_id).await, "failed");
    let pin = intent_staging_location_id(&cp, intent_id).await;
    assert!(!file_location_retired(&cp, pin).await);
}

#[tokio::test]
async fn authorize_refusal_settles_and_releases_the_slot() {
    for cause in ["reassigned-root", "blocking-lease", "retired-pin"] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let other = install_second_remote_node(&cp).await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let undo = induce_refusal(&cp, cause, &other, &staged, &prepared).await;

        let err = node_authorize(&cp, &node, prepared.intent_id)
            .await
            .unwrap_err();
        let expected = if cause == "blocking-lease" {
            ErrorCode::BlockedByUseLease
        } else {
            ErrorCode::Conflict
        };
        assert_eq!(err.error_code(), expected, "{cause}: {err}");
        assert_drift_settled(&cp, &prepared, ("aborted", "failed", true)).await;

        sqlx::raw_sql(undo)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let successor = prepare_for_abort(&cp, &staged, dir.path()).await;
        assert_ne!(successor.record.id, prepared.record.id, "{cause}");
        assert_eq!(intent_state(&cp, successor.intent_id).await, "pending");
    }
}

#[tokio::test]
async fn authorize_refusal_keeps_its_error_when_settlement_fails() {
    for corruption in ["retirement-tripwire", "pending-epoch", "owner-probe"] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let other = install_second_remote_node(&cp).await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        induce_refusal(&cp, "reassigned-root", &other, &staged, &prepared).await;
        let sql = match corruption {
            "retirement-tripwire" => {
                "CREATE TRIGGER fail_drift_retirement BEFORE UPDATE OF retired_at ON file_locations BEGIN SELECT RAISE(FAIL, 'drift retirement tripwire'); END"
            }
            "pending-epoch" => "UPDATE artifact_commit_intents SET intent_epoch = 1",
            _ => {
                "UPDATE artifact_verifications SET report = json_set(report, '$.owner_probe', json('{}'))"
            }
        };
        sqlx::raw_sql(sql)
            .execute(cp.pool_for_test())
            .await
            .unwrap();

        let err = node_authorize(&cp, &node, prepared.intent_id)
            .await
            .unwrap_err();
        let expected = if corruption == "owner-probe" {
            ErrorCode::DbUnreachable
        } else {
            ErrorCode::Conflict
        };
        assert_eq!(err.error_code(), expected, "{corruption}: {err}");
        assert_drift_settled(&cp, &prepared, ("pending", "pending", false)).await;
    }
}

#[tokio::test]
async fn authorize_refusal_keeps_extraction_members_for_group_abandonment() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_extraction_member(&cp, &staged, &prepared, true).await;
    let input = crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
        intent_id: prepared.intent_id,
        node_id: node.node_id,
        token: node.token.clone(),
        incarnation_id: node.incarnation_id,
        idempotency_key: unique_key("group-drift"),
        request_hash: unique_key("group-drift-hash"),
    };
    let refusal = VoomError::Conflict("group member refused".to_owned());

    // Settlement is driven directly: a genuine member carries owner evidence
    // the authorization guard would otherwise demand first.
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(cp.pool_for_test()),
        "test: group drift",
    )
    .await
    .unwrap();
    super::intent::settle_pending_on_drift_in_tx(&cp, &mut tx, &input, cp.clock().now(), &refusal)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Extraction-group abandonment (#927) owns the record and pin.
    assert_drift_settled(&cp, &prepared, ("aborted", "pending", false)).await;
}

#[tokio::test]
async fn replayed_authorize_refusal_returns_the_stored_error() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let other = install_second_remote_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    let undo = induce_refusal(&cp, "reassigned-root", &other, &staged, &prepared).await;
    let authorize = || {
        cp.remote_authorize_commit_intent(
            crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
                intent_id: prepared.intent_id,
                node_id: node.node_id,
                token: node.token.clone(),
                incarnation_id: node.incarnation_id,
                idempotency_key: "drift-refusal-replay".to_owned(),
                request_hash: "drift-refusal-replay-hash".to_owned(),
            },
        )
    };

    let first = authorize().await.unwrap_err();
    assert_drift_settled(&cp, &prepared, ("aborted", "failed", true)).await;
    sqlx::raw_sql(undo)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let replayed = authorize().await.unwrap_err();
    assert_eq!(replayed.error_code(), first.error_code());
    assert_eq!(replayed.to_string(), first.to_string());
    assert_drift_settled(&cp, &prepared, ("aborted", "failed", true)).await;
}

/// Make the owner's authorization refuse; returns SQL that removes the cause.
async fn induce_refusal(
    cp: &ControlPlane,
    cause: &str,
    other: &SimulatedOwnerNode,
    staged: &VerifiedStage,
    prepared: &PreparedCommit,
) -> &'static str {
    let (sql, undo) = match cause {
        "reassigned-root" => (
            format!(
                "UPDATE library_roots SET owner_node_id = {} WHERE id = 9000001",
                other.node_id.0
            ),
            "UPDATE library_roots SET owner_node_id = (SELECT owner_node_id FROM artifact_commit_intents ORDER BY id LIMIT 1) WHERE id = 9000001",
        ),
        "blocking-lease" => (
            format!(
                "INSERT INTO asset_use_leases (kind, scope_version_id, issuer_kind, issuer_ref, blocking_mode, ttl_bound, acquired_at, expires_at, clock_source) VALUES ('playback', {}, 'user', 'out-of-band', 'blocking', 1, '1970-01-01T00:00:00Z', '9999-01-01T00:00:00Z', 'control_plane')",
                staged.source_file_version_id.0
            ),
            "DELETE FROM asset_use_leases",
        ),
        _ => (
            format!(
                "UPDATE file_locations SET epoch = epoch + 1, retired_at = '1970-01-01T00:00:01Z' WHERE id = {}",
                prepared.finalize.staging_file_location.unwrap().0.0
            ),
            "SELECT 1",
        ),
    };
    sqlx::raw_sql(&sql)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    undo
}

/// Assert (intent state, record state, staging pin retired).
async fn assert_drift_settled(
    cp: &ControlPlane,
    prepared: &PreparedCommit,
    (intent, record, retired): (&str, &str, bool),
) {
    assert_eq!(intent_state(cp, prepared.intent_id).await, intent);
    assert_eq!(record_state(cp, prepared.record.id).await, record);
    let pin = prepared.finalize.staging_file_location.unwrap().0;
    assert_eq!(file_location_retired(cp, pin).await, retired);
}

#[tokio::test]
async fn authorize_rejects_root_reassignment_and_aborts_intent() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let other = install_second_remote_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let intent_id =
        spawn_and_wait_pending_intent(&cp, staged.artifact_handle_id, dir.path().join("t.bin"))
            .await;

    sqlx::query("UPDATE library_roots SET owner_node_id = ? WHERE id = 9000001")
        .bind(i64::try_from(other.node_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();

    let err = node_authorize(&cp, &node, intent_id).await.unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(intent_state(&cp, intent_id).await, "aborted");
}

#[tokio::test]
async fn authorize_rejects_stale_incarnation_without_touching_intent() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let stale = SimulatedOwnerNode {
        incarnation_id: "fedcba9876543210fedcba9876543210".parse().unwrap(),
        ..node.clone()
    };
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let intent_id =
        spawn_and_wait_pending_intent(&cp, staged.artifact_handle_id, dir.path().join("t.bin"))
            .await;

    // The incarnation fence fails before any reservation: unauthenticated
    // callers never mutate the intent.
    let err = node_authorize(&cp, &stale, intent_id).await.unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(intent_state(&cp, intent_id).await, "pending");
}

// --- open intent listing (node pull) ------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "the open-listing lifecycle drive reads linearly; splitting scatters the sequence"
)]
#[tokio::test]
async fn remote_open_commit_intents_lists_caller_owned_open_intents_only() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let handle = staged.artifact_handle_id;
    let target = dir.path().join("target.bin");

    // Prepare one fenced intent and leave it undriven until the listing
    // assertions below have run.
    let task_cp = cp.clone();
    let task_target = target.clone();
    let driver = tokio::spawn(async move {
        task_cp
            .commit_artifact(CommitArtifactInput {
                artifact_handle_id: handle,
                target_path: task_target,
                placement_intent: CommitPlacementIntent::Retained,
            })
            .await
    });
    let intent_id = wait_pending_intent_id(&cp, handle).await;

    let open_input = crate::artifact::commit::intent::RemoteCommitIntentsOpenInput {
        node_id: node.node_id,
        token: node.token.clone(),
        incarnation_id: node.incarnation_id,
    };
    let listing = cp
        .remote_open_commit_intents(open_input.clone())
        .await
        .unwrap();
    assert_eq!(listing.intents.len(), 1);
    assert_eq!(listing.intents[0].id, intent_id);
    assert_eq!(listing.intents[0].state, "pending");
    assert_eq!(listing.intents[0].artifact_handle_id, handle);
    // The fence value never travels in the listing projection.
    let wire = serde_json::to_string(&listing).unwrap();
    assert!(
        !wire.contains("fence"),
        "open listing leaked fence material: {wire}"
    );

    // A different authenticated remote node owns no roots and sees nothing.
    let other = install_second_remote_node(&cp).await;
    let other_listing = cp
        .remote_open_commit_intents(
            crate::artifact::commit::intent::RemoteCommitIntentsOpenInput {
                node_id: other.node_id,
                token: other.token.clone(),
                incarnation_id: other.incarnation_id,
            },
        )
        .await
        .unwrap();
    assert!(other_listing.intents.is_empty());

    // Bad credentials are rejected before any listing work happens.
    let unauthorized = cp
        .remote_open_commit_intents(
            crate::artifact::commit::intent::RemoteCommitIntentsOpenInput {
                token: secrecy::SecretString::from("not-the-token".to_owned()),
                ..open_input.clone()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(unauthorized.code(), ErrorCode::Unauthorized.as_str());

    // After authorization the listing reflects the new state and the same
    // pinned scope the fenced outcome carries.
    let authorized = node_authorize(&cp, &node, intent_id).await.unwrap();
    let listing = cp
        .remote_open_commit_intents(open_input.clone())
        .await
        .unwrap();
    assert_eq!(listing.intents.len(), 1);
    assert_eq!(listing.intents[0].state, "authorized");
    assert_eq!(
        listing.intents[0].staging_storage_root_id,
        authorized.staging_storage_root_id
    );
    assert_eq!(
        listing.intents[0].staging_provider_relative_locator,
        authorized.staging_provider_relative_locator
    );
    assert_eq!(
        listing.intents[0].target_storage_root_id,
        authorized.target_storage_root_id
    );
    assert_eq!(
        listing.intents[0].target_provider_relative_locator,
        authorized.target_provider_relative_locator
    );
    assert_eq!(
        listing.intents[0].expected_facts.size_bytes,
        authorized.expected_size_bytes
    );
    assert_eq!(
        listing.intents[0].expected_facts.content_hash,
        authorized.expected_content_hash
    );

    // Converge the intent; completed intents drop out of the listing.
    node_report_applying(&cp, &node, intent_id).await.unwrap();
    let staged_path = rooted_path(
        &cp,
        authorized.staging_storage_root_id.0,
        &authorized.staging_provider_relative_locator,
    )
    .await;
    let bytes = std::fs::read(&staged_path).unwrap();
    std::fs::copy(&staged_path, &target).unwrap();
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap();
    node_complete(&cp, &node, intent_id, &authorized.fence_hex)
        .await
        .unwrap();
    let final_listing = cp.remote_open_commit_intents(open_input).await.unwrap();
    assert!(final_listing.intents.is_empty());

    // The waiting prepare leg sees the converged committed record.
    let report = driver.await.unwrap().unwrap();
    assert_eq!(report.state, ArtifactCommitState::Committed);
}
// --- receipt ordering and fence ----------------------------------------------

#[tokio::test]
async fn applied_receipt_before_applying_journal_is_rejected() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    node_authorize(&cp, &node, intent_id).await.unwrap();

    // The applying journal is the sole mutation gate: an outcome receipt
    // without it is an ordering violation.
    let bytes = std::fs::read(&staged.staging_path).unwrap();
    let err = node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);

    node_report_applying(&cp, &node, intent_id).await.unwrap();
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap();
    assert_eq!(intent_receipt_kind(&cp, intent_id).await, "applied");
}

#[tokio::test]
async fn complete_rejects_fence_mismatch_then_accepts_exact_fence() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    let outcome = node_authorize(&cp, &node, intent_id).await.unwrap();
    node_report_applying(&cp, &node, intent_id).await.unwrap();
    std::fs::copy(&staged.staging_path, &target).unwrap();
    let bytes = std::fs::read(&staged.staging_path).unwrap();
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap();

    let wrong_fence = format!("{:064}", 0);
    let err = node_complete(&cp, &node, intent_id, &wrong_fence)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);

    let completed = node_complete(&cp, &node, intent_id, &outcome.fence_hex)
        .await
        .unwrap();
    assert_eq!(completed.intent_id, intent_id);
    assert_eq!(
        record_state(&cp, completed.commit_record_id).await,
        "committed"
    );
}
/// The incarnation-pin policy of ADR 0074 (issue #524): post-authorization
/// mutations revalidate the caller's token against its currently-active
/// incarnation plus the pinned epochs — never against the pinned
/// `owner_incarnation_id` — while the one-time fence stays bound to the
/// authorizing incarnation's replay slot. A storage owner that re-registered
/// under a fresh incarnation mid-promotion therefore resumes and converges
/// the intent instead of wedging it into operator-required recovery.
#[tokio::test]
async fn post_authorization_mutations_follow_the_active_incarnation_not_the_pin() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    let outcome = node_authorize(&cp, &node, intent_id).await.unwrap();

    // The node re-registers: a fresh incarnation becomes the active fence.
    let fresh = SimulatedOwnerNode::new().unwrap();
    // Re-registration supersedes the prior active incarnation, then points
    // the node's active-incarnation fence at the new row.
    sqlx::query(
        "UPDATE node_incarnations SET status = 'superseded', \
         ended_at = '1970-01-01T00:01:00Z', end_reason = 'superseded' \
         WHERE node_id = ? AND status = 'active'",
    )
    .bind(i64::try_from(node.node_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    fresh
        .install_for(cp.pool_for_test(), node.node_id)
        .await
        .unwrap();

    // A fresh authorize is refused fail-closed: the intent is no longer
    // pending, so no second fence can be minted for it.
    let err = node_authorize(&cp, &fresh, intent_id).await.unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(intent_state(&cp, intent_id).await, "authorized");

    // Receipts from the fresh active incarnation are accepted.
    node_report_applying(&cp, &fresh, intent_id).await.unwrap();
    std::fs::copy(&staged.staging_path, &target).unwrap();
    let bytes = std::fs::read(&staged.staging_path).unwrap();
    node_report_outcome(
        &cp,
        &fresh,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap();

    // Completion with the exact fence converges rather than routing the
    // resumed promotion into recovery.
    let completed = node_complete(&cp, &fresh, intent_id, &outcome.fence_hex)
        .await
        .unwrap();
    assert_eq!(completed.intent_id, intent_id);
    assert_eq!(
        record_state(&cp, completed.commit_record_id).await,
        "committed"
    );
}

#[test]
fn authorize_outcome_debug_redacts_fence_hex() {
    let outcome = crate::artifact::commit::intent::AuthorizeCommitOutcome {
        intent_id: ArtifactCommitIntentId(1),
        commit_record_id: ArtifactCommitRecordId(1),
        staging_storage_root_id: StorageRootId(1),
        staging_provider_relative_locator: "staging/a.bin".to_owned(),
        source_storage_root_id: StorageRootId(1),
        source_provider_relative_locator: voom_core::ProviderRelativeLocator::new(
            "sources/a.bin".to_owned(),
        )
        .unwrap(),
        target_storage_root_id: StorageRootId(1),
        target_provider_relative_locator: "committed/a.bin".to_owned(),
        expected_size_bytes: 1,
        expected_content_hash: "blake3:x".to_owned(),
        fence_hex: "deadbeef".to_owned(),
    };
    let rendered = format!("{outcome:?}");
    assert!(!rendered.contains("deadbeef"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
}

#[test]
fn complete_input_debug_redacts_fence_hex() {
    let input = crate::artifact::commit::intent::RemoteCommitCompleteInput {
        intent_id: ArtifactCommitIntentId(1),
        node_id: NodeId(1),
        token: secrecy::SecretString::from("node-token".to_owned()),
        incarnation_id: "fedcba9876543210fedcba9876543210".parse().unwrap(),
        idempotency_key: "key".to_owned(),
        request_hash: "hash".to_owned(),
        fence_hex: "deadbeef".to_owned(),
    };
    let rendered = format!("{input:?}");
    assert!(!rendered.contains("deadbeef"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
}

/// Regression (ADR 0013): `AuthorizeCommitOutcome` is deserialized at the
/// replay boundary, so an added or corrupted field in the stored capability-
/// bearing payload must fail closed.
#[test]
fn authorize_outcome_replay_decode_rejects_unknown_fields() {
    use crate::artifact::commit::intent::AuthorizeCommitOutcome;
    let mut value = serde_json::to_value(AuthorizeCommitOutcome {
        intent_id: ArtifactCommitIntentId(1),
        commit_record_id: ArtifactCommitRecordId(1),
        staging_storage_root_id: StorageRootId(1),
        staging_provider_relative_locator: "staging/a.bin".to_owned(),
        source_storage_root_id: StorageRootId(1),
        source_provider_relative_locator: voom_core::ProviderRelativeLocator::new(
            "sources/a.bin".to_owned(),
        )
        .unwrap(),
        target_storage_root_id: StorageRootId(1),
        target_provider_relative_locator: "committed/a.bin".to_owned(),
        expected_size_bytes: 1,
        expected_content_hash: "blake3:x".to_owned(),
        fence_hex: "deadbeef".to_owned(),
    })
    .unwrap();
    value["bogus"] = serde_json::json!("field");
    assert!(
        serde_json::from_value::<AuthorizeCommitOutcome>(value).is_err(),
        "unknown fields must be rejected on the replay decode boundary"
    );
}

// --- idempotent replays (G3/G4) -----------------------------------------------

#[tokio::test]
async fn replayed_authorize_returns_identical_stored_outcome() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let intent_id =
        spawn_and_wait_pending_intent(&cp, staged.artifact_handle_id, dir.path().join("t.bin"))
            .await;

    let first = cp
        .remote_authorize_commit_intent(
            crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
                intent_id,
                node_id: node.node_id,
                token: node.token.clone(),
                incarnation_id: node.incarnation_id,
                idempotency_key: "sim-authorize-replay".to_owned(),
                request_hash: "sim-authorize-replay-hash".to_owned(),
            },
        )
        .await
        .unwrap();
    let second = cp
        .remote_authorize_commit_intent(
            crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
                intent_id,
                node_id: node.node_id,
                token: node.token.clone(),
                incarnation_id: node.incarnation_id,
                idempotency_key: "sim-authorize-replay".to_owned(),
                request_hash: "sim-authorize-replay-hash".to_owned(),
            },
        )
        .await
        .unwrap();

    assert_eq!(first, second);
    assert!(!second.fence_hex.is_empty());
}

#[tokio::test]
async fn replayed_complete_returns_identical_stored_outcome() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    let authorized = node_authorize(&cp, &node, intent_id).await.unwrap();
    node_report_applying(&cp, &node, intent_id).await.unwrap();
    std::fs::copy(&staged.staging_path, &target).unwrap();
    let bytes = std::fs::read(&staged.staging_path).unwrap();
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap();

    let complete_input = crate::artifact::commit::intent::RemoteCommitCompleteInput {
        intent_id,
        node_id: node.node_id,
        token: node.token.clone(),
        incarnation_id: node.incarnation_id,
        idempotency_key: "sim-complete-replay".to_owned(),
        request_hash: "sim-complete-replay-hash".to_owned(),
        fence_hex: authorized.fence_hex.clone(),
    };
    let complete = Box::pin(cp.remote_complete_commit_intent(complete_input.clone()));
    let first = on_one_connection(&cp, complete).await.unwrap();
    let second = cp
        .remote_complete_commit_intent(complete_input)
        .await
        .unwrap();
    assert_eq!(first, second);
    // The fence was consumed once; a second generation was never created.
    assert_eq!(
        count_commit_records(&cp, staged.artifact_handle_id).await,
        1
    );
}

// --- recovery classification (spec step 7) -------------------------------------

#[tokio::test]
async fn recover_commit_redrives_after_supplemental_resolved_not_applied() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    drive_authorize_and_applying(&cp, &node, intent_id).await;
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
            reason: "node crashed mid-promotion".to_owned(),
        }),
    )
    .await
    .unwrap();

    // The owner's read-only re-observation finds no target and no temp
    // sibling: positive evidence promotion never happened.
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
            reason: RESOLVED_NOT_APPLIED_REASON.to_owned(),
        }),
    )
    .await
    .unwrap();

    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();

    assert_eq!(report.state, ArtifactCommitState::Pending);
    assert!(!target.exists());
    assert_eq!(intent_state(&cp, intent_id).await, "aborted");
}

#[tokio::test]
async fn recover_commit_requires_operator_for_mismatched_receipt() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    drive_authorize_and_applying(&cp, &node, intent_id).await;
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
            reason: "target exists with different bytes".to_owned(),
            observed: None,
        }),
    )
    .await
    .unwrap();

    let err = cp
        .recover_commit(staged.artifact_handle_id)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    // Operator-required evidence keeps the stuck rows in place.
    assert_eq!(intent_state(&cp, intent_id).await, "recovery_required");
}

#[tokio::test]
async fn recover_commit_requires_operator_for_unresolved_outcome_unknown() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");
    spawn_commit_task(&cp, staged.artifact_handle_id, &target);
    let intent_id = wait_pending_intent_id(&cp, staged.artifact_handle_id).await;
    drive_authorize_and_applying(&cp, &node, intent_id).await;
    node_report_outcome(
        &cp,
        &node,
        intent_id,
        CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
            reason: "node crashed mid-promotion".to_owned(),
        }),
    )
    .await
    .unwrap();

    let err = cp
        .recover_commit(staged.artifact_handle_id)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(intent_state(&cp, intent_id).await, "recovery_required");
}

#[tokio::test]
async fn recover_commit_without_non_terminal_commit_is_conflict() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    commit_with_node(
        &cp,
        &node,
        CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: dir.path().join("target.bin"),
            placement_intent: CommitPlacementIntent::Retained,
        },
    )
    .await
    .unwrap();

    let err = cp
        .recover_commit(staged.artifact_handle_id)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
}

// --- convergence deadline ------------------------------------------------------

#[tokio::test]
async fn convergence_deadline_names_pending_intent_and_keeps_record_recoverable() {
    let (cp, _db, dir) = fixture().await;
    // No simulated node drives the pending intent.
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let target = dir.path().join("target.bin");

    let err = cp
        .commit_artifact(CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: target.clone(),
            placement_intent: CommitPlacementIntent::Retained,
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::CommitFailure);
    assert!(
        err.to_string().contains("artifact_commit_intent"),
        "deadline error must name the pending intent: {err}"
    );
    assert!(!target.exists());
    // The record stays pending and recoverable.
    assert_eq!(
        count_commit_records(&cp, staged.artifact_handle_id).await,
        1
    );
    let report = cp.recover_commit(staged.artifact_handle_id).await.unwrap();
    assert_eq!(report.state, ArtifactCommitState::Pending);
}

#[derive(Debug, Clone)]
struct VerifiedStage {
    artifact_handle_id: ArtifactHandleId,
    artifact_location_id: voom_core::ArtifactLocationId,
    source_file_version_id: FileVersionId,
    staging_path: PathBuf,
}

async fn fixture() -> (
    ControlPlane,
    voom_test_support::TempDatabase,
    tempfile::TempDir,
) {
    let db = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", db.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let cp = ControlPlane::open_with_pool_and_rng(
        pool.into(),
        std::sync::Arc::new(voom_core::SystemClock),
        std::sync::Arc::new(std::sync::Mutex::new(FrozenRng::new(u32::MAX))),
    )
    .await
    .unwrap();
    voom_store::test_support::set_test_storage_root_self_defaults(cp.pool_for_test())
        .await
        .unwrap();
    (cp, db, artifact_tempdir())
}

async fn insert_active_test_root(cp: &ControlPlane, id: StorageRootId, path: &Path) {
    sqlx::query(
        "INSERT INTO library_roots \
         (id, library_id, owner_node_id, provider_kind, provider_locator, display_locator, state, \
          root_epoch, activation_identity, include_globs, exclude_globs, extension_allowlist, \
          scan_mode, symlink_policy, hidden_file_policy, stability_seconds, debounce_seconds, \
          enabled, created_at, updated_at) \
         VALUES (?, 9000001, 9000001, 'local_filesystem', ?, ?, 'active', 1, 'test-owner', \
                 '[]', '[]', '[]', 'manual_recursive', 'reject', 'ignore', 0, 0, 1, \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .bind(i64::try_from(id.0).unwrap())
    .bind(path.display().to_string())
    .bind(path.display().to_string())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

async fn set_test_default_staging_root(cp: &ControlPlane, id: StorageRootId) {
    sqlx::query("UPDATE library_roots SET default_staging_root_id = ? WHERE id = 9000001")
        .bind(i64::try_from(id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

async fn clear_test_default_staging_root(cp: &ControlPlane) {
    sqlx::query("UPDATE library_roots SET default_staging_root_id = NULL WHERE id = 9000001")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

async fn intent_staging_location_id(
    cp: &ControlPlane,
    intent_id: ArtifactCommitIntentId,
) -> voom_core::FileLocationId {
    let id: i64 =
        sqlx::query_scalar("SELECT staging_location_id FROM artifact_commit_intents WHERE id = ?")
            .bind(i64::try_from(intent_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    voom_core::FileLocationId(u64::try_from(id).unwrap())
}

async fn successor_expected_facts(
    cp: &ControlPlane,
    record_id: ArtifactCommitRecordId,
) -> (u64, String) {
    let mut tx = voom_store::tx::begin_read_only(
        &StorePool::wrap(cp.pool_for_test()),
        "test: successor facts",
    )
    .await
    .unwrap();
    let intent = cp
        .artifact_commit_intents()
        .get_by_commit_record_in_tx(&mut tx, record_id)
        .await
        .unwrap()
        .unwrap();
    (
        intent.expected_facts.size_bytes,
        intent.expected_facts.content_hash,
    )
}

async fn file_location_retired(cp: &ControlPlane, id: voom_core::FileLocationId) -> bool {
    let retired_at: Option<String> =
        sqlx::query_scalar("SELECT retired_at FROM file_locations WHERE id = ?")
            .bind(i64::try_from(id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    retired_at.is_some()
}

fn artifact_tempdir() -> tempfile::TempDir {
    tempfile::TempDir::new_in(std::env::current_dir().unwrap()).unwrap()
}

async fn stage_bytes(
    cp: &ControlPlane,
    dir: &Path,
    bytes: &[u8],
) -> voom_test_support::staging_seed::SeededStagedArtifact {
    let source = unique_path(dir, "source.bin");
    let staging = unique_path(dir, "staged.bin");
    std::fs::write(&source, bytes).unwrap();
    let seeded = seed_source(cp, &source, bytes).await;
    std::fs::write(&staging, bytes).unwrap();
    voom_test_support::staging_seed::seed_staged_artifact(
        cp.pool_for_test(),
        seeded.file_version_id,
        &staging,
    )
    .await
    .unwrap()
}

async fn stage_and_verify_bytes(cp: &ControlPlane, dir: &Path, bytes: &[u8]) -> VerifiedStage {
    let staged = stage_bytes(cp, dir, bytes).await;
    verify_artifact_with_dispatcher(
        cp,
        VerifyArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            staging_root: staged
                .staging_path
                .parent()
                .map_or_else(|| std::path::PathBuf::from("/"), ToOwned::to_owned),
        },
        &StaticDispatcher::success(bytes.to_vec()),
        &NoVerifyArtifactHooks,
    )
    .await
    .unwrap();
    VerifiedStage {
        artifact_handle_id: staged.artifact_handle_id,
        artifact_location_id: staged.artifact_location_id,
        source_file_version_id: staged.source_file_version_id,
        staging_path: staged.staging_path,
    }
}

#[derive(Debug, Clone, Copy)]
struct SeededSource {
    file_version_id: FileVersionId,
}

async fn seed_source(cp: &ControlPlane, path: &Path, bytes: &[u8]) -> SeededSource {
    let outcome = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    &path.display().to_string(),
                ),
                content_hash: blake3_checksum(bytes),
                size_bytes: u64::try_from(bytes.len()).unwrap(),
                observed_at: OffsetDateTime::UNIX_EPOCH,
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    let IngestOutcome::NewFileAsset {
        file_version_id, ..
    } = outcome
    else {
        panic!("seed_source should create a new file asset");
    };
    SeededSource { file_version_id }
}

async fn create_pending_commit(
    cp: &ControlPlane,
    staged: &VerifiedStage,
    verification_id: ArtifactVerificationId,
    target_path: &str,
) -> voom_store::repo::media::artifacts::ArtifactCommitRecord {
    create_pending_commit_result(cp, staged, verification_id, target_path)
        .await
        .unwrap()
}

async fn create_pending_commit_result(
    cp: &ControlPlane,
    staged: &VerifiedStage,
    verification_id: ArtifactVerificationId,
    target_path: &str,
) -> Result<voom_store::repo::media::artifacts::ArtifactCommitRecord, VoomError> {
    let target_relative_locator =
        voom_store::test_support::test_relative_locator(target_path).into_inner();
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    let result = cp
        .artifacts()
        .create_pending_commit_in_tx(
            &mut tx,
            NewArtifactCommitRecord {
                artifact_handle_id: staged.artifact_handle_id,
                source_file_version_id: staged.source_file_version_id,
                verification_id,
                target_path: target_path.to_owned(),
                temp_path: Some(format!("{target_path}.tmp")),
                report: serde_json::json!({
                    "test": true,
                    "rooted_target": {
                        "storage_root_id": voom_store::test_support::TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": target_relative_locator,
                    },
                }),
                started_at: OffsetDateTime::UNIX_EPOCH,
                placement_intent:
                    voom_store::repo::media::artifacts::CommitPlacementIntent::Retained,
            },
        )
        .await;
    match result {
        Ok(record) => {
            tx.commit().await.unwrap();
            Ok(record)
        }
        Err(err) => Err(err),
    }
}

// The in-crate test build compiles a distinct `voom-control-plane` instance
// from the one voom-test-support links, so the case calls are driven through
// these thin local wrappers instead of the shared helper's methods.

fn spawn_commit_task(
    cp: &ControlPlane,
    artifact_handle_id: ArtifactHandleId,
    target_path: &Path,
) -> tokio::task::JoinHandle<Result<CommitArtifactReport, CommitArtifactCommandError>> {
    spawn_commit_task_with(
        cp,
        artifact_handle_id,
        target_path,
        CommitPlacementIntent::Retained,
    )
}

fn spawn_commit_task_with(
    cp: &ControlPlane,
    artifact_handle_id: ArtifactHandleId,
    target_path: &Path,
    placement_intent: CommitPlacementIntent,
) -> tokio::task::JoinHandle<Result<CommitArtifactReport, CommitArtifactCommandError>> {
    let task_cp = cp.clone();
    let task_target = target_path.to_path_buf();
    tokio::spawn(async move {
        task_cp
            .commit_artifact(CommitArtifactInput {
                artifact_handle_id,
                target_path: task_target,
                placement_intent,
            })
            .await
    })
}

/// Spawn `commit_artifact` and wait until its pending intent row appears.
async fn spawn_and_wait_pending_intent(
    cp: &ControlPlane,
    artifact_handle_id: ArtifactHandleId,
    target_path: PathBuf,
) -> ArtifactCommitIntentId {
    let _task = spawn_commit_task(cp, artifact_handle_id, &target_path);
    wait_pending_intent_id(cp, artifact_handle_id).await
}

/// Spawn a commit, authorize it, and leave the commit task waiting with an
/// authorized receipt-less intent. Returns the stuck record and intent ids.
async fn spawn_and_drive_authorize_only(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    artifact_handle_id: ArtifactHandleId,
    target_path: &Path,
) -> (ArtifactCommitRecordId, ArtifactCommitIntentId) {
    let task = spawn_commit_task(cp, artifact_handle_id, target_path);
    let intent_id = wait_pending_intent_id(cp, artifact_handle_id).await;
    node_authorize(cp, node, intent_id).await.unwrap();
    let record_id = latest_record_id(cp, artifact_handle_id).await;
    task.abort();
    (record_id, intent_id)
}

/// Spawn a commit and drive the node half to "applied but not completed":
/// matching bytes promoted, applied receipt reported, no completion.
async fn spawn_and_drive_to_applied_not_completed(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    artifact_handle_id: ArtifactHandleId,
    target_path: &Path,
) {
    let task = spawn_commit_task(cp, artifact_handle_id, target_path);
    let intent_id = wait_pending_intent_id(cp, artifact_handle_id).await;
    // The staged bytes live beside the target in the fixture directory.
    let staging_path = staging_path_for(cp, artifact_handle_id).await;
    drive_to_applied_not_completed(cp, node, intent_id, target_path, &staging_path).await;
    task.abort();
}

/// Resolve the staged bytes' path for the handle's live staging location.
async fn staging_path_for(cp: &ControlPlane, artifact_handle_id: ArtifactHandleId) -> PathBuf {
    let report: String = sqlx::query_scalar(
        "SELECT report FROM artifact_commit_records WHERE artifact_handle_id = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(i64::try_from(artifact_handle_id.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&report).unwrap();
    PathBuf::from(value["staging_path"].as_str().unwrap().to_owned())
}
async fn mark_pending_committed(
    cp: &ControlPlane,
    commit_id: ArtifactCommitRecordId,
    staged: &VerifiedStage,
    target_path: &str,
) {
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(cp.pool_for_test()),
        "test: mark pending committed",
    )
    .await
    .unwrap();
    let source = cp
        .identity()
        .get_file_version_in_tx(&mut tx, staged.source_file_version_id)
        .await
        .unwrap()
        .unwrap();
    let version = cp
        .identity()
        .create_file_version_in_tx(
            &mut tx,
            NewFileVersion {
                file_asset_id: source.file_asset_id,
                content_hash: blake3_checksum(b"source bytes"),
                size_bytes: 12,
                produced_by: ProducedBy::StagedCommit,
                produced_from_version_id: Some(source.id),
                created_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    let location = cp
        .identity()
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    target_path,
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    cp.artifacts()
        .mark_commit_committed_in_tx(
            &mut tx,
            commit_id,
            version.id,
            location.id,
            OffsetDateTime::UNIX_EPOCH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn mark_pending_recovery(cp: &ControlPlane, commit_id: ArtifactCommitRecordId) {
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    cp.artifacts()
        .mark_commit_recovery_required_in_tx(
            &mut tx,
            commit_id,
            ArtifactCommitFailure {
                failure_class: FailureClass::CommitFailure,
                error_code: ErrorCode::CommitFailure,
                message: "injected".to_owned(),
                finished_at: OffsetDateTime::UNIX_EPOCH,
            },
            "injected".to_owned(),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn assert_no_commit_records(cp: &ControlPlane, handle_id: ArtifactHandleId) {
    assert_eq!(count_commit_records(cp, handle_id).await, 0);
}

async fn count_commit_records(cp: &ControlPlane, handle_id: ArtifactHandleId) -> usize {
    cp.artifacts()
        .list_commit_records(handle_id)
        .await
        .unwrap()
        .len()
}

async fn count_events(cp: &ControlPlane, kind: EventKind) -> usize {
    cp.events()
        .list(
            EventFilter {
                kind: Some(kind),
                ..EventFilter::default()
            },
            Page {
                limit: 20,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .items
        .len()
}

fn unique_path(dir: &Path, file_name: &str) -> PathBuf {
    dir.join(format!(
        "{}-{file_name}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn blake3_checksum(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

#[derive(Debug)]
struct StaticDispatcher {
    bytes: Vec<u8>,
}

impl StaticDispatcher {
    fn success(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}

#[async_trait]
impl VerifyArtifactDispatcher for StaticDispatcher {
    async fn dispatch_verify_artifact(
        &self,
        _worker_id: voom_core::WorkerId,
        _request: VerifyArtifactRequest,
    ) -> Result<VerifyArtifactResult, crate::artifact::worker::VerifyWorkerError> {
        Ok(VerifyArtifactResult {
            status: VerifyArtifactStatus::Verified,
            provider: "test-dispatcher".to_owned(),
            provider_version: "test".to_owned(),
            observed: ObservedFileFacts {
                size_bytes: u64::try_from(self.bytes.len()).unwrap(),
                content_hash: blake3_checksum(&self.bytes),
                modified_at: None,
                local_file_key: None,
            },
        })
    }
}

// --- simulated storage-owner node -------------------------------------------

pub(crate) fn unique_key(label: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    format!("sim-{label}-{}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

pub(crate) async fn node_authorize(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    intent_id: ArtifactCommitIntentId,
) -> Result<crate::artifact::commit::intent::AuthorizeCommitOutcome, VoomError> {
    cp.remote_authorize_commit_intent(
        crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
            intent_id,
            node_id: node.node_id,
            token: node.token.clone(),
            incarnation_id: node.incarnation_id,
            idempotency_key: unique_key("authorize"),
            request_hash: unique_key("authorize-hash"),
        },
    )
    .await
}

pub(crate) async fn node_report_applying(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    intent_id: ArtifactCommitIntentId,
) -> Result<(), VoomError> {
    cp.remote_report_commit_applying(crate::artifact::commit::intent::RemoteCommitApplyingInput {
        intent_id,
        node_id: node.node_id,
        token: node.token.clone(),
        incarnation_id: node.incarnation_id,
        idempotency_key: unique_key("applying"),
        request_hash: unique_key("applying-hash"),
    })
    .await
    .map(|_| ())
}

pub(crate) async fn node_report_outcome(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    intent_id: ArtifactCommitIntentId,
    evidence: CommitOutcomeEvidence,
) -> Result<(), VoomError> {
    cp.remote_report_commit_outcome(crate::artifact::commit::intent::RemoteCommitOutcomeInput {
        intent_id,
        node_id: node.node_id,
        token: node.token.clone(),
        incarnation_id: node.incarnation_id,
        idempotency_key: unique_key("outcome"),
        request_hash: unique_key("outcome-hash"),
        evidence,
    })
    .await
    .map(|_| ())
}

pub(crate) async fn node_complete(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    intent_id: ArtifactCommitIntentId,
    fence_hex: &str,
) -> Result<crate::artifact::commit::intent::RemoteCommitCompleteOutcome, VoomError> {
    cp.remote_complete_commit_intent(crate::artifact::commit::intent::RemoteCommitCompleteInput {
        intent_id,
        node_id: node.node_id,
        token: node.token.clone(),
        incarnation_id: node.incarnation_id,
        idempotency_key: unique_key("complete"),
        request_hash: unique_key("complete-hash"),
        fence_hex: fence_hex.to_owned(),
    })
    .await
}

/// Flip the seeded root-owner node into the simulated remote node and return
/// its principal. Every test that drives a commit to convergence needs this.
pub(crate) async fn simulated_node(cp: &ControlPlane) -> SimulatedOwnerNode {
    let node = SimulatedOwnerNode::new().unwrap();
    node.install(cp.pool_for_test()).await.unwrap();
    node
}

/// Wait for the newest pending intent of an artifact handle (the driver half
/// of a spawned `commit_artifact` prepares it asynchronously).
pub(crate) async fn wait_pending_intent_id(
    cp: &ControlPlane,
    artifact_handle_id: ArtifactHandleId,
) -> ArtifactCommitIntentId {
    for _ in 0..200 {
        let pending: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM artifact_commit_intents \
             WHERE artifact_handle_id = ? AND state = 'pending' ORDER BY id DESC LIMIT 1",
        )
        .bind(i64::try_from(artifact_handle_id.0).unwrap())
        .fetch_optional(cp.pool_for_test())
        .await
        .unwrap();
        if let Some(id) = pending {
            return ArtifactCommitIntentId(u64::try_from(id).unwrap());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no pending commit intent appeared for handle {artifact_handle_id}");
}

/// Spawn `commit_artifact` concurrently with a simulated-node driver so the
/// bounded convergence wait sees the fenced intent reach a terminal state.
pub(crate) async fn commit_with_node(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    input: CommitArtifactInput,
) -> Result<CommitArtifactReport, CommitArtifactCommandError> {
    let driver_cp = cp.clone();
    let driver_node = node.clone();
    let driver_handle = input.artifact_handle_id;
    let driver = tokio::spawn(async move {
        drive_pending_commit_local(&driver_cp, &driver_node, driver_handle).await
    });
    let outcome = cp.commit_artifact(input).await;
    driver.await.unwrap().unwrap();
    outcome
}

/// Drive the pending intent for a handle through authorize -> applying ->
/// no-replace promotion -> applied evidence -> fenced completion (the same
/// steps a real storage-owner node performs).
pub(crate) async fn drive_pending_commit_local(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    artifact_handle_id: ArtifactHandleId,
) -> Result<(), VoomError> {
    let intent_id = wait_pending_intent_id(cp, artifact_handle_id).await;
    let outcome = node_authorize(cp, node, intent_id).await?;
    node_report_applying(cp, node, intent_id).await?;
    let staging_path = rooted_path(
        cp,
        outcome.staging_storage_root_id.0,
        &outcome.staging_provider_relative_locator,
    )
    .await;
    let target_path = rooted_path(
        cp,
        outcome.target_storage_root_id.0,
        &outcome.target_provider_relative_locator,
    )
    .await;
    let staged_bytes = std::fs::read(&staging_path).unwrap();
    let staged_facts = voom_test_support::commit_node::observed_facts(&staged_bytes);
    let expected = crate::artifact::commit::intent::AuthorizeCommitOutcome {
        expected_size_bytes: outcome.expected_size_bytes,
        expected_content_hash: outcome.expected_content_hash.clone(),
        ..outcome.clone()
    };
    let matches_expected = staged_facts.size_bytes == expected.expected_size_bytes
        && staged_facts.content_hash == expected.expected_content_hash;
    let evidence = if !matches_expected {
        CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
            reason: "staged bytes do not match the pinned expected facts".to_owned(),
            observed: Some(staged_facts),
        })
    } else if target_path.exists() {
        let existing = std::fs::read(&target_path).unwrap();
        let existing_facts = voom_test_support::commit_node::observed_facts(&existing);
        if existing_facts == staged_facts {
            CommitOutcomeEvidence::Applied(AppliedEvidence {
                observed: existing_facts,
            })
        } else {
            CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
                reason: "target already exists with different bytes".to_owned(),
                observed: Some(existing_facts),
            })
        }
    } else {
        std::fs::write(&target_path, &staged_bytes).unwrap();
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: staged_facts,
        })
    };
    let is_mismatch = matches!(evidence, CommitOutcomeEvidence::Mismatched(_));
    node_report_outcome(cp, node, intent_id, evidence).await?;
    if is_mismatch {
        return Ok(());
    }
    node_complete(cp, node, intent_id, &outcome.fence_hex).await?;
    Ok(())
}

pub(crate) async fn rooted_path(
    cp: &ControlPlane,
    storage_root_id: u64,
    relative_locator: &str,
) -> PathBuf {
    let locator: String =
        sqlx::query_scalar("SELECT provider_locator FROM library_roots WHERE id = ?")
            .bind(i64::try_from(storage_root_id).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    PathBuf::from(locator).join(relative_locator)
}

pub(crate) async fn intent_state(cp: &ControlPlane, intent_id: ArtifactCommitIntentId) -> String {
    sqlx::query_scalar("SELECT state FROM artifact_commit_intents WHERE id = ?")
        .bind(i64::try_from(intent_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

pub(crate) async fn intent_receipt_kind(
    cp: &ControlPlane,
    intent_id: ArtifactCommitIntentId,
) -> String {
    let receipt: String =
        sqlx::query_scalar("SELECT receipt FROM artifact_commit_intents WHERE id = ?")
            .bind(i64::try_from(intent_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let value: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    value["kind"].as_str().unwrap().to_owned()
}

pub(crate) async fn record_state(cp: &ControlPlane, record_id: ArtifactCommitRecordId) -> String {
    sqlx::query_scalar("SELECT state FROM artifact_commit_records WHERE id = ?")
        .bind(i64::try_from(record_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

pub(crate) async fn latest_record_id(
    cp: &ControlPlane,
    artifact_handle_id: ArtifactHandleId,
) -> ArtifactCommitRecordId {
    cp.artifacts()
        .list_commit_records(artifact_handle_id)
        .await
        .unwrap()
        .last()
        .map(|record| record.id)
        .unwrap()
}

/// Insert a second, separately authenticated remote node for wrong-node
/// drift tests.
pub(crate) async fn install_second_remote_node(cp: &ControlPlane) -> SimulatedOwnerNode {
    let node = SimulatedOwnerNode::new().unwrap();
    let pool = cp.pool_for_test();
    let wrong_id = NodeId(9_000_042);
    sqlx::query(
        "INSERT INTO nodes (id, name, kind, status, registered_at, last_seen_at, \
         heartbeat_ttl_seconds, auth_token_hash, auth_token_hint, metadata, epoch) \
         VALUES (?, 'wrong-node', 'remote', 'active', \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 60, ?, 'wrong', '{}', 0)",
    )
    .bind(i64::try_from(wrong_id.0).unwrap())
    .bind(crate::workers::hash_node_token(node.token.expose_secret()))
    .execute(pool)
    .await
    .unwrap();
    let incarnation = node.incarnation_id.to_string();
    sqlx::query(
        "INSERT INTO node_incarnations \
         (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES (?, ?, 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .bind(&incarnation)
    .bind(i64::try_from(wrong_id.0).unwrap())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET active_incarnation_id = ? WHERE id = ?")
        .bind(&incarnation)
        .bind(i64::try_from(wrong_id.0).unwrap())
        .execute(pool)
        .await
        .unwrap();
    SimulatedOwnerNode {
        node_id: wrong_id,
        token: node.token,
        incarnation_id: node.incarnation_id,
    }
}

/// Drive one prepared generation through authorize + applying only, leaving
/// it receipt-bearing but never promoted.
pub(crate) async fn drive_authorize_and_applying(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    intent_id: ArtifactCommitIntentId,
) {
    node_authorize(cp, node, intent_id).await.unwrap();
    node_report_applying(cp, node, intent_id).await.unwrap();
}

/// Drive one prepared generation to "applied but not completed": the node
/// promoted matching bytes and reported them, then the generation is left for
/// recovery to finalize.
pub(crate) async fn drive_to_applied_not_completed(
    cp: &ControlPlane,
    node: &SimulatedOwnerNode,
    intent_id: ArtifactCommitIntentId,
    target_path: &Path,
    staged_path: &Path,
) {
    drive_authorize_and_applying(cp, node, intent_id).await;
    std::fs::copy(staged_path, target_path).unwrap();
    let bytes = std::fs::read(staged_path).unwrap();
    node_report_outcome(
        cp,
        node,
        intent_id,
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: voom_test_support::commit_node::observed_facts(&bytes),
        }),
    )
    .await
    .unwrap();
}

struct FailAfterPrepare;

impl CommitArtifactHooks for FailAfterPrepare {
    fn after_prepare(&self, _context: CommitArtifactPreparedContext<'_>) -> Result<(), VoomError> {
        Err(VoomError::CommitFailure(
            "injected failure after durable prepare".to_owned(),
        ))
    }
}

#[tokio::test]
async fn abort_commit_missing_staging_and_orphaned_group_are_database_errors() {
    for orphan_group in [false, true] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        let location_id = prepared.finalize.staging_file_location.unwrap().0;
        let mut connection = cp.pool_for_test().acquire().await.unwrap();
        connection.close_on_drop();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *connection)
            .await
            .unwrap();
        if orphan_group {
            sqlx::query("INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index, bundle_role, target_path, artifact_handle_id, artifact_location_id, verification_id, commit_record_id) VALUES (999, 0, 'stream', 0, 'external_audio', '/orphan-output', ?, ?, ?, ?)")
                .bind(i64::try_from(staged.artifact_handle_id.0).unwrap())
                .bind(i64::try_from(staged.artifact_location_id.0).unwrap())
                .bind(i64::try_from(prepared.record.verification_id.0).unwrap())
                .bind(i64::try_from(prepared.record.id.0).unwrap())
                .execute(&mut *connection).await.unwrap();
        } else {
            sqlx::query("DELETE FROM file_locations WHERE id = ?")
                .bind(i64::try_from(location_id.0).unwrap())
                .execute(&mut *connection)
                .await
                .unwrap();
        }
        connection.close().await.unwrap();
        let error = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
        assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
        assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
    }
}

#[tokio::test]
async fn abort_commit_serializes_against_node_applying() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    node_authorize(&cp, &node, prepared.intent_id)
        .await
        .unwrap();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
    let abort_cp = cp.clone();
    let abort_barrier = barrier.clone();
    let abort = tokio::spawn(async move {
        abort_barrier.wait().await;
        abort_cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
    });
    let applying_cp = cp.clone();
    let applying_barrier = barrier.clone();
    let applying = tokio::spawn(async move {
        applying_barrier.wait().await;
        node_report_applying(&applying_cp, &node, prepared.intent_id).await
    });
    barrier.wait().await;
    match (abort.await.unwrap(), applying.await.unwrap()) {
        (Ok(report), Err(error)) => {
            assert_eq!(report.state, ArtifactCommitState::Failed);
            assert_eq!(error.error_code(), ErrorCode::Conflict);
            assert_eq!(intent_state(&cp, prepared.intent_id).await, "aborted");
        }
        (Err(error), Ok(())) => {
            assert_eq!(error.error_code(), ErrorCode::Conflict);
            assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
            assert!(
                !file_location_retired(&cp, prepared.finalize.staging_file_location.unwrap().0)
                    .await
            );
        }
        outcomes => panic!("exactly one of abandonment and applying may win: {outcomes:?}"),
    }
}

#[tokio::test]
async fn abort_commit_rejects_a_retired_predecessor_substituted_for_live_staging() {
    let (cp, _db, dir) = fixture().await;
    let clock = std::sync::Arc::new(voom_core::clock_test_support::ManualClock::new(
        cp.clock().now(),
    ));
    let cp = ControlPlane::open_with_pool_and_rng(
        cp.pool.clone(),
        clock,
        std::sync::Arc::new(std::sync::Mutex::new(FrozenRng::new(u32::MAX))),
    )
    .await
    .unwrap();
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let predecessor = prepare_for_abort(&cp, &staged, dir.path()).await;
    let retired_id = predecessor.finalize.staging_file_location.unwrap().0;
    let successor = cp.recover_commit(staged.artifact_handle_id).await.unwrap();
    let mut tx =
        voom_store::tx::begin_read_only(&StorePool::wrap(cp.pool_for_test()), "successor fixture")
            .await
            .unwrap();
    let intent = cp
        .artifact_commit_intents()
        .get_by_commit_record_in_tx(&mut tx, successor.commit_record_id)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE artifact_commit_intents SET staging_location_id = ? WHERE id = ?")
        .bind(i64::try_from(retired_id.0).unwrap())
        .bind(i64::try_from(intent.id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let error = cp
        .abort_commit(staged.artifact_handle_id, intent.id)
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
    assert!(error.to_string().contains("live replacement"));
    assert_eq!(
        record_state(&cp, successor.commit_record_id).await,
        "pending"
    );
    assert_eq!(intent_state(&cp, intent.id).await, "pending");
    assert!(!file_location_retired(&cp, intent.staging_location_id).await);
}

#[tokio::test]
async fn abort_commit_preserves_extraction_members_with_missing_commit_binding() {
    for clear_commit in [true, false] {
        let (cp, _db, dir) = fixture().await;
        let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
        let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
        bind_extraction_member(&cp, &staged, &prepared, !clear_commit).await;
        assert!(
            sqlx::query("PRAGMA foreign_key_check")
                .fetch_all(cp.pool_for_test())
                .await
                .unwrap()
                .is_empty()
        );
        let error = cp
            .abort_commit(staged.artifact_handle_id, prepared.intent_id)
            .await
            .unwrap_err();
        assert_eq!(
            error.error_code(),
            if clear_commit {
                ErrorCode::DbUnreachable
            } else {
                ErrorCode::Conflict
            }
        );
        assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
        assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
        assert!(
            !file_location_retired(&cp, prepared.finalize.staging_file_location.unwrap().0).await
        );
        let members: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audio_extract_operation_outputs WHERE operation_id = 900",
        )
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(members, 2);
    }
}

#[tokio::test]
async fn abort_commit_preserves_applying_fence_when_its_receipt_was_lost() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    node_authorize(&cp, &node, prepared.intent_id)
        .await
        .unwrap();
    node_report_applying(&cp, &node, prepared.intent_id)
        .await
        .unwrap();
    // The acknowledgement already permits byte mutation. Losing one column
    // cannot turn that acknowledged operation into proof of not-started.
    sqlx::query("UPDATE artifact_commit_intents SET receipt = NULL WHERE id = ?")
        .bind(i64::try_from(prepared.intent_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let error = cp
        .abort_commit(staged.artifact_handle_id, prepared.intent_id)
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
    let current = cp
        .artifact_commit_intents()
        .require_intent(prepared.intent_id)
        .await
        .unwrap();
    assert_eq!(current.intent_epoch, 2);
    assert!(current.commit_fence.is_some());
    assert_eq!(intent_state(&cp, prepared.intent_id).await, "authorized");
    assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
    assert!(!file_location_retired(&cp, prepared.finalize.staging_file_location.unwrap().0).await);
}

/// Make `prepared` an extraction-operation member with one sibling output.
async fn bind_extraction_member(
    cp: &ControlPlane,
    staged: &VerifiedStage,
    prepared: &PreparedCommit,
    bound: bool,
) {
    sqlx::raw_sql("INSERT INTO media_works (id, kind, display_title, created_at) VALUES (900, 'movie', 'Group', '1970-01-01T00:00:00Z');
        INSERT INTO media_variants (id, media_work_id, label, created_at) VALUES (900, 900, 'main', '1970-01-01T00:00:00Z');
        INSERT INTO asset_bundles (id, media_variant_id, display_name, created_at) VALUES (900, 900, 'Group', '1970-01-01T00:00:00Z');")
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES (900, ?, '1970-01-01T00:00:00Z', '{}')")
        .bind(i64::try_from(staged.source_file_version_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO audio_extract_operations (id, operation_key, source_file_version_id, source_bundle_id, source_media_snapshot_id, state, created_at) VALUES (900, 'abort-group', ?, 900, 900, 'prepared', '1970-01-01T00:00:00Z')")
        .bind(i64::try_from(staged.source_file_version_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index, bundle_role, target_path, artifact_handle_id, artifact_location_id, verification_id, commit_record_id) VALUES (900, 0, 'audio-0', 0, 'external_audio', ?, ?, ?, ?, ?)")
        .bind(&prepared.record.target_path)
        .bind(i64::try_from(staged.artifact_handle_id.0).unwrap())
        .bind(i64::try_from(staged.artifact_location_id.0).unwrap())
        .bind(i64::try_from(prepared.record.verification_id.0).unwrap())
        .bind(bound.then(|| i64::try_from(prepared.record.id.0).unwrap()))
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index, bundle_role, target_path) VALUES (900, 1, 'audio-1', 1, 'external_audio', '/group-sibling')")
        .execute(cp.pool_for_test()).await.unwrap();
}

/// Bind a staged synthesis producer, its companion and its terminal generation-0
/// attempt to the prepared commit's verification and handle.
async fn bind_synthesis_producer(
    cp: &ControlPlane,
    staged: &VerifiedStage,
    prepared: &PreparedCommit,
) {
    sqlx::raw_sql("INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) VALUES (901, 'synth', 'synthetic', 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO jobs (id, kind, state, priority, created_at, updated_at) VALUES (901, 'synth', 'open', 0, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO tickets (id, job_id, kind, state, priority, payload, attempt, max_attempts, next_eligible_at, created_at, state_changed_at) VALUES (901, 901, 'synth', 'leased', 0, '{}', 1, 3, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, ttl_seconds) VALUES (901, 901, 901, 'held', '1970-01-01T00:00:00Z', '9999-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 3600);")
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES (901, ?, '1970-01-01T00:00:00Z', '{}')")
        .bind(i64::try_from(staged.source_file_version_id.0).unwrap())
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO audio_synthesis_operations (id, operation_key, planned_operation_id, source_file_version_id, source_media_snapshot_id, target_codec, target_channels, container, target_path, state, dispatch_generation, claim_lease_id, claim_token, claim_expires_at, staging_path, expected_size_bytes, expected_checksum, worker_result, artifact_handle_id, artifact_location_id, verification_id, probe_worker_id, probe_payload, created_at) VALUES (901, 'abandoned-synthesis', 'node', ?, 901, 'aac', 2, 'mkv', '/abandoned-synthesis.mkv', 'staged', 0, 901, 'claim', '9999-01-01T00:00:00Z', '/g0/out.mkv', 1, 'hash', '{}', ?, ?, ?, 901, '{}', '1970-01-01T00:00:00Z')")
        .bind(i64::try_from(staged.source_file_version_id.0).unwrap())
        .bind(i64::try_from(staged.artifact_handle_id.0).unwrap())
        .bind(i64::try_from(staged.artifact_location_id.0).unwrap())
        .bind(i64::try_from(prepared.record.verification_id.0).unwrap())
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::raw_sql("INSERT INTO audio_synthesis_companions (operation_id, ordinal, companion_id, source_snapshot_stream_id, source_provider_stream_index, result_snapshot_stream_id, result_provider_stream_index, codec, channels, disposition_default, disposition_forced, disposition_commentary, result_facts) VALUES (901, 0, 'companion', 'a-1', 1, 'companion', 2, 'aac', 2, 1, 0, 0, '{}');
        INSERT INTO audio_synthesis_dispatch_attempts (operation_id, generation, dispatch_lease_id, worker_id, worker_epoch, idempotency_key, attempt_directory, staging_path, status, evidence_kind, evidence_at, created_at) VALUES (901, 0, 901, 901, 0, 'abandoned-synthesis-0', '/g0', '/g0/out.mkv', 'terminal', 'terminal_response', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');")
        .execute(cp.pool_for_test()).await.unwrap();
}

/// (state, generation, any bound producer column still set, any companion result set)
async fn synthesis_producer(cp: &ControlPlane) -> (String, i64, bool, bool) {
    let (state, generation, bound): (String, i64, bool) = sqlx::query_as(
        "SELECT state, dispatch_generation, COALESCE(claim_token, claim_lease_id, \
         claim_expires_at, staging_path, expected_size_bytes, expected_checksum, worker_result, \
         artifact_handle_id, artifact_location_id, verification_id, probe_worker_id, \
         probe_payload) IS NOT NULL FROM audio_synthesis_operations WHERE id = 901",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    let results: bool = sqlx::query_scalar(
        "SELECT COALESCE(result_provider_stream_index, codec, channels, language, title, \
         disposition_default, disposition_forced, disposition_commentary, result_facts) \
         IS NOT NULL FROM audio_synthesis_companions WHERE operation_id = 901",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    (state, generation, bound, results)
}

#[tokio::test]
async fn abort_commit_returns_the_staged_synthesis_producer_to_a_fresh_generation() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_synthesis_producer(&cp, &staged, &prepared).await;

    let report = cp
        .abort_commit(staged.artifact_handle_id, prepared.intent_id)
        .await
        .unwrap();

    assert_eq!(report.state, ArtifactCommitState::Failed);
    // A retry of the same key must find a fresh, unclaimed generation with no
    // write-once result left from the abandoned one.
    assert_eq!(
        synthesis_producer(&cp).await,
        ("planned".to_owned(), 1, false, false)
    );
    let attempt: String = sqlx::query_scalar(
        "SELECT status FROM audio_synthesis_dispatch_attempts \
         WHERE operation_id = 901 AND generation = 0",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(
        attempt, "terminal",
        "the abandoned generation stays as history"
    );
}

#[tokio::test]
async fn abort_commit_rolls_back_with_a_contradictory_synthesis_producer() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_synthesis_producer(&cp, &staged, &prepared).await;
    // A staged producer whose encoder never reported terminal cannot belong to
    // a commit that is safe to abandon.
    sqlx::raw_sql(
        "UPDATE audio_synthesis_dispatch_attempts \
         SET status = 'active', evidence_kind = NULL, evidence_at = NULL",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let error = cp
        .abort_commit(staged.artifact_handle_id, prepared.intent_id)
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{error}");
    assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
    assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
    assert_eq!(
        synthesis_producer(&cp).await,
        ("staged".to_owned(), 0, true, true)
    );
}

#[tokio::test]
async fn abort_commit_keeps_an_ambiguous_synthesis_producer_staged() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    node_authorize(&cp, &node, prepared.intent_id)
        .await
        .unwrap();
    node_report_applying(&cp, &node, prepared.intent_id)
        .await
        .unwrap();
    // Bound after the fence: the owner-evidence guard would refuse a local
    // verification that carries a synthesis producer.
    bind_synthesis_producer(&cp, &staged, &prepared).await;

    let error = cp
        .abort_commit(staged.artifact_handle_id, prepared.intent_id)
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Conflict, "{error}");
    assert_eq!(
        synthesis_producer(&cp).await,
        ("staged".to_owned(), 0, true, true)
    );
}

#[tokio::test]
async fn drift_settlement_returns_the_staged_synthesis_producer_to_a_fresh_generation() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_synthesis_producer(&cp, &staged, &prepared).await;
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(cp.pool_for_test()),
        "test: drift synthesis",
    )
    .await
    .unwrap();
    let intent = cp
        .artifact_commit_intents()
        .require_intent_in_tx(&mut tx, prepared.intent_id)
        .await
        .unwrap();
    let scope = super::recovery::read_receiptless_scope_in_tx(&cp, &mut tx, &intent)
        .await
        .unwrap();
    // The drift entry validates genuine owner evidence first, which a local
    // verification cannot carry; it reaches the producer only through this
    // shared settlement, the same call operator abort makes.
    super::recovery::settle_receiptless_in_tx(
        &cp,
        &mut tx,
        &intent,
        &scope,
        ArtifactCommitFailure {
            failure_class: FailureClass::CommitFailure,
            error_code: ErrorCode::CommitFailure,
            message: "authorization refused".to_owned(),
            finished_at: cp.clock().now(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(intent_state(&cp, prepared.intent_id).await, "aborted");
    assert_eq!(
        synthesis_producer(&cp).await,
        ("planned".to_owned(), 1, false, false)
    );
}

struct StrandedGroup {
    staged: Vec<VerifiedStage>,
    prepared: Vec<PreparedCommit>,
}

/// Two prepared members of one source version. Node evidence is driven before
/// [`bind_group`] because authorization demands owner evidence of a bound member.
async fn stranded_group(cp: &ControlPlane, dir: &Path) -> StrandedGroup {
    let first = stage_and_verify_bytes(cp, dir, b"member zero").await;
    let staging = unique_path(dir, "member1.bin");
    std::fs::write(&staging, b"member zero").unwrap();
    let seeded = voom_test_support::staging_seed::seed_staged_artifact(
        cp.pool_for_test(),
        first.source_file_version_id,
        &staging,
    )
    .await
    .unwrap();
    verify_artifact_with_dispatcher(
        cp,
        VerifyArtifactInput {
            artifact_handle_id: seeded.artifact_handle_id,
            staging_root: dir.to_owned(),
        },
        &StaticDispatcher::success(b"member zero".to_vec()),
        &NoVerifyArtifactHooks,
    )
    .await
    .unwrap();
    let second = VerifiedStage {
        artifact_handle_id: seeded.artifact_handle_id,
        artifact_location_id: seeded.artifact_location_id,
        source_file_version_id: seeded.source_file_version_id,
        staging_path: seeded.staging_path,
    };
    let mut prepared: Vec<PreparedCommit> = Vec::new();
    for (ordinal, staged) in [&first, &second].into_iter().enumerate() {
        // Standalone prepare needs a unique live source location, and member 0's
        // staging pin is a second one; hide it only while member 1 prepares.
        let hidden = prepared.first().map(|member| {
            i64::try_from(member.finalize.staging_file_location.unwrap().0.0).unwrap()
        });
        if let Some(pin) = hidden {
            sqlx::query(
                "UPDATE file_locations SET retired_at = '1970-01-01T00:00:00Z' WHERE id = ?",
            )
            .bind(pin)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
        prepared.push(
            super::prepare::prepare_commit(
                cp,
                CommitArtifactInput {
                    artifact_handle_id: staged.artifact_handle_id,
                    target_path: dir.join(format!("member-{ordinal}.bin")),
                    placement_intent: CommitPlacementIntent::Retained,
                },
            )
            .await
            .unwrap(),
        );
        if let Some(pin) = hidden {
            sqlx::query("UPDATE file_locations SET retired_at = NULL WHERE id = ?")
                .bind(pin)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        }
    }
    StrandedGroup {
        staged: vec![first, second],
        prepared,
    }
}

/// Bind the members to extraction operation 900 in `state` at generation 2 under
/// a live claim on lease 902.
async fn bind_group(cp: &ControlPlane, group: &StrandedGroup, state: &str) {
    let source = i64::try_from(group.staged[0].source_file_version_id.0).unwrap();
    sqlx::raw_sql("INSERT INTO media_works (id, kind, display_title, created_at) VALUES (900, 'movie', 'Group', '1970-01-01T00:00:00Z');
        INSERT INTO media_variants (id, media_work_id, label, created_at) VALUES (900, 900, 'main', '1970-01-01T00:00:00Z');
        INSERT INTO asset_bundles (id, media_variant_id, display_name, created_at) VALUES (900, 900, 'Group', '1970-01-01T00:00:00Z');
        INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) VALUES (902, 'extract', 'synthetic', 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO jobs (id, kind, state, priority, created_at, updated_at) VALUES (902, 'extract', 'open', 0, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO tickets (id, job_id, kind, state, priority, payload, attempt, max_attempts, next_eligible_at, created_at, state_changed_at) VALUES (902, 902, 'extract', 'leased', 0, '{}', 1, 3, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, ttl_seconds) VALUES (902, 902, 902, 'held', '1970-01-01T00:00:00Z', '9999-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 3600);")
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES (900, ?, '1970-01-01T00:00:00Z', '{}')")
        .bind(source).execute(cp.pool_for_test()).await.unwrap();
    let recovery = (state == "recovery_required").then_some("commit_failure");
    sqlx::query("INSERT INTO audio_extract_operations (id, operation_key, source_file_version_id, source_bundle_id, source_media_snapshot_id, state, dispatch_generation, claim_lease_id, claim_token, claim_expires_at, recovery_failure_class, recovery_error_code, recovery_message, created_at) VALUES (900, 'abandon-group', ?, 900, 900, ?, 2, 902, 'group-claim', '9999-01-01T00:00:00Z', ?, ?, ?, '1970-01-01T00:00:00Z')")
        .bind(source).bind(state).bind(recovery).bind(recovery).bind(recovery)
        .execute(cp.pool_for_test()).await.unwrap();
    for (ordinal, (staged, member)) in group.staged.iter().zip(&group.prepared).enumerate() {
        sqlx::query("INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index, bundle_role, target_path, artifact_handle_id, artifact_location_id, verification_id, commit_record_id) VALUES (900, ?, 'audio-' || ?, ?, 'external_audio', ?, ?, ?, ?, ?)")
            .bind(i64::try_from(ordinal).unwrap())
            .bind(i64::try_from(ordinal).unwrap())
            .bind(i64::try_from(ordinal).unwrap())
            .bind(&member.record.target_path)
            .bind(i64::try_from(staged.artifact_handle_id.0).unwrap())
            .bind(i64::try_from(staged.artifact_location_id.0).unwrap())
            .bind(i64::try_from(member.record.verification_id.0).unwrap())
            .bind(i64::try_from(member.record.id.0).unwrap())
            .execute(cp.pool_for_test()).await.unwrap();
    }
}

/// (state, claim lease) of extraction operation 900.
async fn operation_state(cp: &ControlPlane) -> (String, Option<i64>) {
    sqlx::query_as("SELECT state, claim_lease_id FROM audio_extract_operations WHERE id = 900")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

/// (intent state, record state, pin retired) for every member, in ordinal order.
async fn member_states(cp: &ControlPlane, group: &StrandedGroup) -> Vec<(String, String, bool)> {
    let mut states = Vec::new();
    for member in &group.prepared {
        states.push((
            intent_state(cp, member.intent_id).await,
            record_state(cp, member.record.id).await,
            file_location_retired(cp, member.finalize.staging_file_location.unwrap().0).await,
        ));
    }
    states
}

async fn set_receipt(cp: &ControlPlane, intent: ArtifactCommitIntentId, column: &str, json: &str) {
    sqlx::query(&format!(
        "UPDATE artifact_commit_intents SET {column} = ?, intent_epoch = intent_epoch + 1 WHERE id = ?"
    ))
    .bind(json)
    .bind(i64::try_from(intent.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

/// Move both authorized members and the operation into receiptless group recovery,
/// as `recover_extraction_group` does for an unresolved member.
async fn mark_group_recovery_required(cp: &ControlPlane, group: &StrandedGroup) {
    let mut tx = voom_store::tx::begin_write_first(
        &StorePool::wrap(cp.pool_for_test()),
        "test: group recovery",
    )
    .await
    .unwrap();
    for member in &group.prepared {
        cp.artifact_commit_intents()
            .mark_recovery_required_in_tx(&mut tx, member.intent_id, OffsetDateTime::UNIX_EPOCH)
            .await
            .unwrap();
        cp.artifacts()
            .mark_commit_recovery_required_in_tx(
                &mut tx,
                member.record.id,
                ArtifactCommitFailure {
                    failure_class: FailureClass::CommitFailure,
                    error_code: ErrorCode::Conflict,
                    message: "unresolved member".to_owned(),
                    finished_at: OffsetDateTime::UNIX_EPOCH,
                },
                "unresolved member".to_owned(),
            )
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn abandon_extraction_group_releases_every_member_and_the_claim() {
    for state in ["prepared", "recovery_required"] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let group = stranded_group(&cp, dir.path()).await;
        let authorized = if state == "prepared" { 1 } else { 2 };
        for member in &group.prepared[..authorized] {
            node_authorize(&cp, &node, member.intent_id).await.unwrap();
        }
        if state == "recovery_required" {
            mark_group_recovery_required(&cp, &group).await;
        }
        bind_group(&cp, &group, state).await;
        // A retired source strands the group: recovery cannot release it.
        sqlx::query("UPDATE file_versions SET retired_at = '2026-11-27T00:00:00Z' WHERE id = ?")
            .bind(i64::try_from(group.staged[0].source_file_version_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(
            cp.recover_commit(group.staged[0].artifact_handle_id)
                .await
                .is_err()
        );

        let report = cp
            .abandon_extraction_group(AudioExtractOperationId(900), 2)
            .await
            .unwrap();

        assert_eq!(
            (report.operation_id, report.dispatch_generation),
            (AudioExtractOperationId(900), 2)
        );
        let records: Vec<_> = report.members.iter().map(|m| m.commit_record_id).collect();
        assert_eq!(
            records,
            vec![group.prepared[0].record.id, group.prepared[1].record.id]
        );
        assert!(
            report
                .members
                .iter()
                .all(|member| member.state == ArtifactCommitState::Failed)
        );
        let terminal = ("aborted".to_owned(), "failed".to_owned(), true);
        assert_eq!(
            member_states(&cp, &group).await,
            vec![terminal.clone(), terminal],
            "{state}"
        );
        assert_eq!(operation_state(&cp).await, ("abandoned".to_owned(), None));
        // The abandoned generation fences the node and leaves nothing to recover.
        assert_eq!(
            node_report_applying(&cp, &node, group.prepared[0].intent_id)
                .await
                .unwrap_err()
                .error_code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            cp.recover_commit(group.staged[1].artifact_handle_id)
                .await
                .unwrap_err()
                .error_code(),
            ErrorCode::Conflict
        );
    }
}

/// #1370: the control plane aborts a member whose authorization it refuses, and leaves its record to
/// the group.
#[tokio::test]
async fn abandon_extraction_group_admits_a_refused_member_but_not_a_completed_one() {
    let absent = r#"supplemental_receipt = '{"kind":"outcome_unknown","reason":"target_absent_no_temp_sibling","reported_at":"1970-01-01T00:00:00Z"}'"#;
    for (state, change, refusal) in [
        ("aborted", "", None),
        (
            "aborted",
            "intent_epoch = 4",
            Some("has epoch 4 instead of 1"),
        ),
        ("aborted", absent, Some("is not abandonable")),
        ("completed", "", Some("is not abandonable")),
        ("completed", absent, Some("is not abandonable")),
    ] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let group = stranded_group(&cp, dir.path()).await;
        let member = group.prepared[1].intent_id;
        node_authorize(&cp, &node, group.prepared[0].intent_id)
            .await
            .unwrap();
        if state == "completed" {
            node_authorize(&cp, &node, member).await.unwrap();
            sqlx::query(
                "UPDATE artifact_commit_intents SET state = 'completed', commit_fence = NULL, \
                 intent_epoch = 2, terminal_at = '1970-01-01T00:00:00Z' WHERE id = ?",
            )
            .bind(i64::try_from(member.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        } else {
            // What a refused authorization does to a group member.
            let mut tx = voom_store::tx::begin_write_first(
                &StorePool::wrap(cp.pool_for_test()),
                "test: refused member",
            )
            .await
            .unwrap();
            cp.artifact_commit_intents()
                .mark_aborted_in_tx(&mut tx, member, OffsetDateTime::UNIX_EPOCH)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        if !change.is_empty() {
            sqlx::query(&format!(
                "UPDATE artifact_commit_intents SET {change} WHERE id = {member}"
            ))
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
        bind_group(&cp, &group, "prepared").await;

        let result = cp
            .abandon_extraction_group(AudioExtractOperationId(900), 2)
            .await;

        let error = result.as_ref().err().map(ToString::to_string);
        assert_eq!(
            error.is_some(),
            refusal.is_some(),
            "{state} {change}: {error:?}"
        );
        if let (Some(error), Some(refusal)) = (error, refusal) {
            assert!(error.contains(refusal), "{state} {change}: {error}");
        }
        let terminal = ("aborted".to_owned(), "failed".to_owned(), true);
        assert_eq!(
            member_states(&cp, &group).await == [terminal.clone(), terminal],
            result.is_ok(),
            "{state} {change}"
        );
    }
}

/// A node that stopped mid-promotion leaves member 1 with an `applying` receipt; the
/// owner's re-observation then finds neither member's target nor a temp sibling, which
/// is positive evidence that no target bytes exist (ADR 0151).
#[tokio::test]
async fn abandon_extraction_group_admits_target_absent_member() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let group = stranded_group(&cp, dir.path()).await;
    for member in &group.prepared {
        node_authorize(&cp, &node, member.intent_id).await.unwrap();
    }
    node_report_applying(&cp, &node, group.prepared[1].intent_id)
        .await
        .unwrap();
    mark_group_recovery_required(&cp, &group).await;
    let target_absent = || {
        CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
            reason: RESOLVED_NOT_APPLIED_REASON.to_owned(),
        })
    };
    for member in &group.prepared {
        node_report_outcome(&cp, &node, member.intent_id, target_absent())
            .await
            .unwrap();
    }
    bind_group(&cp, &group, "recovery_required").await;

    let report = cp
        .abandon_extraction_group(AudioExtractOperationId(900), 2)
        .await
        .unwrap();

    assert!(
        report
            .members
            .iter()
            .all(|member| member.state == ArtifactCommitState::Failed)
    );
    // Only the second member had started. A root that is not mounted looks like an absent target.
    let may_exist: Vec<bool> = report.members.iter().map(|m| m.target_may_exist).collect();
    assert_eq!(may_exist, [false, true]);
    let terminal = ("aborted".to_owned(), "failed".to_owned(), true);
    assert_eq!(
        member_states(&cp, &group).await,
        vec![terminal.clone(), terminal]
    );
    assert_eq!(operation_state(&cp).await, ("abandoned".to_owned(), None));
    let reserved: Vec<i64> = sqlx::query_scalar(
        "SELECT target_reserved FROM audio_extract_operation_outputs \
         WHERE operation_id = 900 ORDER BY ordinal",
    )
    .fetch_all(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(
        reserved,
        vec![0, 0],
        "released targets admit a re-plan (ADR 0150)"
    );
    // A late re-observation reaches an aborted intent and is refused.
    let late = node_report_outcome(&cp, &node, group.prepared[1].intent_id, target_absent())
        .await
        .unwrap_err();
    assert_eq!(late.error_code(), ErrorCode::Conflict);
}

/// The group refusals that send the operator to `abandon-extraction-group` name the
/// exact `--operation-id` and `--dispatch-generation` to pass. The full recovery path
/// needs a complete owner-verification fixture that no control-plane test builds, so
/// this pins the shared message builder both refusals call.
#[test]
fn extraction_group_refusal_names_operation_and_generation() {
    use voom_store::repo::media::audio_extract_operations::{
        AudioExtractOperation, AudioExtractOperationState,
    };
    let operation = AudioExtractOperation {
        id: AudioExtractOperationId(900),
        operation_key: "key".to_owned(),
        operation_id: None,
        source_file_version_id: voom_core::FileVersionId(1),
        source_bundle_id: voom_core::BundleId(1),
        source_media_snapshot_id: voom_core::MediaSnapshotId(1),
        state: AudioExtractOperationState::Prepared,
        dispatch_generation: 2,
        worker_result: None,
    };
    let error = recovery::extraction_group_conflict(
        "extraction recovery has an unresolved member; no outputs published",
        &operation,
    );
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert_eq!(
        error.to_string(),
        "conflict: extraction recovery has an unresolved member; no outputs published \
         (operation 900, generation 2)"
    );
}

#[tokio::test]
async fn abandon_extraction_group_refuses_stale_generation_repeat_and_unknown_group() {
    let (cp, _db, dir) = fixture().await;
    let group = stranded_group(&cp, dir.path()).await;
    bind_group(&cp, &group, "prepared").await;
    let open = ("pending".to_owned(), "pending".to_owned(), false);
    for (operation, generation, code) in [
        (900, 1, ErrorCode::Conflict),
        (900, 3, ErrorCode::Conflict),
        (901, 2, ErrorCode::NotFound),
        (u64::MAX, 2, ErrorCode::NotFound),
    ] {
        let error = cp
            .abandon_extraction_group(AudioExtractOperationId(operation), generation)
            .await
            .unwrap_err();
        assert_eq!(
            error.error_code(),
            code,
            "{operation}@{generation}: {error}"
        );
        assert_eq!(
            member_states(&cp, &group).await,
            vec![open.clone(), open.clone()]
        );
        assert_eq!(
            operation_state(&cp).await,
            ("prepared".to_owned(), Some(902))
        );
    }
    cp.abandon_extraction_group(AudioExtractOperationId(900), 2)
        .await
        .unwrap();
    let repeated = cp
        .abandon_extraction_group(AudioExtractOperationId(900), 2)
        .await
        .unwrap_err();
    assert_eq!(repeated.error_code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn abandon_extraction_group_refuses_receipt_bearing_or_drifted_member() {
    let reobserved = [
        "supplemental_applied",
        "supplemental_mismatched",
        "temp_sibling",
    ];
    for receipt in [
        "applying",
        "applied",
        "staging_drift",
        "supplemental_applied",
        "supplemental_mismatched",
        "temp_sibling",
    ] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let group = stranded_group(&cp, dir.path()).await;
        let member = group.prepared[1].intent_id;
        node_authorize(&cp, &node, member).await.unwrap();
        match receipt {
            // A journaled `applying` with no re-observation may still have touched bytes.
            "applying" => node_report_applying(&cp, &node, member).await.unwrap(),
            "applied" => set_receipt(&cp, member, "receipt",
                r#"{"kind":"applied","observed":{"size_bytes":10,"content_hash":"hash"},"reported_at":"1970-01-01T00:00:00Z"}"#).await,
            "staging_drift" => {
                sqlx::query("UPDATE file_locations SET epoch = epoch + 1 WHERE id = ?")
                    .bind(i64::try_from(group.prepared[1].finalize.staging_file_location.unwrap().0.0).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
            }
            _ => {
                // The node stopped after `applying`; recovery marked the intent and the
                // owner's latest re-observation found the target occupied or a temp sibling.
                node_report_applying(&cp, &node, member).await.unwrap();
                let mut tx = voom_store::tx::begin_write_first(&StorePool::wrap(cp.pool_for_test()), "test: rr")
                    .await
                    .unwrap();
                cp.artifact_commit_intents()
                    .mark_recovery_required_in_tx(&mut tx, member, OffsetDateTime::UNIX_EPOCH)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                let evidence = match receipt {
                    "supplemental_applied" => CommitOutcomeEvidence::Applied(AppliedEvidence {
                        observed: voom_test_support::commit_node::observed_facts(b"member zero"),
                    }),
                    "supplemental_mismatched" => {
                        CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
                            reason: "target exists with different bytes".to_owned(),
                            observed: None,
                        })
                    }
                    _ => CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
                        reason: format!(
                            "{RESOLVED_NOT_APPLIED_REASON}_variant_target_absent_with_temp_sibling"
                        ),
                    }),
                };
                node_report_outcome(&cp, &node, member, evidence).await.unwrap();
            }
        }
        bind_group(&cp, &group, "prepared").await;
        let Err(error) = cp
            .abandon_extraction_group(AudioExtractOperationId(900), 2)
            .await
        else {
            panic!("{receipt}: a member that may hold target bytes was abandoned");
        };
        assert_eq!(
            error.error_code(),
            ErrorCode::Conflict,
            "{receipt}: {error}"
        );
        // The eligible sibling is not released on its own.
        assert_eq!(
            member_states(&cp, &group).await,
            vec![
                ("pending".to_owned(), "pending".to_owned(), false),
                (
                    if reobserved.contains(&receipt) {
                        "recovery_required"
                    } else {
                        "authorized"
                    }
                    .to_owned(),
                    "pending".to_owned(),
                    false
                ),
            ],
            "{receipt}"
        );
        assert_eq!(
            operation_state(&cp).await,
            ("prepared".to_owned(), Some(902))
        );
    }
}

#[tokio::test]
async fn abandon_extraction_group_reports_contradiction_before_receipt_refusal() {
    for contradiction in ["unadvanced_retirement", "lost_receipt_epoch"] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let group = stranded_group(&cp, dir.path()).await;
        node_authorize(&cp, &node, group.prepared[0].intent_id)
            .await
            .unwrap();
        node_report_applying(&cp, &node, group.prepared[0].intent_id)
            .await
            .unwrap();
        let member = &group.prepared[1];
        if contradiction == "unadvanced_retirement" {
            sqlx::query(
                "UPDATE file_locations SET retired_at = '1970-01-01T00:00:01Z' WHERE id = ?",
            )
            .bind(i64::try_from(member.finalize.staging_file_location.unwrap().0.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        } else {
            node_authorize(&cp, &node, member.intent_id).await.unwrap();
            sqlx::query("UPDATE artifact_commit_intents SET intent_epoch = 2 WHERE id = ?")
                .bind(i64::try_from(member.intent_id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        }
        bind_group(&cp, &group, "prepared").await;
        let error = cp
            .abandon_extraction_group(AudioExtractOperationId(900), 2)
            .await
            .unwrap_err();
        assert_eq!(
            error.error_code(),
            ErrorCode::DbUnreachable,
            "{contradiction}: {error}"
        );
        assert_eq!(
            operation_state(&cp).await,
            ("prepared".to_owned(), Some(902))
        );
    }
}

#[tokio::test]
async fn abandon_extraction_group_rejects_corrupt_membership() {
    for corruption in [
        "unbound_output",
        "no_outputs",
        "foreign_source",
        "lost_receipt_epoch",
    ] {
        let (cp, _db, dir) = fixture().await;
        let node = simulated_node(&cp).await;
        let group = stranded_group(&cp, dir.path()).await;
        let member = &group.prepared[1];
        if corruption == "lost_receipt_epoch" {
            // An acknowledged `applying` journal cannot become proof of not-started.
            node_authorize(&cp, &node, member.intent_id).await.unwrap();
            node_report_applying(&cp, &node, member.intent_id)
                .await
                .unwrap();
            sqlx::query("UPDATE artifact_commit_intents SET receipt = NULL WHERE id = ?")
                .bind(i64::try_from(member.intent_id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        }
        bind_group(&cp, &group, "prepared").await;
        if corruption == "foreign_source" {
            let other = seed_source(&cp, &unique_path(dir.path(), "other.bin"), b"other").await;
            sqlx::query(
                "UPDATE audio_extract_operations SET source_file_version_id = ? WHERE id = 900",
            )
            .bind(i64::try_from(other.file_version_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
        let corrupting_sql = match corruption {
            "no_outputs" => "DELETE FROM audio_extract_operation_outputs WHERE operation_id = 900",
            "unbound_output" => {
                "UPDATE audio_extract_operation_outputs SET commit_record_id = NULL WHERE operation_id = 900 AND ordinal = 1"
            }
            _ => "SELECT 1",
        };
        sqlx::raw_sql(corrupting_sql)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let error = cp
            .abandon_extraction_group(AudioExtractOperationId(900), 2)
            .await
            .unwrap_err();
        assert_eq!(
            error.error_code(),
            ErrorCode::DbUnreachable,
            "{corruption}: {error}"
        );
        assert_eq!(
            intent_state(&cp, group.prepared[0].intent_id).await,
            "pending"
        );
        assert_eq!(
            record_state(&cp, group.prepared[0].record.id).await,
            "pending"
        );
        assert_eq!(
            operation_state(&cp).await,
            ("prepared".to_owned(), Some(902))
        );
    }
}

#[tokio::test]
async fn abandon_extraction_group_rolls_back_when_a_later_member_fails() {
    let (cp, _db, dir) = fixture().await;
    let group = stranded_group(&cp, dir.path()).await;
    bind_group(&cp, &group, "prepared").await;
    sqlx::query(&format!(
        "CREATE TRIGGER fail_second_member BEFORE UPDATE OF state ON artifact_commit_records \
         WHEN OLD.id = {} BEGIN SELECT RAISE(FAIL, 'second member tripwire'); END",
        group.prepared[1].record.id.0
    ))
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let error = cp
        .abandon_extraction_group(AudioExtractOperationId(900), 2)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("second member tripwire"),
        "{error}"
    );
    let open = ("pending".to_owned(), "pending".to_owned(), false);
    assert_eq!(member_states(&cp, &group).await, vec![open.clone(), open]);
    assert_eq!(
        operation_state(&cp).await,
        ("prepared".to_owned(), Some(902))
    );
}
