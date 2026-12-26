use super::*;

fn terminal_hash() -> String {
    format!("blake3:{}", blake3::hash(b"terminal bytes").to_hex())
}

async fn write(path: &Path, bytes: &[u8]) {
    tokio::fs::write(path, bytes).await.unwrap();
}

// --- files_have_equal_contents ---

#[tokio::test]
async fn equal_contents_true_for_identical_files() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(&a, b"terminal-bytes").await;
    write(&b, b"terminal-bytes").await;
    assert!(files_have_equal_contents(&a, &b).await.unwrap());
}

#[tokio::test]
async fn equal_contents_false_for_same_size_different_bytes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(&a, b"aaaa").await;
    write(&b, b"bbbb").await;
    assert!(!files_have_equal_contents(&a, &b).await.unwrap());
}

#[tokio::test]
async fn equal_contents_false_for_different_size() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(&a, b"short").await;
    write(&b, b"longer-content").await;
    assert!(!files_have_equal_contents(&a, &b).await.unwrap());
}

#[tokio::test]
async fn equal_contents_true_for_empty_files() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    write(&a, b"").await;
    write(&b, b"").await;
    assert!(files_have_equal_contents(&a, &b).await.unwrap());
}

#[test]
fn promotion_layout_uses_input_root_for_primary_assets() {
    let relative = promotion_relative_dir(
        Some(Path::new("/library/show/S01")),
        Path::new("/library"),
        Some(Path::new("/library/show/S01")),
        Path::new(""),
        Path::new("/stage/.committed/audio"),
    );

    assert_eq!(relative, Path::new("show/S01"));
}

#[test]
fn promotion_layout_flattens_a_single_sidecar_operation_dir() {
    let relative = promotion_relative_dir(
        Some(Path::new("/stage/.committed/audio/v8")),
        Path::new("/library/show/S01"),
        Some(Path::new("/library/show/S01")),
        Path::new("v8"),
        Path::new("/stage/.committed/audio"),
    );

    assert_eq!(relative, Path::new(""));
}

#[test]
fn promotion_layout_scopes_sidecar_to_branch_source_subtree() {
    let relative = promotion_relative_dir(
        Some(Path::new("/stage/.committed/audio/v8")),
        Path::new("/library"),
        Some(Path::new("/library/show/S01")),
        Path::new("v8"),
        Path::new("/stage/.committed/audio"),
    );

    assert_eq!(relative, Path::new("show/S01"));
}

#[test]
fn promotion_layout_preserves_multiple_sidecar_operation_dirs() {
    let relative = promotion_relative_dir(
        Some(Path::new("/stage/.committed/audio/v8")),
        Path::new("/library/show/S01"),
        Some(Path::new("/library/show/S01")),
        Path::new(""),
        Path::new("/stage/.committed/audio"),
    );

    assert_eq!(relative, Path::new("v8"));
}

// --- copy_into_place ---

#[tokio::test]
async fn copy_publication_retains_source_and_cleans_temp() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("work").join("Movie.hevc.mkv");
    let dest = tmp.path().join("out").join("Movie.hevc.mkv");
    tokio::fs::create_dir_all(current.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::create_dir_all(dest.parent().unwrap())
        .await
        .unwrap();
    write(&current, b"terminal-bytes").await;

    let temp = promotion_temp_path(&dest, FileLocationId(1)).unwrap();
    copy_terminal_artifact(&current, &dest, &temp)
        .await
        .unwrap();

    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"terminal-bytes");
    assert!(
        current.exists(),
        "publication must retain source evidence until commit"
    );
    let leftovers = std::fs::read_dir(dest.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".voom-promote.")
        })
        .count();
    assert_eq!(leftovers, 0);
}

#[tokio::test]
async fn copy_fallback_reclaims_partial_when_destination_appears() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    let temp = promotion_temp_path(&dest, FileLocationId(44)).unwrap();
    write(&current, b"terminal-bytes").await;
    write(&dest, b"terminal-bytes").await;
    write(&temp, b"stale-partial").await;

    let returned = copy_terminal_artifact(&current, &dest, &temp)
        .await
        .unwrap();

    assert_eq!(returned, dest);
    assert!(
        current.exists(),
        "publication must retain source evidence until commit"
    );
    assert!(tokio::fs::symlink_metadata(&temp).await.is_err());
}

// --- move_terminal_artifact ---

#[tokio::test]
async fn resumed_copy_retains_source_until_metadata_commit() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&current, b"terminal-bytes").await;
    write(&dest, b"terminal-bytes").await; // copy-done, remove-failed

    let returned = move_terminal_artifact(&current, &dest, FileLocationId(2))
        .await
        .unwrap();

    assert_eq!(returned, dest);
    assert!(
        current.exists(),
        "publication must retain source evidence until commit"
    );
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"terminal-bytes");
}

#[tokio::test]
async fn resumed_publication_requires_an_independent_output_inode() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let dest = tmp.path().join("output");
    write(&source, b"terminal bytes").await;
    tokio::fs::hard_link(&source, &dest).await.unwrap();

    let error = move_terminal_artifact(&source, &dest, FileLocationId(2))
        .await
        .unwrap_err();

    assert_eq!(error.code(), "CONFIG_INVALID");
    assert!(error.to_string().contains("same file"));
    assert_eq!(tokio::fs::read(&source).await.unwrap(), b"terminal bytes");
    assert!(dest.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn copying_private_source_reclaims_old_partial_without_reusing_its_inode() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let dest = tmp.path().join("output");
    let id = FileLocationId(41);
    let temp = copy_temp_path(&dest, id);
    write(&source, b"terminal bytes").await;
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    write(&temp, b"stale partial").await;
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o644)).unwrap();
    let old = Handle::from_path(&temp).unwrap();

    move_terminal_artifact(&source, &dest, id).await.unwrap();

    assert_ne!(old, Handle::from_path(&dest).unwrap());
    assert_ne!(
        Handle::from_path(&source).unwrap(),
        Handle::from_path(&dest).unwrap()
    );
    assert_eq!(
        std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!temp.exists());
}

#[cfg(unix)]
#[test]
fn reserved_partial_fifo_is_rejected_without_blocking() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let dest = tmp.path().join("output");
    let id = FileLocationId(44);
    let temp = copy_temp_path(&dest, id);
    std::fs::write(&source, b"terminal bytes").unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(&temp)
        .status()
        .unwrap();
    assert!(status.success());

    // A blocking open would pin its runtime thread, so observe it from outside.
    let (sender, receiver) = std::sync::mpsc::channel();
    let (thread_source, thread_dest) = (source.clone(), dest.clone());
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let result = runtime.block_on(move_terminal_artifact(&thread_source, &thread_dest, id));
        let _ = sender.send(result.map_err(|error| (error.code(), error.to_string())));
    });
    let Ok(result) = receiver.recv_timeout(std::time::Duration::from_secs(10)) else {
        panic!("opening a planted FIFO must not block publication");
    };

    // Platforms differ on whether locking or type validation rejects the FIFO first.
    let (code, message) = result.unwrap_err();
    assert_eq!(code, "CONFIG_INVALID", "{message}");
    assert!(!dest.exists());
}

#[tokio::test]
async fn genuine_collision_same_size_fails() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&current, b"aaaaaaaaaaaaaa").await;
    write(&dest, b"bbbbbbbbbbbbbb").await;

    let err = move_terminal_artifact(&current, &dest, FileLocationId(3))
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("promotion destination already exists"),
        "unexpected: {err}"
    );
    assert!(tokio::fs::symlink_metadata(&current).await.is_ok());
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"bbbbbbbbbbbbbb");
}

#[tokio::test]
async fn genuine_collision_different_size_fails() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&current, b"terminal-bytes").await;
    write(&dest, b"a-different-shorter").await;

    let err = move_terminal_artifact(&current, &dest, FileLocationId(4))
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("promotion destination already exists")
    );
    assert!(tokio::fs::symlink_metadata(&current).await.is_ok());
}

#[tokio::test]
async fn directory_destination_fails() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&current, b"terminal-bytes").await;
    tokio::fs::create_dir(&dest).await.unwrap();

    let err = move_terminal_artifact(&current, &dest, FileLocationId(5))
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("promotion destination already exists")
    );
    assert!(tokio::fs::symlink_metadata(&current).await.is_ok());
}

#[tokio::test]
async fn source_absent_publication_requires_orchestrator_identity_proof() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&dest, b"terminal-bytes").await; // current absent

    move_terminal_artifact(&current, &dest, FileLocationId(6))
        .await
        .unwrap_err();

    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"terminal-bytes");
}

#[tokio::test]
async fn normal_publication_retains_source_until_metadata_commit() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&current, b"terminal-bytes").await;

    let returned = move_terminal_artifact(&current, &dest, FileLocationId(7))
        .await
        .unwrap();

    assert_eq!(returned, dest);
    assert!(
        current.exists(),
        "publication must retain source evidence until commit"
    );
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"terminal-bytes");
}

