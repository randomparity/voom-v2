use serde_json::json;

use super::*;

#[tokio::test]
async fn records_are_listed_for_the_asked_versions_newest_first() {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool: StorePool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap()
        .into();
    let repo = SqliteKeptOriginalRepo::new(pool.clone());
    let record = |version, ticket| KeptOriginalRecord {
        file_version_id: FileVersionId(version),
        settings: json!({"container": "mkv"}),
        kept: json!({"reason": "over_size_limit"}),
        ticket_id: TicketId(ticket),
        created_at: OffsetDateTime::UNIX_EPOCH,
    };
    let rows = [record(1, 10), record(2, 11), record(1, 12), record(3, 13)];
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();
    for row in &rows {
        repo.record_in_tx(&mut tx, row).await.unwrap();
    }
    tx.commit().await.unwrap();

    let found = repo
        .list_for_file_versions(&[FileVersionId(1), FileVersionId(3)], None)
        .await
        .unwrap();

    assert_eq!(found, [record(3, 13), record(1, 12), record(1, 10)]);
    assert_eq!(repo.list_for_file_versions(&[], None).await.unwrap(), []);
}
