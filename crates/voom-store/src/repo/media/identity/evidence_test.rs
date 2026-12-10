use super::super::identity_test_support::*;
use super::super::*;
use super::*;
use crate::repo::policy::policies::{NewPolicyDocumentVersion, SqlitePolicyRepo};
use crate::repo::policy::policy_inputs::SqlitePolicyInputRepo;
use crate::test_support::{IdentityRepoTestExt as _, T0};
use serde_json::json;
use time::Duration;
use voom_core::PolicyVersionId;

#[tokio::test]
async fn record_and_get_identity_evidence() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let evidence = repo
        .record_identity_evidence_in_tx(
            &mut tx,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: Some("/srv/files/foo.mkv".to_owned()),
                provider: "test".to_owned(),
                provider_version: "1".to_owned(),
                confidence: 0.5,
                provenance: json!({"reason": "test"}),
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let got = repo
        .get_identity_evidence(evidence.id)
        .await
        .unwrap()
        .unwrap();
    assert!((got.confidence - 0.5).abs() < f64::EPSILON);
    assert!(got.accepted_at.is_none());
}

#[tokio::test]
async fn accept_then_re_accept_returns_conflict() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let evidence = repo
        .record_identity_evidence_in_tx(
            &mut tx,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "1".to_owned(),
                confidence: 0.8,
                provenance: json!({}),
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    let accepted = repo
        .accept_identity_evidence_in_tx(
            &mut tx,
            evidence.id,
            Some("alice".to_owned()),
            T0 + Duration::seconds(1),
            AcceptedPin {
                file_version_ids: Some(json!([])),
                hashes: None,
                locations: None,
                ..AcceptedPin::default()
            },
        )
        .await
        .unwrap();
    assert!(accepted.accepted_at.is_some());
    assert_eq!(accepted.accepted_user_id.as_deref(), Some("alice"));
    // Re-acceptance must Conflict (accepted_at is non-null).
    let err = repo
        .accept_identity_evidence_in_tx(
            &mut tx,
            evidence.id,
            None,
            T0 + Duration::seconds(2),
            AcceptedPin::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn accept_rejects_superseded_evidence() {
    // A superseded row leaves accepted_at NULL on the old row; the accept
    // UPDATE must not match it, so a stale UI / retried operator action
    // cannot stamp acceptance on an obsolete assertion.
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let old = repo
        .record_identity_evidence_in_tx(
            &mut tx,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "1".to_owned(),
                confidence: 0.4,
                provenance: json!({}),
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    let _new = repo
        .supersede_identity_evidence_in_tx(
            &mut tx,
            old.id,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "2".to_owned(),
                confidence: 0.9,
                provenance: json!({}),
                observed_at: T0 + Duration::seconds(5),
            },
            T0 + Duration::seconds(5),
        )
        .await
        .unwrap();
    // Attempting to accept the now-superseded original must Conflict.
    let err = repo
        .accept_identity_evidence_in_tx(
            &mut tx,
            old.id,
            Some("operator".to_owned()),
            T0 + Duration::seconds(6),
            AcceptedPin::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn accept_rejects_policy_input_set_id_as_policy_version_id() {
    let (repo, _tmp) = fresh().await;
    let policy_inputs = SqlitePolicyInputRepo::new(repo.pool.clone().into());
    let input_set = policy_inputs
        .create_input_set(
            voom_policy::load_fixture(voom_policy::FixtureName::SyntheticCompliantBaseline)
                .unwrap(),
        )
        .await
        .unwrap();
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let evidence = repo
        .record_identity_evidence_in_tx(
            &mut tx,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "1".to_owned(),
                confidence: 0.8,
                provenance: json!({}),
                observed_at: T0,
            },
        )
        .await
        .unwrap();

    let err = repo
        .accept_identity_evidence_in_tx(
            &mut tx,
            evidence.id,
            Some("operator".to_owned()),
            T0 + Duration::seconds(1),
            AcceptedPin {
                policy_version_id: Some(PolicyVersionId(input_set.id.0)),
                ..AcceptedPin::default()
            },
        )
        .await
        .unwrap_err();

    assert_eq!(err.code(), "POLICY_VALIDATION_ERROR");
    tx.commit().await.unwrap();
    let reloaded = repo
        .get_identity_evidence(evidence.id)
        .await
        .unwrap()
        .unwrap();
    assert!(reloaded.accepted_policy_id.is_none());
    assert!(reloaded.accepted_at.is_none());
}

#[tokio::test]
async fn accept_stamps_real_policy_version_id() {
    let (repo, _tmp) = fresh().await;
    let policies = SqlitePolicyRepo::new(repo.pool.clone().into());
    let created = policies
        .create_document_with_version(NewPolicyDocumentVersion {
            slug: "identity-policy".to_owned(),
            display_name: None,
            source_text: "policy \"identity-policy\" { phase a {} }".to_owned(),
            created_at: T0,
        })
        .await
        .unwrap();
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let evidence = repo
        .record_identity_evidence_in_tx(
            &mut tx,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "1".to_owned(),
                confidence: 0.8,
                provenance: json!({}),
                observed_at: T0,
            },
        )
        .await
        .unwrap();

    let accepted = repo
        .accept_identity_evidence_in_tx(
            &mut tx,
            evidence.id,
            Some("operator".to_owned()),
            T0 + Duration::seconds(1),
            AcceptedPin {
                policy_version_id: Some(created.version.id),
                ..AcceptedPin::default()
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let reloaded = repo
        .get_identity_evidence(evidence.id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(accepted.accepted_policy_id, Some(created.version.id.0));
    assert_eq!(reloaded.accepted_policy_id, Some(created.version.id.0));
}

#[tokio::test]
async fn supersede_inserts_new_row_and_marks_old() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let old = repo
        .record_identity_evidence_in_tx(
            &mut tx,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "1".to_owned(),
                confidence: 0.4,
                provenance: json!({}),
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    let new = repo
        .supersede_identity_evidence_in_tx(
            &mut tx,
            old.id,
            NewIdentityEvidence {
                target_type: IdentityEvidenceTarget::FileAsset,
                target_id: asset.id.0,
                assertion_type: voom_events::AssertionKind::PathRuleMatch,
                candidate_id: None,
                candidate_value: None,
                provider: "test".to_owned(),
                provider_version: "2".to_owned(),
                confidence: 0.9,
                provenance: json!({"why": "better signal"}),
                observed_at: T0 + Duration::seconds(5),
            },
            T0 + Duration::seconds(5),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let old_after = repo.get_identity_evidence(old.id).await.unwrap().unwrap();
    assert_eq!(old_after.superseded_by_id, Some(new.id));
    assert!(old_after.superseded_at.is_some());
    let live = repo
        .list_live_identity_evidence_by_target(IdentityEvidenceTarget::FileAsset, asset.id.0)
        .await
        .unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, new.id);
}
