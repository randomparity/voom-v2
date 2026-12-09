use super::identity_test_support::*;
use super::*;

#[tokio::test]
async fn repository_capabilities_are_object_safe() {
    let (repo, _tmp) = fresh().await;
    let _: &dyn IngestRepo = &repo;
    let _: &dyn MediaWorkRepo = &repo;
    let _: &dyn MediaVariantRepo = &repo;
    let _: &dyn FileAssetRepo = &repo;
    let _: &dyn FileVersionRepo = &repo;
    let _: &dyn FileLocationRepo = &repo;
    let _: &dyn IdentityEvidenceRepo = &repo;
    let _: &dyn MediaSnapshotRepo = &repo;
}
