#![expect(
    clippy::panic_in_result_fn,
    reason = "propagate fixture errors with ? and show both values on assertion failure"
)]

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use voom_core::VoomError;
use voom_store::repo::execution::tickets::{SqliteTicketRepo, TicketState};
use voom_store::test_support::{T0, TicketBuilder, fresh_initialized_pool_at, sqlite_url_for};
use voom_test_support::TempDatabase;

#[tokio::test]
#[ignore = "requires the capped tmpfs from just test-enospc"]
async fn promotion() -> Result<(), Box<dyn std::error::Error>> {
    let volume = std::env::var("VOOM_ENOSPC_ROOT")?;
    // A valid SQLite URL can resolve to non-UTF-8 bytes on the Linux volume.
    let root = tempfile::tempdir_in(&volume)?;
    let storage = root.path().join(std::ffi::OsStr::from_bytes(b"db-\xff"));
    let alias = root.path().join("data");
    std::fs::create_dir(&storage)?;
    std::os::unix::fs::symlink(storage, &alias)?;
    let db = TempDatabase::new_in(alias)?;
    let pool = fresh_initialized_pool_at(db.path()).await?;
    let tickets = SqliteTicketRepo::new(pool.clone().into());
    let ticket = TicketBuilder::new().build(&tickets).await?;
    // Keep only one slot available so a healthy connection cannot hide a poisoned one.
    let mut held = Vec::new();
    for _ in 1..pool.options().get_max_connections() {
        held.push(pool.acquire().await?);
    }
    // Reusing old WAL frames would let the promotion commit without growing the file.
    let checkpoint: (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(&pool)
        .await?;
    assert_eq!(checkpoint, (0, 0, 0));

    let mut filler = tempfile::NamedTempFile::new_in(&volume)?;
    let Err(full) = filler.write_all(&vec![0; 16 * 1024 * 1024]) else {
        return Err("filler fit on capped volume".into());
    };
    assert_eq!(full.kind(), std::io::ErrorKind::StorageFull);
    let now = T0 + time::Duration::seconds(1);
    let failure = tickets.mark_ready_if_unblocked(ticket.id, now).await;
    let Err(VoomError::Database {
        message,
        source: Some(source),
    }) = failure
    else {
        return Err(format!("expected a database error on promotion, got {failure:?}").into());
    };
    let Some(sqlx::Error::Database(error)) = source.downcast_ref::<sqlx::Error>() else {
        return Err(format!("expected SQLite failure, got {source:?}").into());
    };
    assert!(message.starts_with("commit:"), "{message}");
    assert_eq!(error.code().as_deref(), Some("13"), "SQLITE_FULL");

    let pending = tickets.get(ticket.id).await?.ok_or("lost pending ticket")?;
    assert_eq!(pending.state, TicketState::Pending);
    assert_eq!(pending.epoch, ticket.epoch);
    assert_eq!(pending.state_changed_at, ticket.state_changed_at);
    assert_eq!(pending.attempt, ticket.attempt);
    filler.close()?;

    let promoted = tickets.mark_ready_if_unblocked(ticket.id, now).await?;
    assert_eq!(promoted.len(), 1);
    drop(held);
    pool.close().await;
    let reopened = voom_store::connect(&sqlite_url_for(db.path())).await?;
    let tickets = SqliteTicketRepo::new(reopened.clone().into());
    let ready = tickets
        .get(ticket.id)
        .await?
        .ok_or("lost promoted ticket")?;
    assert_eq!(ready.state, TicketState::Ready);
    assert_eq!(ready.epoch, ticket.epoch + 1);
    assert_eq!(ready.state_changed_at, now);
    reopened.close().await;
    Ok(())
}