#[tokio::test]
async fn interrupted_copy_temp_is_reclaimed_before_retry() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    let location_id = FileLocationId(41);
    let temp = copy_temp_path(&dest, location_id);
    write(&current, b"terminal-bytes").await;
    write(&temp, b"interrupted").await;

    let returned = move_terminal_artifact(&current, &dest, location_id)
        .await
        .unwrap();

    assert_eq!(returned, dest);
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"terminal-bytes");
    assert!(tokio::fs::symlink_metadata(&temp).await.is_err());
}

#[tokio::test]
async fn concurrent_moves_never_replace_the_winning_destination() {
    let tmp = tempfile::TempDir::new().unwrap();
    let first = tmp.path().join("first.work.mkv");
    let second = tmp.path().join("second.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    write(&first, b"first-terminal").await;
    write(&second, b"second-output").await;

    let (first_result, second_result) = tokio::join!(
        move_terminal_artifact(&first, &dest, FileLocationId(8)),
        move_terminal_artifact(&second, &dest, FileLocationId(9))
    );

    assert_ne!(first_result.is_ok(), second_result.is_ok());
    let bytes = tokio::fs::read(&dest).await.unwrap();
    assert!(
        bytes == b"first-terminal" || bytes == b"second-output",
        "the destination must contain one complete contender"
    );
}

#[tokio::test]
async fn same_location_contender_waits_for_temp_ownership() {
    let tmp = tempfile::TempDir::new().unwrap();
    let current = tmp.path().join("Movie.work.mkv");
    let dest = tmp.path().join("Movie.mkv");
    let location_id = FileLocationId(42);
    let temp = promotion_temp_path(&dest, location_id).unwrap();
    write(&current, b"terminal-bytes").await;
    write(&temp, b"interrupted").await;
    let owner = PromotionTempOwnership::acquire(&temp).await.unwrap();

    let mut contender = tokio::spawn({
        let current = current.clone();
        let dest = dest.clone();
        let contender_temp = temp.clone();
        async move { copy_terminal_artifact(&current, &dest, &contender_temp).await }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut contender)
            .await
            .is_err(),
        "a same-location contender must wait for exclusive temp ownership"
    );

    drop(owner);
    assert_eq!(contender.await.unwrap().unwrap(), dest);
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"terminal-bytes");
    assert!(tokio::fs::symlink_metadata(&temp).await.is_err());
}

#[tokio::test]
async fn stale_waiter_rejects_replaced_temp_path() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dest = tmp.path().join("Movie.mkv");
    let temp = promotion_temp_path(&dest, FileLocationId(43)).unwrap();
    write(&temp, b"first-partial").await;
    let owner = PromotionTempOwnership::acquire(&temp).await.unwrap();
    let stale_file = open_promotion_temp_file(&temp, false).unwrap();

    tokio::fs::remove_file(&temp).await.unwrap();
    write(&temp, b"replacement-partial").await;
    let validation = tokio::spawn({
        let temp = temp.clone();
        async move { PromotionTempOwnership::lock_and_validate(&temp, stale_file).await }
    });
    drop(owner);

    assert!(
        validation.await.unwrap().unwrap().is_none(),
        "a waiter holding the detached inode must reopen the replacement path"
    );
    assert_eq!(
        tokio::fs::read(&temp).await.unwrap(),
        b"replacement-partial"
    );
}

#[tokio::test]
async fn interrupted_intermediate_cleanup_retires_a_location_after_file_is_already_gone() {
    use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};

    let (cp, _db) = crate::cases::cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("intermediate.mkv");
    write(&path, b"intermediate").await;
    let IngestOutcome::NewFileAsset {
        file_location_id, ..
    } = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    &path.display().to_string(),
                ),
                content_hash: "cleanup-replay".to_owned(),
                size_bytes: 12,
                observed_at: time::OffsetDateTime::UNIX_EPOCH,
                proof: None,
            },
            None,
        )
        .await
        .unwrap()
    else {
        panic!("cleanup fixture was not created");
    };
    let location = cp
        .identity()
        .get_file_location(file_location_id)
        .await
        .unwrap()
        .unwrap();
    tokio::fs::remove_file(&path).await.unwrap();

    cp.reclaim_intermediate_location(&location, &path)
        .await
        .unwrap();

    assert!(
        cp.identity()
            .get_file_location(location.id)
            .await
            .unwrap()
            .unwrap()
            .retired_at
            .is_some(),
        "replay must retire the durable location after an interrupted delete"
    );
}

#[tokio::test]
async fn cleanup_failure_before_delete_keeps_location_live() {
    use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};

    let (cp, _db) = crate::cases::cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("not-a-file");
    tokio::fs::create_dir(&path).await.unwrap();
    let IngestOutcome::NewFileAsset {
        file_location_id, ..
    } = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    &path.display().to_string(),
                ),
                content_hash: "cleanup-failure".to_owned(),
                size_bytes: 0,
                observed_at: time::OffsetDateTime::UNIX_EPOCH,
                proof: None,
            },
            None,
        )
        .await
        .unwrap()
    else {
        panic!("cleanup fixture was not created");
    };
    let location = cp
        .identity()
        .get_file_location(file_location_id)
        .await
        .unwrap()
        .unwrap();

    cp.reclaim_intermediate_location(&location, &path)
        .await
        .unwrap_err();

    assert!(
        cp.identity()
            .get_file_location(location.id)
            .await
            .unwrap()
            .unwrap()
            .retired_at
            .is_none(),
        "failed deletion must not retire a still-present location"
    );
}

// --- placement state (ADR 0103) ---

const T0: time::OffsetDateTime = time::OffsetDateTime::UNIX_EPOCH;

/// Ingest a source file beside `path` and return its version.
async fn source_version(cp: &ControlPlane, path: &Path) -> FileVersionId {
    use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};
    let source_path = path.with_extension("source");
    write(&source_path, b"source bytes").await;
    let IngestOutcome::NewFileAsset {
        file_version_id, ..
    } = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    &source_path.display().to_string(),
                ),
                content_hash: format!("source-{}", path.display()),
                size_bytes: 12,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap()
    else {
        panic!("source fixture was not created");
    };
    file_version_id
}

/// A staged artifact handle derived from `source` with a succeeded verification.
async fn verified_handle(
    cp: &ControlPlane,
    source: FileVersionId,
    name: &str,
) -> (
    voom_core::ArtifactHandleId,
    voom_core::ids::ArtifactVerificationId,
) {
    use voom_store::repo::media::artifacts::{
        ArtifactHandleAccessMode, ArtifactLocationKind, ArtifactVerificationStatus,
        NewArtifactHandle, NewArtifactLocation, NewArtifactVerification,
    };
    let worker = cp
        .register_worker(crate::cases::workers::RegisterWorkerInput {
            name: format!("placement-{name}"),
            kind: voom_core::WorkerKind::Synthetic,
        })
        .await
        .unwrap();
    let handle = cp
        .create_artifact_handle(NewArtifactHandle {
            size_bytes: Some(14),
            checksum: Some(terminal_hash()),
            privacy_class: "internal".to_owned(),
            durability_class: "staging".to_owned(),
            allowed_access_modes: vec![ArtifactHandleAccessMode::LocalPath],
            mutability: "immutable".to_owned(),
            source_lineage: Some(serde_json::json!({"kind": "test"})),
            file_version_id: Some(source),
            created_at: T0,
        })
        .await
        .unwrap();
    let staging = cp
        .record_artifact_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: format!("/staging/{}.mkv", handle.id.0),
            observed_at: T0,
        })
        .await
        .unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(&cp.pool, "promotion_test: verification")
        .await
        .unwrap();
    let verification = cp
        .artifacts()
        .record_verification_in_tx(
            &mut tx,
            NewArtifactVerification {
                artifact_handle_id: handle.id,
                artifact_location_id: staging.id,
                path: staging.value.clone(),
                worker_id: worker.id,
                workflow_ticket_id: None,
                workflow_lease_id: None,
                status: ArtifactVerificationStatus::Succeeded,
                expected_size_bytes: 14,
                expected_checksum: terminal_hash(),
                observed_size_bytes: Some(14),
                observed_checksum: Some(terminal_hash()),
                failure_class: None,
                error_code: None,
                message: None,
                report: serde_json::json!({}),
                started_at: T0,
                finished_at: T0,
            },
        )
        .await
        .unwrap();
    commit_tx(tx).await.unwrap();
    (handle.id, verification.id)
}

