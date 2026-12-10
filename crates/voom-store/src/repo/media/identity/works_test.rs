use super::super::identity_test_support::*;
use super::super::*;
use super::*;
use crate::test_support::{IdentityRepoTestExt as _, T0};

#[tokio::test]
async fn create_and_get_media_work() {
    let (repo, _tmp) = fresh().await;
    let mw = repo
        .create_media_work(NewMediaWork {
            kind: MediaWorkKind::Movie,
            display_title: "Solaris".to_owned(),
            provisional: true,
            created_at: T0,
        })
        .await
        .unwrap();
    assert_eq!(mw.epoch, 0);
    let got = repo.get_media_work(mw.id).await.unwrap().unwrap();
    assert_eq!(got.display_title, "Solaris");
    assert_eq!(got.kind, MediaWorkKind::Movie);
    assert!(got.provisional);
}

#[tokio::test]
async fn update_media_work_provisional_bumps_epoch_and_gate_on_stale_epoch() {
    let (repo, _tmp) = fresh().await;
    let mw = repo
        .create_media_work(NewMediaWork {
            kind: MediaWorkKind::Movie,
            display_title: "X".to_owned(),
            provisional: true,
            created_at: T0,
        })
        .await
        .unwrap();
    // Happy path: epoch 0 → 1.
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let updated = repo
        .update_media_work_provisional_in_tx(&mut tx, mw.id, false, 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!updated.provisional);
    assert_eq!(updated.epoch, 1);
    // Stale epoch → Conflict.
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .update_media_work_provisional_in_tx(&mut tx, mw.id, true, 0)
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}
