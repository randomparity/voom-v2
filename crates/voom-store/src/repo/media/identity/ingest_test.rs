use super::super::identity_test_support::*;
use super::super::*;
use super::*;
use crate::test_support::{IdentityRepoTestExt as _, T0};
use time::Duration;

#[tokio::test]
async fn discovered_file_with_no_alias_proof_creates_new_asset() {
    let (repo, _tmp) = fresh().await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let outcome = repo
        .record_discovered_file_in_tx(
            &mut tx,
            DiscoveredFile {
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/files/movie.mkv",
                ),
                content_hash: "hash-1".to_owned(),
                size_bytes: 1024,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let IngestOutcome::NewFileAsset {
        hash_match_evidence,
        path_rule_evidence,
        ..
    } = outcome
    else {
        panic!("expected NewFileAsset");
    };
    assert!(
        hash_match_evidence.is_none(),
        "no prior hash → no hash-match evidence"
    );
    assert!(
        path_rule_evidence.is_none(),
        "no alias proof supplied → no path_rule evidence"
    );
}

#[tokio::test]
async fn discovered_file_hash_match_stamps_evidence_against_existing_asset() {
    // Spec §8.7: a hash match writes an evidence row "against the
    // existing FileAsset referencing the new FileVersion". The row's
    // target is the *existing* asset (so the existing logical asset
    // accumulates candidates), and the candidate id is the *new*
    // FileVersion (the bytes that just arrived). Hash matches never
    // collapse identity — there are two distinct FileAssets after this
    // call.
    let (repo, _tmp) = fresh().await;
    // First file: creates asset A with version V_A under hash "h-dup".
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let first = repo
        .record_discovered_file_in_tx(
            &mut tx,
            DiscoveredFile {
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator("/srv/a.mkv"),
                content_hash: "h-dup".to_owned(),
                size_bytes: 1,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let IngestOutcome::NewFileAsset {
        file_asset_id: existing_asset_id,
        ..
    } = first
    else {
        panic!("expected NewFileAsset on first discovery");
    };
    // Second file: same hash, different path. Creates a SECOND asset
    // (B) with version V_B, then writes hash_match evidence whose
    // target is asset A and whose candidate is V_B.
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let outcome = repo
        .record_discovered_file_in_tx(
            &mut tx,
            DiscoveredFile {
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator("/srv/b.mkv"),
                content_hash: "h-dup".to_owned(),
                size_bytes: 1,
                observed_at: T0 + Duration::seconds(1),
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let IngestOutcome::NewFileAsset {
        file_asset_id: new_asset_id,
        file_version_id: new_version_id,
        hash_match_evidence,
        ..
    } = outcome
    else {
        panic!("expected NewFileAsset on second discovery");
    };
    assert_ne!(
        existing_asset_id, new_asset_id,
        "hash match must NOT collapse identity"
    );
    let ev_id = hash_match_evidence.expect("hash match should be detected");
    // Evidence is on the EXISTING asset, not the new file_version.
    let on_existing_asset = repo
        .list_identity_evidence_by_target(IdentityEvidenceTarget::FileAsset, existing_asset_id.0)
        .await
        .unwrap();
    assert_eq!(on_existing_asset.len(), 1);
    assert_eq!(on_existing_asset[0].id, ev_id);
    assert_eq!(
        on_existing_asset[0].assertion_type,
        voom_events::AssertionKind::HashMatch
    );
    assert_eq!(
        on_existing_asset[0].candidate_id,
        Some(new_version_id.0),
        "candidate is the NEW FileVersion that just arrived"
    );
    // No evidence on the new file_version (the old, wrong target).
    let on_new_version = repo
        .list_identity_evidence_by_target(IdentityEvidenceTarget::FileVersion, new_version_id.0)
        .await
        .unwrap();
    assert!(
        on_new_version.is_empty(),
        "evidence must not be on the new FileVersion"
    );
}

#[tokio::test]
async fn reconcile_rename_rejects_when_prior_path_not_missing() {
    let (repo, _tmp) = fresh().await;
    // Seed a location with a local proof.
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let outcome = repo
        .record_discovered_file_in_tx(
            &mut tx,
            DiscoveredFile {
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/old.mkv",
                ),
                content_hash: "h".to_owned(),
                size_bytes: 1,
                observed_at: T0,
                proof: Some(LocationProof::LocalFileIdGeneration {
                    file_id: 42,
                    generation: 1,
                }),
            },
            None,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let IngestOutcome::NewFileAsset {
        file_location_id, ..
    } = outcome
    else {
        panic!("expected NewFileAsset");
    };
    let err = repo
        .reconcile_rename(
            RenameProof::LocalFileIdGeneration {
                prior_location_id: file_location_id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/new.mkv",
                ),
                file_id: 42,
                generation: 1,
                prior_path_missing: false,
            },
            ObservedBytes {
                content_hash: "h".to_owned(),
                size_bytes: 1,
            },
            T0 + Duration::seconds(5),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
    // Prior location must still be live.
    let live = repo
        .list_live_file_locations_by_version(outcome_file_version_id(&outcome))
        .await
        .unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, file_location_id);
}

fn outcome_file_version_id(o: &IngestOutcome) -> FileVersionId {
    match *o {
        IngestOutcome::NewFileAsset {
            file_version_id, ..
        }
        | IngestOutcome::AliasAttached {
            file_version_id, ..
        } => file_version_id,
    }
}