/// A file at `path` whose live location is the result of a committed record
/// with `intent`, shaped as `promote_terminal_artifacts` hands it over.
async fn committed_result(
    cp: &ControlPlane,
    path: &Path,
    intent: voom_store::repo::media::artifacts::CommitPlacementIntent,
) -> WorkingDirArtifact {
    use voom_store::repo::media::artifacts::{NewArtifactCommitRecord, NewSidecarArtifactCommit};
    use voom_store::test_support::{TEST_STORAGE_ROOT_ID, test_relative_locator};

    write(path, b"terminal bytes").await;
    let source = source_version(cp, path).await;
    let target_path = path.display().to_string();
    let (handle, verification) = verified_handle(cp, source, &target_path).await;
    let locator = test_relative_locator(&target_path);
    let mut tx = begin_write_first(&cp.pool, "promotion_test: committed_result")
        .await
        .unwrap();
    let pending = cp
        .artifacts()
        .create_pending_commit_in_tx(
            &mut tx,
            NewArtifactCommitRecord {
                artifact_handle_id: handle,
                source_file_version_id: source,
                verification_id: verification,
                target_path: target_path.clone(),
                temp_path: None,
                report: serde_json::json!({
                    "rooted_target": {
                        "storage_root_id": TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": locator.as_str(),
                    },
                }),
                started_at: T0,
                placement_intent: intent,
            },
        )
        .await
        .unwrap();
    let committed = cp
        .artifacts()
        .record_verified_sidecar_commit_rows_in_tx(
            &mut tx,
            NewSidecarArtifactCommit {
                commit_record_id: pending.id,
                target_path,
                storage_root_id: TEST_STORAGE_ROOT_ID,
                provider_relative_locator: locator.clone(),
                content_hash: terminal_hash(),
                size_bytes: 14,
                observed_at: T0,
                finished_at: T0,
            },
        )
        .await
        .unwrap();
    commit_tx(tx).await.unwrap();
    let epoch = cp
        .identity()
        .get_file_location(committed.file_location_id)
        .await
        .unwrap()
        .unwrap()
        .epoch;
    WorkingDirArtifact {
        location_id: committed.file_location_id,
        asset_id: committed.file_asset_id,
        storage_root_id: TEST_STORAGE_ROOT_ID,
        provider_relative_locator: locator,
        epoch,
    }
}

async fn placement_fixture() -> (
    ControlPlane,
    voom_test_support::TempDatabase,
    tempfile::TempDir,
) {
    let (cp, db) = crate::cases::cp().await;
    voom_store::test_support::set_test_storage_root_self_defaults(cp.pool_for_test())
        .await
        .unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    tokio::fs::create_dir_all(tmp.path().join(".committed/transcode"))
        .await
        .unwrap();
    (cp, db, tmp)
}

async fn placement_of(
    cp: &ControlPlane,
    location: FileLocationId,
) -> Option<voom_store::repo::media::artifacts::CommitPlacementState> {
    cp.artifacts()
        .get_commit_record_by_result_location(location)
        .await
        .unwrap()
        .and_then(|record| record.placement_state)
}

async fn locator_of(cp: &ControlPlane, location: FileLocationId) -> String {
    let location = cp
        .identity()
        .get_file_location(location)
        .await
        .unwrap()
        .unwrap();
    location.rooted_address().unwrap().1.as_str().to_owned()
}

#[tokio::test]
async fn promotion_marks_a_staged_result_placed() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let dest_dir = tmp.path().join("output");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;

    cp.promote_artifact(&artifact, &path, &dest_dir, None, None)
        .await
        .unwrap();

    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Placed)
    );
    assert!(dest_dir.join("out.mkv").exists());
}

#[tokio::test]
async fn promotion_refuses_a_retained_result_before_moving_bytes() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let dest_dir = tmp.path().join("output/not-created/nested");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Retained).await;
    let before = locator_of(&cp, artifact.location_id).await;

    let error = cp
        .promote_artifact(&artifact, &path, &dest_dir, None, None)
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), voom_core::ErrorCode::Conflict);
    assert!(path.exists(), "a retained result's bytes must not move");
    assert!(
        !dest_dir.exists(),
        "ineligible placement must not create output parents"
    );
    assert!(!dest_dir.join("out.mkv").exists());
    assert_eq!(locator_of(&cp, artifact.location_id).await, before);
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Retained)
    );
}

/// A discovered file at `path` that is no commit record's result.
async fn recordless_result(cp: &ControlPlane, path: &Path) -> WorkingDirArtifact {
    use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};
    write(path, b"no commit record").await;
    let locator = voom_store::test_support::test_relative_locator(&path.display().to_string());
    let IngestOutcome::NewFileAsset {
        file_asset_id,
        file_location_id,
        ..
    } = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: locator.clone(),
                content_hash: format!("blake3:{}", blake3::hash(b"no commit record").to_hex()),
                size_bytes: 16,
                observed_at: time::OffsetDateTime::UNIX_EPOCH,
                proof: None,
            },
            None,
        )
        .await
        .unwrap()
    else {
        panic!("record-less fixture was not created");
    };
    let epoch = cp
        .identity()
        .get_file_location(file_location_id)
        .await
        .unwrap()
        .unwrap()
        .epoch;
    WorkingDirArtifact {
        location_id: file_location_id,
        asset_id: file_asset_id,
        storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
        provider_relative_locator: locator,
        epoch,
    }
}

#[tokio::test]
async fn promotion_of_a_result_without_a_commit_record_writes_no_placement() {
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let dest_dir = tmp.path().join("output");
    let artifact = recordless_result(&cp, &path).await;

    cp.promote_artifact(&artifact, &path, &dest_dir, None, None)
        .await
        .unwrap();

    assert!(dest_dir.join("out.mkv").exists());
    assert!(
        cp.artifacts()
            .get_commit_record_by_result_location(artifact.location_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn placement_failure_rolls_back_the_address_repoint() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let dest_dir = tmp.path().join("output");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let before = locator_of(&cp, artifact.location_id).await;
    sqlx::query(
        "CREATE TRIGGER test_refuse_placed BEFORE UPDATE OF placement_state \
         ON artifact_commit_records WHEN NEW.placement_state = 'placed' \
         BEGIN SELECT RAISE(ABORT, 'test refuses placed'); END",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    cp.promote_artifact(&artifact, &path, &dest_dir, None, None)
        .await
        .unwrap_err();

    assert!(
        path.exists(),
        "a failed placement must retain retry evidence"
    );

    // The `placed` write and the address repoint share one transaction: the
    // refused write leaves the location where it was. (The bytes already moved:
    // the accepted pre-transaction window, spec Failure model 3.)
    assert_eq!(locator_of(&cp, artifact.location_id).await, before);
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Staged)
    );
    sqlx::query("DROP TRIGGER test_refuse_placed")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let dest = dest_dir.join("out.mkv");
    assert!(!same_file::is_same_file(&path, &dest).unwrap());
    write(&dest, b"edited content").await;
    assert_eq!(tokio::fs::read(&path).await.unwrap(), b"terminal bytes");
    let error = promote_scoped(&cp, tmp.path(), &artifact)
        .await
        .0
        .unwrap_err();
    assert_eq!(error.code(), "CONFIG_INVALID");
    assert_eq!(locator_of(&cp, artifact.location_id).await, before);
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Staged)
    );
    write(&dest, b"terminal bytes").await;
    promote_scoped(&cp, tmp.path(), &artifact).await.0.unwrap();
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Placed)
    );
    assert!(!path.exists(), "cleanup follows the successful commit");
    assert_eq!(
        tokio::fs::read(dest_dir.join("out.mkv")).await.unwrap(),
        b"terminal bytes"
    );
}

/// Run `promote_terminal_artifacts` over `artifact` with
/// `<tmp>/output` as the output directory, returning the warnings logged.
async fn promote_scoped(
    cp: &ControlPlane,
    tmp: &Path,
    artifact: &WorkingDirArtifact,
) -> (Result<(), VoomError>, String) {
    let output_dir = Some(tmp.join("output"));
    let logs = crate::log_capture::LogBuffer::default();
    let _capture = logs.capture();
    let result = cp
        .promote_terminal_artifacts(output_dir.as_deref(), &[artifact.location_id], tmp, None)
        .await;
    (result, logs.text())
}

#[test]
fn working_dir_is_the_committed_family_folder_of_a_path() {
    for (path, expected) in [
        ("/s/.committed/remux/t1-a.mkv", Some("/s/.committed/remux")),
        (
            "/s/.committed/audio/root/a.ogg",
            Some("/s/.committed/audio"),
        ),
        ("/.committed/transcode/a.mkv", Some("/.committed/transcode")),
        (
            "/x/.committed/remux/stage/.committed/audio/a.ogg",
            Some("/x/.committed/remux/stage/.committed/audio"),
        ),
        ("/s/.committed/remux", None),
        ("/s/.committed/other/a.mkv", None),
        ("/s/committed/remux/a.mkv", None),
        ("/library/a.mkv", None),
    ] {
        assert_eq!(
            working_dir(Path::new(path)).as_deref(),
            expected.map(Path::new)
        );
    }
}

// The staging default can change between two phases of one run. Each result is found
// in the root it was committed to; no setting has to name either.
#[tokio::test]
async fn promotion_follows_each_result_to_its_own_staging_root() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output");
    for staging in ["staging-a", "staging-b"] {
        let dir = tmp.path().join(staging).join(".committed/remux");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{staging}.mkv"));
        let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
        promote_scoped(&cp, tmp.path(), &artifact).await.0.unwrap();
        assert!(output.join(format!("{staging}.mkv")).exists());
        assert_eq!(
            placement_of(&cp, artifact.location_id).await,
            Some(CommitPlacementState::Placed)
        );
    }
}

#[tokio::test]
async fn sidecars_from_two_staging_roots_share_one_layout() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output");
    let mut locations = Vec::new();
    for (staging, operation) in [("staging-a", "operation-0"), ("staging-b", "operation-1")] {
        let dir = tmp
            .path()
            .join(staging)
            .join(".committed/audio")
            .join(operation);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("track.ogg");
        let sidecar = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
        locations.push(sidecar.location_id);
    }
    cp.promote_terminal_artifacts(Some(&output), &locations, tmp.path(), None)
        .await
        .unwrap();
    for operation in ["operation-0", "operation-1"] {
        assert!(output.join(operation).join("track.ogg").exists());
    }
    assert!(!output.join("staging-a").exists());
}

// An operator's output folder may itself be called `.committed/remux`. A delivered file
// there must be neither delivered again nor reclaimed.
#[tokio::test]
async fn delivered_results_are_left_alone_whatever_their_folder_is_called() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output/.committed/remux");
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let scope = [artifact.location_id];
    for _ in 0..2 {
        cp.promote_terminal_artifacts(Some(&output), &scope, tmp.path(), None)
            .await
            .unwrap();
        assert!(output.join("out.mkv").exists());
        assert_eq!(
            placement_of(&cp, artifact.location_id).await,
            Some(CommitPlacementState::Placed)
        );
    }
    let delivered = output.join("out.mkv");
    let staged = cp.staged_working_dir(artifact.location_id, &delivered);
    assert_eq!(staged.await.unwrap(), None);
}

#[tokio::test]
async fn without_an_output_dir_results_stay_staged_with_a_warning() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let logs = crate::log_capture::LogBuffer::default();
    let _capture = logs.capture();
    cp.promote_terminal_artifacts(None, &[artifact.location_id], tmp.path(), None)
        .await
        .unwrap();
    assert!(path.exists());
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Staged)
    );
    assert_eq!(logs.text().matches("WARN").count(), 1, "{}", logs.text());
}

async fn unmatched_tip(
    intent: voom_store::repo::media::artifacts::CommitPlacementIntent,
) -> (
    ControlPlane,
    voom_test_support::TempDatabase,
    tempfile::TempDir,
    WorkingDirArtifact,
    PathBuf,
) {
    let (cp, db, tmp) = placement_fixture().await;
    tokio::fs::create_dir_all(tmp.path().join("elsewhere"))
        .await
        .unwrap();
    let path = tmp.path().join("elsewhere/out.mkv");
    let artifact = committed_result(&cp, &path, intent).await;
    (cp, db, tmp, artifact, path)
}

#[tokio::test]
async fn unmatched_staged_tip_warns_once_naming_record_and_location() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp, artifact, path) = unmatched_tip(CommitPlacementIntent::Staged).await;
    let record = cp
        .artifacts()
        .get_commit_record_by_result_location(artifact.location_id)
        .await
        .unwrap()
        .unwrap();

    let (result, logs) = promote_scoped(&cp, tmp.path(), &artifact).await;

    result.unwrap();
    assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
    assert!(
        logs.contains(&format!("commit_record={}", record.id)),
        "{logs}"
    );
    assert!(logs.contains(&path.display().to_string()), "{logs}");
    assert!(path.exists(), "the skipped tip stays where it was");
}

#[tokio::test]
async fn unmatched_retained_tip_is_silent() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp, artifact, _path) = unmatched_tip(CommitPlacementIntent::Retained).await;

    let (result, logs) = promote_scoped(&cp, tmp.path(), &artifact).await;

    result.unwrap();
    assert!(!logs.contains("WARN"), "{logs}");
}

#[tokio::test]
async fn unmatched_tip_without_a_commit_record_is_silent() {
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join("elsewhere/out.mkv");
    tokio::fs::create_dir_all(tmp.path().join("elsewhere"))
        .await
        .unwrap();
    let artifact = recordless_result(&cp, &path).await;

    let (result, logs) = promote_scoped(&cp, tmp.path(), &artifact).await;

    result.unwrap();
    assert!(!logs.contains("WARN"), "{logs}");
}

#[tokio::test]
async fn resumed_promotion_of_a_placed_tip_is_silent() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;

    let (first, first_logs) = promote_scoped(&cp, tmp.path(), &artifact).await;
    let (resume, resume_logs) = promote_scoped(&cp, tmp.path(), &artifact).await;

    first.unwrap();
    resume.unwrap();
    assert!(!first_logs.contains("WARN"), "{first_logs}");
    assert!(!resume_logs.contains("WARN"), "{resume_logs}");
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Placed)
    );
    assert!(tmp.path().join("output/out.mkv").exists());
}

#[tokio::test]
async fn historical_promotion_proves_destination_before_repointing() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    for foreign in [
        None,
        Some(b"foreign! bytes".as_slice()),
        Some(b"short".as_slice()),
    ] {
        let matches = foreign.is_none();
        let (cp, _db, tmp) = placement_fixture().await;
        let path = tmp.path().join(".committed/transcode/out.mkv");
        let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
        let before = locator_of(&cp, artifact.location_id).await;
        let dest = tmp.path().join("output/out.mkv");
        tokio::fs::create_dir_all(dest.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::rename(&path, &dest).await.unwrap();
        let temp = promotion_temp_path(&dest, artifact.location_id).unwrap();
        tokio::fs::hard_link(&dest, &temp).await.unwrap();
        if matches {
            let mut permissions = std::fs::metadata(&dest).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&dest, permissions).unwrap();
        } else {
            write(&dest, foreign.unwrap()).await;
        }
        let (result, _) = promote_scoped(&cp, tmp.path(), &artifact).await;
        if matches {
            result.unwrap();
            assert_eq!(
                placement_of(&cp, artifact.location_id).await,
                Some(CommitPlacementState::Placed)
            );
            assert_eq!(
                locator_of(&cp, artifact.location_id).await,
                voom_store::test_support::test_relative_locator(&dest.display().to_string())
                    .as_str()
            );
            assert!(
                !temp.exists(),
                "verified historical recovery reclaims its partial"
            );
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("identity"), "{error}");
            assert!(
                error.to_string().contains(&dest.display().to_string()),
                "operators need the checked destination for manual reconciliation: {error}"
            );
            assert_eq!(locator_of(&cp, artifact.location_id).await, before);
            assert_eq!(
                placement_of(&cp, artifact.location_id).await,
                Some(CommitPlacementState::Staged)
            );
            assert_eq!(tokio::fs::read(&dest).await.unwrap(), foreign.unwrap());
            assert!(temp.exists(), "unproved adoption must not reclaim evidence");
        }
    }
}

#[tokio::test]
async fn partial_sidecar_promotion_preserves_original_layout_on_retry() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    for historical in [false, true] {
        let (cp, _db, tmp) = placement_fixture().await;
        let working = tmp.path().join(".committed/transcode");
        tokio::fs::create_dir_all(working.join("one"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(working.join("two"))
            .await
            .unwrap();
        let first_path = working.join("one/a.mka");
        let first = committed_result(&cp, &first_path, CommitPlacementIntent::Staged).await;
        let source = working.join("two/b.mka");
        let second = committed_result(&cp, &source, CommitPlacementIntent::Staged).await;
        sqlx::query(&format!("CREATE TRIGGER test_refuse_second BEFORE UPDATE OF placement_state ON artifact_commit_records WHEN NEW.placement_state = 'placed' AND NEW.result_file_location_id = {} BEGIN SELECT RAISE(ABORT, 'test refuses second'); END", second.location_id.0))
            .execute(cp.pool_for_test()).await.unwrap();
        let output = tmp.path().join("output");
        let output_dir = Some(output.clone());
        let ids = [first.location_id, second.location_id];
        cp.promote_terminal_artifacts(output_dir.as_deref(), &ids, tmp.path(), None)
            .await
            .unwrap_err();
        assert!(output.join("one/a.mka").exists());
        tokio::fs::create_dir(&first_path).await.unwrap();
        let dest = output.join("two/b.mka");
        assert!(dest.exists());
        if historical && source.exists() {
            tokio::fs::remove_file(&source).await.unwrap();
        }
        sqlx::query("DROP TRIGGER test_refuse_second")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        cp.promote_terminal_artifacts(output_dir.as_deref(), &ids, tmp.path(), None)
            .await
            .unwrap();
        assert!(
            !output.join("b.mka").exists(),
            "retry must reuse its first destination"
        );
        assert_eq!(
            locator_of(&cp, second.location_id).await,
            voom_store::test_support::test_relative_locator(&dest.display().to_string()).as_str()
        );
        assert_eq!(tokio::fs::read(dest).await.unwrap(), b"terminal bytes");
        assert!(!source.exists());
        assert!(
            first_path.is_dir(),
            "immutable layout must preserve a vacated name reused as a directory"
        );
    }
}

#[tokio::test]
async fn promotion_refuses_same_source_and_destination() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    cp.promote_artifact(&artifact, &path, path.parent().unwrap(), None, None)
        .await
        .unwrap_err();
    assert_eq!(tokio::fs::read(&path).await.unwrap(), b"terminal bytes");
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Staged)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn promotion_rejects_raw_output_directory_symlink_before_creating_children() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let outside = tempfile::tempdir().unwrap();
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(outside.path(), &alias).unwrap();
    cp.promote_artifact(&artifact, &path, &alias.join("new-child"), None, None)
        .await
        .unwrap_err();
    assert!(!outside.path().join("new-child").exists());
    assert!(path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn copy_promotion_does_not_write_into_a_foreign_linked_partial() {
    let tmp = tempfile::tempdir().unwrap();
    let current = tmp.path().join("source");
    let dest = tmp.path().join("dest");
    let sentinel = tmp.path().join("foreign");
    let temp = promotion_temp_path(&dest, FileLocationId(91)).unwrap();
    write(&current, b"terminal bytes").await;
    write(&sentinel, b"foreign sentinel").await;
    tokio::fs::hard_link(&sentinel, &temp).await.unwrap();
    copy_terminal_artifact(&current, &dest, &temp)
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(sentinel).await.unwrap(),
        b"foreign sentinel"
    );
    assert_eq!(tokio::fs::read(dest).await.unwrap(), b"terminal bytes");
    assert!(!temp.exists());
    assert!(current.exists());
}

#[tokio::test]
async fn promotion_source_io_failure_is_not_absence() {
    let tmp = tempfile::tempdir().unwrap();
    let non_directory = tmp.path().join("not-dir");
    let dest = tmp.path().join("dest");
    write(&non_directory, b"not a directory").await;
    write(&dest, b"foreign bytes").await;
    move_terminal_artifact(&non_directory.join("file"), &dest, FileLocationId(92))
        .await
        .unwrap_err();
    assert_eq!(tokio::fs::read(dest).await.unwrap(), b"foreign bytes");
}

#[tokio::test]
async fn promotion_rejects_corrupt_original_sidecar_path() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    sqlx::query("UPDATE artifact_commit_records SET target_path = '../corrupt' WHERE result_file_location_id = ?")
        .bind(i64::try_from(artifact.location_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
    let error = promote_scoped(&cp, tmp.path(), &artifact)
        .await
        .0
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }), "{error}");
    assert!(path.exists());
    assert!(!tmp.path().join("output/out.mkv").exists());
}

#[tokio::test]
async fn promotion_classifies_a_missing_original_commit_root_as_corruption() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let source = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &source, CommitPlacementIntent::Staged).await;
    sqlx::query("UPDATE artifact_commit_records SET report = json_set(report, '$.rooted_target.storage_root_id', 42) WHERE result_file_location_id = ?")
        .bind(i64::try_from(artifact.location_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
    let error = promote_scoped(&cp, tmp.path(), &artifact)
        .await
        .0
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }), "{error}");
    assert!(
        source.exists(),
        "corrupt commit evidence must not publish bytes"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn historical_promotion_rejects_nonregular_destinations() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    for symlink in [false, true] {
        let (cp, _db, tmp) = placement_fixture().await;
        let path = tmp.path().join(".committed/transcode/out.mkv");
        let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
        let before = locator_of(&cp, artifact.location_id).await;
        let dest = tmp.path().join("output/out.mkv");
        tokio::fs::create_dir_all(dest.parent().unwrap())
            .await
            .unwrap();
        if symlink {
            let foreign = tmp.path().join("foreign");
            write(&foreign, b"terminal bytes").await;
            std::os::unix::fs::symlink(foreign, &dest).unwrap();
        } else {
            tokio::fs::create_dir(&dest).await.unwrap();
        }
        tokio::fs::remove_file(&path).await.unwrap();
        promote_scoped(&cp, tmp.path(), &artifact)
            .await
            .0
            .unwrap_err();
        assert_eq!(locator_of(&cp, artifact.location_id).await, before);
        assert_eq!(
            placement_of(&cp, artifact.location_id).await,
            Some(CommitPlacementState::Staged)
        );
        assert_eq!(
            tokio::fs::symlink_metadata(&dest)
                .await
                .unwrap()
                .file_type()
                .is_symlink(),
            symlink
        );
    }
}

#[tokio::test]
async fn historical_promotion_checks_legacy_layout_and_refuses_ambiguous_proof() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    for ambiguous in [false, true] {
        let (cp, _db, tmp) = placement_fixture().await;
        let working = tmp.path().join(".committed/transcode");
        for dir in ["one", "two"] {
            tokio::fs::create_dir_all(working.join(dir)).await.unwrap();
        }
        let first_path = working.join("one/a.mka");
        let first = committed_result(&cp, &first_path, CommitPlacementIntent::Staged).await;
        let second_path = working.join("two/b.mka");
        let second = committed_result(&cp, &second_path, CommitPlacementIntent::Staged).await;
        let output = tmp.path().join("output");
        cp.promote_artifact(&first, &first_path, &output.join("one"), None, None)
            .await
            .unwrap();
        // Old run 1 committed `one`, then stopped. Old run 2 skipped `one`,
        // flattened `two`, removed its source and failed the placement update.
        let legacy = output.join("b.mka");
        tokio::fs::rename(&second_path, &legacy).await.unwrap();
        let stable = output.join("two/b.mka");
        if ambiguous {
            tokio::fs::create_dir_all(stable.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::copy(&legacy, &stable).await.unwrap();
        }
        let output_dir = Some(output.clone());
        let result = cp
            .promote_terminal_artifacts(
                output_dir.as_deref(),
                &[first.location_id, second.location_id],
                tmp.path(),
                None,
            )
            .await;
        if ambiguous {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("ambiguous"), "{error}");
            assert_eq!(
                placement_of(&cp, second.location_id).await,
                Some(CommitPlacementState::Staged)
            );
            assert_eq!(tokio::fs::read(stable).await.unwrap(), b"terminal bytes");
        } else {
            result.unwrap();
            assert!(
                !stable.parent().unwrap().exists(),
                "historical probes must not create the missing candidate parent"
            );
            assert_eq!(
                locator_of(&cp, second.location_id).await,
                voom_store::test_support::test_relative_locator(&legacy.display().to_string())
                    .as_str()
            );
            assert_eq!(
                placement_of(&cp, second.location_id).await,
                Some(CommitPlacementState::Placed)
            );
        }
        assert_eq!(tokio::fs::read(legacy).await.unwrap(), b"terminal bytes");
    }
}

#[tokio::test]
async fn historical_promotion_preserves_an_unassociated_partial() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let dest = tmp.path().join("output/out.mkv");
    tokio::fs::create_dir_all(dest.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::rename(&path, &dest).await.unwrap();
    let temp = promotion_temp_path(&dest, artifact.location_id).unwrap();
    write(&temp, b"unassociated sentinel").await;
    let owner = PromotionTempOwnership::acquire(&temp).await.unwrap();
    let mut permissions = std::fs::metadata(&temp).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&temp, permissions).unwrap();
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        promote_scoped(&cp, tmp.path(), &artifact),
    )
    .await;
    drop(owner);
    finished.unwrap().0.unwrap();
    assert_eq!(
        tokio::fs::read(temp).await.unwrap(),
        b"unassociated sentinel"
    );
}

#[tokio::test]
async fn historical_recovery_does_not_unlink_a_reused_source_path() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let dest = tmp.path().join("output/out.mkv");
    tokio::fs::create_dir_all(dest.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::rename(&path, &dest).await.unwrap();
    let temp = promotion_temp_path(&dest, artifact.location_id).unwrap();
    tokio::fs::hard_link(&dest, &temp).await.unwrap();
    // Hold only the writer lock. Removal of the associated temp proves the
    // historical verifier finished, while the metadata write still must wait.
    let writer = cp
        .pool_for_test()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    let task = tokio::spawn({
        let cp = cp.clone();
        let path = path.clone();
        let dest_dir = dest.parent().unwrap().to_path_buf();
        async move {
            cp.promote_artifact(&artifact, &path, &dest_dir, None, None)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while tokio::fs::try_exists(&temp).await.unwrap() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    write(&path, b"new unrelated bytes").await;
    writer.commit().await.unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(tokio::fs::read(path).await.unwrap(), b"new unrelated bytes");
    assert_eq!(tokio::fs::read(dest).await.unwrap(), b"terminal bytes");
}

#[tokio::test]
async fn promotion_rejects_same_parent_identity_across_distinct_path_spellings() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    // A controlled alias at this internal boundary exercises the parent-identity
    // guard without privileged bind mounts. Public canonicalization erases `..`
    // aliases, but cannot erase the equivalent two-spelling bind-mount case.
    let alias = tmp.path().join(".committed/transcode/../transcode/out.mkv");
    cp.promote_artifact(&artifact, &alias, path.parent().unwrap(), None, None)
        .await
        .unwrap_err();
    assert_eq!(tokio::fs::read(path).await.unwrap(), b"terminal bytes");
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Staged)
    );
}

#[tokio::test]
async fn promotion_recovers_a_used_missing_working_directory() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let working = tmp.path().join(".committed/transcode");
    let path = working.join("out.mkv");
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    let output = tmp.path().join("output");
    tokio::fs::create_dir(&output).await.unwrap();
    let dest = output.join("out.mkv");
    tokio::fs::rename(&path, &dest).await.unwrap();
    // This unrelated input is fixture-only; real sidecar sources live outside
    // the operation directory that the operator removes after publication.
    tokio::fs::remove_file(path.with_extension("source"))
        .await
        .unwrap();
    tokio::fs::remove_dir(&working).await.unwrap();
    let output_dir = Some(output);
    cp.promote_terminal_artifacts(
        output_dir.as_deref(),
        &[artifact.location_id],
        tmp.path(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Placed)
    );
    assert_eq!(
        locator_of(&cp, artifact.location_id).await,
        voom_store::test_support::test_relative_locator(&dest.display().to_string()).as_str()
    );
    assert_eq!(tokio::fs::read(dest).await.unwrap(), b"terminal bytes");
    assert!(
        !working.exists(),
        "historical recovery must not recreate the working directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn promotion_handles_a_legal_basename_with_an_unrepresentable_temp_name() {
    for historical in [true, false] {
        let (cp, _db, tmp) = placement_fixture().await;
        let name = format!("{}.mkv", "x".repeat(236));
        let source = tmp.path().join(".committed/transcode").join(&name);
        let artifact = recordless_result(&cp, &source).await;
        let output = tmp.path().join("output");
        tokio::fs::create_dir(&output).await.unwrap();
        let dest = output.join(&name);
        if historical {
            tokio::fs::rename(&source, &dest).await.unwrap();
        }
        promote_scoped(&cp, tmp.path(), &artifact).await.0.unwrap();
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"no commit record");
        assert_eq!(
            locator_of(&cp, artifact.location_id).await,
            voom_store::test_support::test_relative_locator(&dest.display().to_string()).as_str()
        );
        assert!(!source.exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn historical_promotion_layout_anchors_producer_paths_at_the_registered_root() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    use voom_store::test_support::TEST_STORAGE_ROOT_ID;
    for dot_parent in [false, true] {
        let (cp, _db, tmp) = placement_fixture().await;
        let alias = tmp.path().join("root-alias");
        std::os::unix::fs::symlink("/", &alias).unwrap();
        let configured = if dot_parent { alias.join("..") } else { alias };
        sqlx::query("UPDATE library_roots SET provider_locator = ? WHERE id = ?")
            .bind(configured.display().to_string())
            .bind(i64::try_from(TEST_STORAGE_ROOT_ID.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let working = tmp.path().join(".committed/transcode");
        let output = tmp.path().join("output");
        let mut ids = Vec::new();
        for (operation, name) in [("one", "a.mka"), ("two", "b.mka")] {
            let source = working.join(operation).join(name);
            tokio::fs::create_dir_all(source.parent().unwrap())
                .await
                .unwrap();
            let artifact = committed_result(&cp, &source, CommitPlacementIntent::Staged).await;
            let producer_path = configured.join(source.strip_prefix("/").unwrap());
            sqlx::query("UPDATE artifact_commit_records SET target_path = ? WHERE result_file_location_id = ?")
                .bind(producer_path.display().to_string()).bind(i64::try_from(artifact.location_id.0).unwrap())
                .execute(cp.pool_for_test()).await.unwrap();
            let dest = output.join(operation).join(name);
            tokio::fs::create_dir_all(dest.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::rename(&source, &dest).await.unwrap();
            ids.push(artifact.location_id);
        }
        let output_dir = Some(output.clone());
        cp.promote_terminal_artifacts(output_dir.as_deref(), &ids, tmp.path(), None)
            .await
            .unwrap();
        for (operation, name) in [("one", "a.mka"), ("two", "b.mka")] {
            assert_eq!(
                tokio::fs::read(output.join(operation).join(name))
                    .await
                    .unwrap(),
                b"terminal bytes"
            );
        }
    }
}

#[tokio::test]
async fn promotion_refuses_a_missing_already_placed_scoped_sibling() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let working = tmp.path().join(".committed/transcode");
    let first_path = working.join("a.mka");
    let first = committed_result(&cp, &first_path, CommitPlacementIntent::Staged).await;
    let second = committed_result(&cp, &working.join("b.mka"), CommitPlacementIntent::Staged).await;
    let output = tmp.path().join("output");
    cp.promote_artifact(&first, &first_path, &output, None, None)
        .await
        .unwrap();
    tokio::fs::remove_file(output.join("a.mka")).await.unwrap();
    let output_dir = Some(output);
    let error = cp
        .promote_terminal_artifacts(
            output_dir.as_deref(),
            &[first.location_id, second.location_id],
            tmp.path(),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.code(),
        "ARTIFACT_UNAVAILABLE",
        "a missing placed output is unavailable data, not invalid configuration"
    );
    assert_eq!(
        placement_of(&cp, second.location_id).await,
        Some(CommitPlacementState::Staged),
        "a missing output must prevent successful terminalization"
    );
}

#[tokio::test]
async fn historical_promotion_preserves_a_busy_associated_partial() {
    use voom_store::repo::media::artifacts::{CommitPlacementIntent, CommitPlacementState};
    let (cp, _db, tmp) = placement_fixture().await;
    let source = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &source, CommitPlacementIntent::Staged).await;
    let output = tmp.path().join("output");
    tokio::fs::create_dir(&output).await.unwrap();
    let dest = output.join("out.mkv");
    tokio::fs::rename(&source, &dest).await.unwrap();
    let partial = promotion_temp_path(&dest, artifact.location_id).unwrap();
    tokio::fs::hard_link(&dest, &partial).await.unwrap();
    let reader = File::open(&dest).unwrap();
    reader.lock_shared().unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        cp.promote_artifact(&artifact, &source, &output, None, None),
    )
    .await;
    drop(reader);
    result.unwrap().unwrap();
    assert!(
        partial.exists(),
        "optional cleanup must preserve a busy associated partial"
    );
    assert_eq!(
        placement_of(&cp, artifact.location_id).await,
        Some(CommitPlacementState::Placed)
    );
}

#[cfg(unix)]
#[test]
fn promotion_parent_identity_needs_search_permission_only() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = tmp.path().join("searchable");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300)).unwrap();
    let result = reject_same_promotion_entry(
        &parent.join("out.mkv"),
        &parent.join("../searchable/out.mkv"),
        true,
    );
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(result, Err(VoomError::Config(message)) if message.contains("same entry")),
        "metadata identity must reject the same entry without opening its directory for reading"
    );
}

async fn derived_result(
    cp: &ControlPlane,
    original: &WorkingDirArtifact,
    path: &Path,
) -> WorkingDirArtifact {
    use voom_store::repo::media::identity::{NewFileLocation, NewFileVersion, ProducedBy};
    use voom_store::test_support::{TEST_STORAGE_ROOT_ID, test_relative_locator};
    let original_location = cp
        .identity()
        .get_file_location(original.location_id)
        .await
        .unwrap()
        .unwrap();
    let derived = cp
        .create_file_version(NewFileVersion {
            file_asset_id: original.asset_id,
            content_hash: terminal_hash(),
            size_bytes: 14,
            produced_by: ProducedBy::Remux,
            produced_from_version_id: Some(original_location.file_version_id),
            created_at: T0,
        })
        .await
        .unwrap();
    write(path, b"terminal bytes").await;
    let locator = test_relative_locator(&path.display().to_string());
    let location = cp
        .create_file_location(NewFileLocation {
            file_version_id: derived.id,
            storage_root_id: TEST_STORAGE_ROOT_ID,
            provider_relative_locator: locator.clone(),
            proof: None,
            observed_at: T0,
        })
        .await
        .unwrap();
    WorkingDirArtifact {
        location_id: location.id,
        asset_id: original.asset_id,
        storage_root_id: TEST_STORAGE_ROOT_ID,
        provider_relative_locator: locator,
        epoch: location.epoch,
    }
}

#[tokio::test]
async fn ordinary_promotion_input_uses_its_placed_location_after_staging_retirement() {
    use voom_core::{LibraryId, NodeId, ProviderLocator, StorageProviderKind};
    use voom_store::repo::library::library_roots::{
        HiddenFilePolicy, LibraryScanMode, NewLibraryRoot, SymlinkPolicy,
    };
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    use voom_store::test_support::TEST_STORAGE_ROOT_ID;
    let (cp, _db, tmp) = placement_fixture().await;
    let working = tmp.path().join(".committed/transcode");
    let staging = cp
        .create_library_root(NewLibraryRoot {
            library_id: LibraryId(9_000_001),
            owner_node_id: NodeId(9_000_001),
            provider_kind: StorageProviderKind::LocalFilesystem,
            provider_locator: ProviderLocator::new(working.display().to_string()).unwrap(),
            display_locator: working.display().to_string(),
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            extension_allowlist: Vec::new(),
            scan_mode: LibraryScanMode::ManualRecursive,
            symlink_policy: SymlinkPolicy::Reject,
            hidden_file_policy: HiddenFilePolicy::Ignore,
            max_depth: None,
            stability_seconds: 0,
            debounce_seconds: 0,
            default_output_root_id: Some(TEST_STORAGE_ROOT_ID),
            default_staging_root_id: None,
            default_backup_root_id: None,
            enabled: true,
        })
        .await
        .unwrap();
    cp.activate_library_root(staging.id, "staging".to_owned())
        .await
        .unwrap();
    let source = working.join("out.mka");
    let mut artifact = committed_result(&cp, &source, CommitPlacementIntent::Staged).await;
    // Shape the immutable evidence and original result address like an owner
    // commit into S; publication then moves the live address to separate root O.
    sqlx::query("UPDATE artifact_commit_records SET report = json_set(report, '$.rooted_target.storage_root_id', ?, '$.rooted_target.provider_relative_locator', 'out.mka') WHERE result_file_location_id = ?")
        .bind(i64::try_from(staging.id.0).unwrap()).bind(i64::try_from(artifact.location_id.0).unwrap())
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("UPDATE file_locations SET storage_root_id = ?, provider_relative_locator = 'out.mka' WHERE id = ?")
        .bind(i64::try_from(staging.id.0).unwrap()).bind(i64::try_from(artifact.location_id.0).unwrap())
        .execute(cp.pool_for_test()).await.unwrap();
    artifact.storage_root_id = staging.id;
    artifact.provider_relative_locator =
        ProviderRelativeLocator::new("out.mka".to_owned()).unwrap();
    let output = tmp.path().join("output");
    cp.promote_artifact(&artifact, &source, &output, None, None)
        .await
        .unwrap();
    assert_eq!(
        cp.asset_source_path(artifact.asset_id).await.unwrap(),
        Some(output.join("out.mka")),
        "ordinary workflow layout must follow the current input even while S is active"
    );
    cp.retire_library_root(staging.id).await.unwrap();
    assert_eq!(
        cp.asset_source_path(artifact.asset_id).await.unwrap(),
        Some(output.join("out.mka")),
        "a placed sidecar must remain selectable after its former staging root retires"
    );
    let resumed_dir = Some(output.clone());
    cp.promote_terminal_artifacts(
        resumed_dir.as_deref(),
        &[artifact.location_id],
        tmp.path(),
        None,
    )
    .await
    .unwrap();
    let next_working = tmp.path().join("next/.committed/transcode");
    tokio::fs::create_dir_all(&next_working).await.unwrap();
    let next = derived_result(&cp, &artifact, &next_working.join("next.mka")).await;
    let next_output = tmp.path().join("next-output");
    let output_dir = Some(next_output.clone());
    cp.promote_terminal_artifacts(output_dir.as_deref(), &[next.location_id], &output, None)
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(next_output.join("out.mka")).await.unwrap(),
        b"terminal bytes",
        "later batch output must use the current input and never reopen its earlier staging root"
    );
}

#[tokio::test]
async fn ordinary_promotion_layout_refuses_a_missing_scanned_original_with_a_live_derived_tip() {
    let (cp, _db, tmp) = placement_fixture().await;
    let original_path = tmp.path().join(".committed/transcode/original.mkv");
    let original = recordless_result(&cp, &original_path).await;
    let path = tmp.path().join(".committed/transcode/derived.mkv");
    let artifact = derived_result(&cp, &original, &path).await;
    tokio::fs::remove_file(&original_path).await.unwrap();
    cp.asset_source_path(original.asset_id).await.unwrap_err();
    promote_scoped(&cp, tmp.path(), &artifact)
        .await
        .0
        .unwrap_err();
    assert!(
        path.exists(),
        "the derived tip must not hide loss of the scanned original"
    );
    assert!(!tmp.path().join("output/derived.mkv").exists());
}

#[tokio::test]
async fn an_original_that_a_scan_found_gone_keeps_its_path_in_the_layout() {
    let (cp, _db, tmp) = placement_fixture().await;
    let path = tmp.path().join(".committed/transcode/original.mkv");
    let original = recordless_result(&cp, &path).await;
    let before = cp.asset_source_path(original.asset_id).await.unwrap();
    assert_eq!(before.as_ref(), Some(&path));
    // Its folder is gone as well.
    tokio::fs::remove_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    let retired = sqlx::query("UPDATE file_locations SET retired_at = observed_at WHERE id = ?")
        .bind(i64::try_from(original.location_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(retired.rows_affected(), 1);

    assert_eq!(
        cp.asset_source_path(original.asset_id).await.unwrap(),
        before
    );
}

#[tokio::test]
async fn mixed_operation_promotion_preserves_first_pass_destinations_and_candidate_agreement() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    for historical in [false, true] {
        let (cp, _db, tmp) = placement_fixture().await;
        let committed = tmp.path().join(".committed");
        let transcode = committed.join("transcode");
        let remux = committed.join("remux");
        let audio = committed.join("audio");
        for dir in [&transcode, &remux, &audio.join("lang")] {
            tokio::fs::create_dir_all(dir).await.unwrap();
        }
        let input = recordless_result(&cp, &transcode.join("input.mkv")).await;
        let primary_path = remux.join("video.mkv");
        let primary = derived_result(&cp, &input, &primary_path).await;
        let audio_path = audio.join("lang/sound.mka");
        let sidecar = committed_result(&cp, &audio_path, CommitPlacementIntent::Staged).await;
        let output = tmp.path().join("mixed-output");
        let unrelated = output.join("audio/lang/sound.mka");
        if historical {
            tokio::fs::create_dir_all(unrelated.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::rename(&primary_path, output.join("video.mkv"))
                .await
                .unwrap();
            tokio::fs::rename(&audio_path, output.join("sound.mka"))
                .await
                .unwrap();
            // This copy is outside the two equal base-layout candidates. If the
            // full-scope layout drifts, it becomes a false ambiguity instead.
            write(&unrelated, b"terminal bytes").await;
        }
        let output_dir = Some(output.clone());
        cp.promote_terminal_artifacts(
            output_dir.as_deref(),
            &[primary.location_id, sidecar.location_id],
            &transcode,
            Some(&transcode),
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read(output.join("sound.mka")).await.unwrap(),
            b"terminal bytes",
            "a primary's original under another operation is not an auxiliary contributor"
        );
        assert_eq!(
            locator_of(&cp, sidecar.location_id).await,
            voom_store::test_support::test_relative_locator(
                &output.join("sound.mka").display().to_string()
            )
            .as_str(),
            "both historical candidates must agree on the base destination"
        );
        // An old interrupted delivery is found under the name it had then.
        let name = if historical { "video.mkv" } else { "input.mkv" };
        assert_eq!(
            tokio::fs::read(output.join(name)).await.unwrap(),
            b"terminal bytes"
        );
        if historical {
            assert_eq!(tokio::fs::read(unrelated).await.unwrap(), b"terminal bytes");
        } else {
            assert!(
                !unrelated.exists(),
                "first-pass layout must match the pre-upgrade publisher"
            );
        }
    }
}

#[tokio::test]
async fn promotion_reports_a_missing_staged_tip() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let source = tmp.path().join(".committed/transcode/out.mkv");
    let artifact = committed_result(&cp, &source, CommitPlacementIntent::Staged).await;
    tokio::fs::remove_file(&source).await.unwrap();
    let output_dir = Some(tmp.path().join("output"));
    let error = cp
        .promote_terminal_artifacts(
            output_dir.as_deref(),
            &[artifact.location_id],
            tmp.path(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("out.mkv"),
        "current artifact validation must remain visible: {error}"
    );
    assert!(!tmp.path().join("output").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn promotion_temp_open_refuses_a_benign_symlink_in_both_modes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let target = tmp.path().join("regular");
    let link = tmp.path().join("partial");
    write(&target, b"preserved").await;
    std::os::unix::fs::symlink(&target, &link).unwrap();
    for create in [false, true] {
        assert!(
            open_promotion_temp_file(&link, create).is_err(),
            "temp ownership must reject a symlink before acquiring its referent"
        );
    }
    assert!(remove_existing_promotion_temp(&link).await.is_err());
    assert_eq!(tokio::fs::read(&target).await.unwrap(), b"preserved");
    assert!(
        tokio::fs::symlink_metadata(&link)
            .await
            .unwrap()
            .is_symlink()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn existing_promotion_temp_open_never_creates_a_missing_partial() {
    let tmp = tempfile::TempDir::new().unwrap();
    let partial = tmp.path().join("missing.partial");
    assert_eq!(
        open_promotion_temp_file(&partial, false)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    remove_existing_promotion_temp(&partial).await.unwrap();
    assert!(!partial.exists(), "cleanup cannot allocate a new partial");
}

#[tokio::test]
async fn scoped_promotion_preserves_source_io_error_classification() {
    use voom_store::repo::media::artifacts::CommitPlacementIntent;
    let (cp, _db, tmp) = placement_fixture().await;
    let parent = tmp.path().join(".committed/transcode/nested");
    let path = parent.join("out.mkv");
    tokio::fs::create_dir_all(&parent).await.unwrap();
    let artifact = committed_result(&cp, &path, CommitPlacementIntent::Staged).await;
    tokio::fs::remove_file(&path).await.unwrap();
    tokio::fs::remove_dir_all(&parent).await.unwrap();
    write(&parent, b"ordinary non-directory ancestor").await;

    let (result, _) = promote_scoped(&cp, tmp.path(), &artifact).await;
    assert_eq!(
        result.unwrap_err().error_code(),
        voom_core::ErrorCode::ArtifactUnavailable,
        "an inspection I/O failure remains an unavailable source, not invalid configuration"
    );
    assert!(!tmp.path().join("output/out.mkv").exists());
}

/// A result with ticket numbers in its name, made from `library/<original>`.
async fn converted(cp: &ControlPlane, tmp: &Path, original: &str) -> (WorkingDirArtifact, PathBuf) {
    let library = tmp.join("library");
    tokio::fs::create_dir_all(&library).await.unwrap();
    let source = recordless_result(cp, &library.join(original)).await;
    let result = tmp.join(format!(
        ".committed/transcode/t9-t4-{original}.slow.hevc.mkv"
    ));
    (derived_result(cp, &source, &result).await, result)
}

#[tokio::test]
async fn a_converted_file_gets_the_title_of_its_original() {
    let (cp, _db, tmp) = placement_fixture().await;
    let (result, _) = converted(&cp, tmp.path(), "Film No. 2 (2010) x264.mp4").await;

    promote_scoped(&cp, tmp.path(), &result).await.0.unwrap();

    let delivered = tmp.path().join("output/library/Film No. 2 (2010) x264.mkv");
    assert_eq!(
        tokio::fs::read(&delivered).await.unwrap(),
        b"terminal bytes"
    );
    assert_eq!(
        locator_of(&cp, result.location_id).await,
        voom_store::test_support::test_relative_locator(&delivered.display().to_string()).as_str()
    );
}

#[tokio::test]
async fn a_taken_title_gets_a_number_and_an_interrupted_delivery_is_found_again() {
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output/library");
    tokio::fs::create_dir_all(&output).await.unwrap();
    write(&output.join("Film.mkv"), b"another film").await;
    write(&output.join("Film.2.mkv"), b"terminal bytes").await;
    let (result, _) = converted(&cp, tmp.path(), "Film.mp4").await;

    promote_scoped(&cp, tmp.path(), &result).await.0.unwrap();

    assert!(
        locator_of(&cp, result.location_id)
            .await
            .ends_with("/Film.2.mkv")
    );
    assert_eq!(
        tokio::fs::read(output.join("Film.mkv")).await.unwrap(),
        b"another film"
    );
    assert_eq!(std::fs::read_dir(&output).unwrap().count(), 2);
}

/// The other film was copying to the same name, was faster, and left this name taken.
#[tokio::test]
async fn an_interrupted_copy_is_removed_when_the_result_gets_another_number() {
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output/library");
    tokio::fs::create_dir_all(&output).await.unwrap();
    let (result, _) = converted(&cp, tmp.path(), "Film.mp4").await;
    let partial = copy_temp_path(&output.join("Film.mkv"), result.location_id);
    write(&partial, b"termi").await;
    write(&output.join("Film.mkv"), b"another film").await;

    promote_scoped(&cp, tmp.path(), &result).await.0.unwrap();

    assert!(output.join("Film.2.mkv").exists());
    assert!(!partial.exists());
}

/// The interruption came after the copy got its title and before its temporary name was removed.
#[tokio::test]
async fn a_delivery_interrupted_before_its_temporary_name_was_removed_is_finished() {
    for delivered_as in ["Film.mkv", "Film.2.mkv"] {
        let (cp, _db, tmp) = placement_fixture().await;
        let output = tmp.path().join("output/library");
        tokio::fs::create_dir_all(&output).await.unwrap();
        let (result, _) = converted(&cp, tmp.path(), "Film.mp4").await;
        let partial = copy_temp_path(&output.join("Film.mkv"), result.location_id);
        write(&partial, b"terminal bytes").await;
        tokio::fs::hard_link(&partial, output.join(delivered_as))
            .await
            .unwrap();

        promote_scoped(&cp, tmp.path(), &result).await.0.unwrap();

        assert!(
            locator_of(&cp, result.location_id)
                .await
                .ends_with("/Film.mkv")
        );
        assert!(!partial.exists(), "{delivered_as}");
        for name in [delivered_as, "Film.mkv"] {
            let bytes = tokio::fs::read(output.join(name)).await.unwrap();
            assert_eq!(bytes, b"terminal bytes");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_or_a_folder_takes_a_title() {
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output/library");
    tokio::fs::create_dir_all(output.join("Film.mkv"))
        .await
        .unwrap();
    std::os::unix::fs::symlink("missing", output.join("Film.2.mkv")).unwrap();
    write(&tmp.path().join("elsewhere"), b"terminal bytes").await;
    std::os::unix::fs::symlink(tmp.path().join("elsewhere"), output.join("Film.3.mkv")).unwrap();
    let (result, _) = converted(&cp, tmp.path(), "Film.mp4").await;

    promote_scoped(&cp, tmp.path(), &result).await.0.unwrap();

    assert!(
        locator_of(&cp, result.location_id)
            .await
            .ends_with("/Film.4.mkv")
    );
}

#[tokio::test]
async fn a_delivered_file_is_not_taken_for_an_interrupted_delivery_of_another() {
    let (cp, _db, tmp) = placement_fixture().await;
    let (first, _) = converted(&cp, tmp.path(), "Film.mp4").await;
    let (second, _) = converted(&cp, tmp.path(), "Film.avi").await;

    // Both results have the same bytes.
    promote_scoped(&cp, tmp.path(), &first).await.0.unwrap();
    promote_scoped(&cp, tmp.path(), &second).await.0.unwrap();

    assert!(
        locator_of(&cp, first.location_id)
            .await
            .ends_with("/Film.mkv")
    );
    assert!(
        locator_of(&cp, second.location_id)
            .await
            .ends_with("/Film.2.mkv")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_with_one_title_that_finish_together_get_different_names() {
    let (cp, _db, tmp) = placement_fixture().await;
    let output = tmp.path().join("output");
    let mut results = Vec::new();
    for ending in ["mp4", "avi", "mov", "ts"] {
        let (result, path) = converted(&cp, tmp.path(), &format!("Film.{ending}")).await;
        write(&path, ending.as_bytes()).await;
        results.push((ending, result, path));
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(results.len()));
    let mut deliveries = tokio::task::JoinSet::new();
    for (ending, result, path) in results {
        let (cp, output, start) = (cp.clone(), output.clone(), start.clone());
        deliveries.spawn(async move {
            let title = Some(OsStr::new("Film"));
            start.wait().await;
            cp.promote_artifact(&result, &path, &output, None, title)
                .await
                .unwrap();
            let locator = locator_of(&cp, result.location_id).await;
            let name = locator.rsplit('/').next().unwrap().to_owned();
            let delivered = tokio::fs::read(output.join(&name)).await.unwrap();
            assert_eq!(delivered, ending.as_bytes());
            name
        });
    }

    let mut names = deliveries.join_all().await;

    names.sort();
    assert_eq!(
        names,
        ["Film.2.mkv", "Film.3.mkv", "Film.4.mkv", "Film.mkv"]
    );
}
