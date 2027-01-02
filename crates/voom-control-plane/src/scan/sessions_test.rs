use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use secrecy::SecretString;
use serde_json::json;
use sqlx::ConnectOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use time::{Duration, OffsetDateTime};
use tokio::sync::Notify;
use voom_core::{
    ArtifactAccessMode, ErrorCode, LibraryId, NodeId, NodeIncarnationId, OperationKind,
    ProviderLocator, ProviderRelativeLocator, ScanSessionId, ScanSessionStatus, ScanTerminalReason,
    StorageProviderKind, StorageRootId, WorkerId, WorkerReadiness, clock_test_support::ManualClock,
    rng_test_support::FrozenRng,
};
use voom_events::EventKind;
use voom_store::repo::execution::leases::{Lease, NewLease};
use voom_store::repo::execution::nodes::NodeKind;
use voom_store::repo::execution::remote_idempotency::RemoteMutationReplay;
use voom_store::repo::library::libraries::{LibraryMediaKind, NewLibrary};
use voom_store::repo::library::library_roots::{
    HiddenFilePolicy, LibraryScanMode, NewLibraryRoot, SymlinkPolicy,
};
use voom_store::repo::scan::sessions::{ScanObservation, ScanSession};
use voom_store::test_support::with_check_constraints_disabled;

use super::{
    RemoteScanBatchInput, RemoteScanBatchOutcome, RemoteScanCompleteInput,
    RemoteScanCompleteOutcome, RemoteScanFailInput, RemoteScanInspectInput,
    RemoteScanReconciliationInput, RemoteScanStartInput, RemoteScanStartOutcome,
    RemoteScanTerminalOutcome,
};
use crate::cases::execution::remote_execution::{
    RemoteActivateInput, RemoteWorkerDeclaration, RemoteWorkerReadinessInput,
};
use crate::cases::workers::nodes::RegisterNodeInput;
use crate::scan::run::ScanRunOutcome;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const INCARNATION: &str = "0123456789abcdef0123456789abcdef";

struct Fixture {
    cp: crate::ControlPlane,
    clock: Arc<ManualClock>,
    token: SecretString,
    node_id: NodeId,
    incarnation_id: NodeIncarnationId,
    root_id: StorageRootId,
    database: voom_test_support::TempDatabase,
}

struct ReconciliationFence {
    cp: crate::ControlPlane,
    barrier_pool: sqlx::SqlitePool,
    armed: Arc<AtomicBool>,
    releases: Arc<AtomicUsize>,
    fenced: Arc<Notify>,
}

#[derive(Debug, Clone, Copy)]
enum RootCase {
    LibraryDisabled,
    Unavailable,
    Unassigned,
    Retired,
    OwnerRetired,
}

#[derive(Debug, Clone, Copy)]
enum RollbackTrigger {
    ReplayCompletion,
    SessionUpdate,
    ObservationInsert,
    BatchEvent,
}

#[derive(Debug, Clone, Copy)]
enum TerminalRollbackTrigger {
    EventInsert,
    ReplayCompletion,
    SessionUpdate,
}

#[derive(Debug, Clone, Copy)]
enum CancelRollbackTrigger {
    EventInsert,
    SessionUpdate,
}

#[derive(Debug, Clone, Copy)]
enum CompleteRollbackTrigger {
    LocationUpdate,
    SessionUpdate,
    EventInsert,
    ReplayCompletion,
}

#[derive(Debug, Clone, Copy)]
enum StartRootFence {
    EpochDrift,
    Unavailable,
}

#[derive(Debug, Clone, Copy)]
enum BatchLinkCorruption {
    MissingPredecessor,
    PredecessorCumulative,
}

#[derive(Debug)]
struct LifecycleSnapshot {
    session: ScanSession,
    observations: i64,
    events: i64,
    replays: i64,
    routing: (i64, i64),
    reconciliation_pointer: Option<i64>,
}

#[tokio::test]
async fn request_initializes_deadline_and_emits_only_a_session_fact() {
    let fixture = fixture().await;
    let before = routing_counts(&fixture.cp).await;

    let session = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap();

    assert_eq!(session.status, ScanSessionStatus::Requested);
    assert_eq!(session.owner_node_id, fixture.node_id);
    assert_eq!(session.progress_deadline_at, T0 + Duration::seconds(30));
    assert_eq!(routing_counts(&fixture.cp).await, before);
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionRequested).await,
        1
    );
}

#[tokio::test]
async fn request_samples_clock_after_acquiring_the_writer_lock() {
    let fixture = fixture().await;
    // Hold the write lock so the call under test contends. Raw here,
    // as in voom-store's tests: this reserves the lock without
    // writing, which no production opener describes.
    let holding_tx = fixture
        .cp
        .pool_for_test()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    let waiting_cp = fixture.cp.clone();
    let root_id = fixture.root_id;
    let waiting = tokio::spawn(async move { waiting_cp.request_scan_session(root_id, 30).await });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fixture.clock.advance(Duration::seconds(5));
    holding_tx.commit().await.unwrap();

    let requested = waiting.await.unwrap().unwrap();

    assert_eq!(requested.requested_at, T0 + Duration::seconds(5));
    assert_eq!(requested.progress_deadline_at, T0 + Duration::seconds(35));
}

#[tokio::test]
async fn request_rejects_missing_disabled_and_active_root_without_side_effects() {
    let fixture = fixture().await;
    let missing = fixture
        .cp
        .request_scan_session(StorageRootId(4_242), 30)
        .await
        .unwrap_err();
    assert_eq!(missing.error_code(), ErrorCode::NotFound);

    fixture
        .cp
        .set_library_root_enabled(fixture.root_id, false)
        .await
        .unwrap();
    let disabled = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap_err();
    assert_eq!(disabled.error_code(), ErrorCode::ConfigInvalid);
    fixture
        .cp
        .set_library_root_enabled(fixture.root_id, true)
        .await
        .unwrap();

    let first = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap();
    let conflict = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap_err();
    assert_eq!(conflict.error_code(), ErrorCode::Conflict);
    assert!(conflict.to_string().contains(&first.id.to_string()));
    assert_eq!(session_count(&fixture.cp).await, 1);
}

#[tokio::test]
async fn request_fails_closed_for_every_unavailable_or_corrupt_root_shape() {
    for root_case in [
        RootCase::LibraryDisabled,
        RootCase::Unavailable,
        RootCase::Unassigned,
        RootCase::Retired,
        RootCase::OwnerRetired,
    ] {
        let fixture = fixture().await;
        apply_root_case(&fixture, root_case).await;
        let error = fixture
            .cp
            .request_scan_session(fixture.root_id, 30)
            .await
            .unwrap_err();
        assert_eq!(
            error.error_code(),
            ErrorCode::ConfigInvalid,
            "{root_case:?}"
        );
        assert_eq!(session_count(&fixture.cp).await, 0, "{root_case:?}");
    }

    let fixture = fixture().await;
    corrupt_root_epoch(&fixture.cp, fixture.root_id).await;
    let corrupt = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap_err();
    assert_eq!(corrupt.error_code(), ErrorCode::DbUnreachable);
    assert_eq!(session_count(&fixture.cp).await, 0);
}

#[tokio::test]
async fn request_recovers_expired_session_before_creating_its_successor() {
    let fixture = fixture().await;
    let expired = fixture
        .cp
        .request_scan_session(fixture.root_id, 10)
        .await
        .unwrap();
    fixture.clock.advance(Duration::seconds(10));

    let successor = fixture
        .cp
        .request_scan_session(fixture.root_id, 10)
        .await
        .unwrap();

    assert_ne!(expired.id, successor.id);
    assert_eq!(
        fixture.cp.scan_session(expired.id).await.unwrap().status,
        ScanSessionStatus::Stale
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        1
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionRequested).await,
        2
    );
}

#[tokio::test]
async fn failed_request_still_commits_the_expired_session_transition() {
    let fixture = fixture().await;
    let expired = fixture
        .cp
        .request_scan_session(fixture.root_id, 10)
        .await
        .unwrap();
    fixture.clock.advance(Duration::seconds(10));
    fixture
        .cp
        .set_library_root_enabled(fixture.root_id, false)
        .await
        .unwrap();

    let error = fixture
        .cp
        .request_scan_session(fixture.root_id, 10)
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::ConfigInvalid);
    assert_eq!(
        fixture.cp.scan_session(expired.id).await.unwrap().status,
        ScanSessionStatus::Stale
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        1
    );
}

#[tokio::test]
async fn start_binds_authority_captures_high_water_and_replays_exactly() {
    let fixture = fixture().await;
    let location_id = seed_rooted_location(&fixture.cp, fixture.root_id, "old.mkv").await;
    let session = request(&fixture).await;
    let input = start_input(&fixture, session.id, "start-key");

    let first = fixture.cp.start_scan_session(input.clone()).await.unwrap();
    fixture.clock.advance(Duration::seconds(30));
    let replay = fixture.cp.start_scan_session(input).await.unwrap();

    assert_eq!(first, replay);
    assert_eq!(first.status, ScanSessionStatus::Running);
    assert_eq!(first.owner_incarnation_id, fixture.incarnation_id);
    assert_eq!(
        first.location_high_watermark_id.map(|id| id.0),
        Some(location_id)
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStarted).await,
        1
    );
    assert_eq!(
        fixture.cp.scan_session(session.id).await.unwrap().status,
        ScanSessionStatus::Running
    );
    assert_eq!(completed_replay_count(&fixture.cp).await, 2);
}

#[tokio::test]
async fn start_rejects_bad_credentials_before_revealing_the_session() {
    let fixture = fixture().await;
    let mut input = start_input(&fixture, ScanSessionId(u64::MAX), "bad-auth");
    input.token = SecretString::from("wrong-token".to_owned());

    let error = fixture.cp.start_scan_session(input).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Unauthorized);
    assert_eq!(completed_replay_count(&fixture.cp).await, 1);
}

#[tokio::test]
async fn start_rejects_non_current_incarnation_before_session_or_replay_effects() {
    let fixture = fixture().await;
    let requested = request(&fixture).await;
    let before = lifecycle_snapshot(&fixture, requested.id).await;
    let mut input = start_input(&fixture, requested.id, "non-current-incarnation");
    input.incarnation_id = "fedcba9876543210fedcba9876543210".parse().unwrap();

    let error = fixture.cp.start_scan_session(input).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert_lifecycle_unchanged(&fixture, requested.id, &before).await;
    assert_eq!(
        replay_rows_for_key(&fixture.cp, "non-current-incarnation").await,
        0
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStarted).await,
        0
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        0
    );
}

#[tokio::test]
async fn start_epoch_drift_persists_only_the_stale_conflict_replay() {
    assert_start_root_fence(StartRootFence::EpochDrift).await;
}

#[tokio::test]
async fn start_unavailable_root_persists_only_the_stale_conflict_replay() {
    assert_start_root_fence(StartRootFence::Unavailable).await;
}

#[tokio::test]
async fn exact_batch_replays_precede_deadline_and_new_batch_persists_stale_once() {
    let fixture = fixture().await;
    let session = running_session(&fixture, 10).await;
    let first_input = batch_input(&fixture, session.id, 0, "batch-one", 'a');
    let first = fixture
        .cp
        .accept_scan_observation_batch(first_input.clone())
        .await
        .unwrap();
    fixture.clock.advance(Duration::seconds(10));
    let replay = fixture
        .cp
        .accept_scan_observation_batch(first_input)
        .await
        .unwrap();
    let mut ledger_replay = batch_input(&fixture, session.id, 0, "batch-two", 'a');
    ledger_replay.request_hash = "a".repeat(64);
    let replay_by_sequence = fixture
        .cp
        .accept_scan_observation_batch(ledger_replay)
        .await
        .unwrap();

    assert_eq!(first, replay);
    assert_eq!(first, replay_by_sequence);
    let after_replays = fixture.cp.scan_session(session.id).await.unwrap();
    assert_eq!(after_replays.status, ScanSessionStatus::Running);
    assert_eq!(
        after_replays.progress_deadline_at,
        T0 + Duration::seconds(10)
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await,
        1
    );
    let new_error = fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, session.id, 1, "batch-three", 'b'))
        .await
        .unwrap_err();
    assert_eq!(new_error.error_code(), ErrorCode::Conflict);
    let replayed_error = fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, session.id, 1, "batch-three", 'b'))
        .await
        .unwrap_err();
    assert_eq!(replayed_error.error_code(), ErrorCode::Conflict);
    let stored = fixture.cp.scan_session(session.id).await.unwrap();
    assert_eq!(stored.status, ScanSessionStatus::Stale);
    assert_eq!(stored.observation_count, 1);
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        1
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await,
        1
    );
}

#[tokio::test]
async fn scan_session_capacity_replays_the_limit_rejects_crossing_and_preserves_deadline_order() {
    let fixture = fixture().await;
    let session = running_session(&fixture, 10).await;
    seed_capacity_prefix(&fixture.cp, session.id, 99_999).await;
    let last = batch_input(&fixture, session.id, 100, "capacity-last", 'a');
    let accepted = fixture
        .cp
        .accept_scan_observation_batch(last.clone())
        .await
        .unwrap();
    assert_eq!(accepted.cumulative_observation_count, 100_000);
    assert_eq!(
        fixture
            .cp
            .accept_scan_observation_batch(last)
            .await
            .unwrap(),
        accepted
    );

    let before = fixture.cp.scan_session(session.id).await.unwrap();
    let before_events = event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await;
    let crossing = batch_input(&fixture, session.id, 101, "capacity-crossing", 'b');
    let error = fixture
        .cp
        .accept_scan_observation_batch(crossing.clone())
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    let message = error.to_string();
    assert!(message.contains("maximum 100000"));
    assert!(message.contains("current 100000"));
    assert!(message.contains("incoming 1"));
    let replay = fixture
        .cp
        .accept_scan_observation_batch(crossing)
        .await
        .unwrap_err();
    assert_eq!(replay.to_string(), error.to_string());
    assert_eq!(fixture.cp.scan_session(session.id).await.unwrap(), before);
    assert_eq!(observation_count(&fixture.cp, session.id).await, 100_000);
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await,
        before_events
    );
    assert_conflict_replay(&fixture.cp, "capacity-crossing").await;

    assert_expired_capacity_crossing_stales_once(&fixture).await;
}

async fn assert_expired_capacity_crossing_stales_once(fixture: &Fixture) {
    let expired_root = create_root(&fixture.cp, fixture.node_id, "capacity-expired").await;
    let requested = fixture
        .cp
        .request_scan_session(expired_root, 10)
        .await
        .unwrap();
    fixture
        .cp
        .start_scan_session(start_input(fixture, requested.id, "capacity-expired-start"))
        .await
        .unwrap();
    seed_capacity_prefix(&fixture.cp, requested.id, 100_000).await;
    fixture.clock.advance(Duration::seconds(10));
    let expired = batch_input(fixture, requested.id, 100, "capacity-expired-crossing", 'c');
    let stale = fixture
        .cp
        .accept_scan_observation_batch(expired.clone())
        .await
        .unwrap_err();
    assert_eq!(stale.error_code(), ErrorCode::Conflict);
    assert!(stale.to_string().contains("marked stale"));
    assert!(!stale.to_string().contains("maximum 100000"));
    let replayed = fixture
        .cp
        .accept_scan_observation_batch(expired)
        .await
        .unwrap_err();
    assert_eq!(replayed.to_string(), stale.to_string());
    assert_eq!(
        fixture.cp.scan_session(requested.id).await.unwrap().status,
        ScanSessionStatus::Stale
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        1
    );
}

async fn seed_capacity_prefix(
    cp: &crate::ControlPlane,
    session_id: ScanSessionId,
    observation_total: i64,
) {
    let session_id = i64::try_from(session_id.0).unwrap();
    let final_batch_count = observation_total - 99_000;
    sqlx::query("DROP TRIGGER IF EXISTS scan_observation_batches_validate_parent_frontier")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE numbers(value) AS (\
             SELECT 0 UNION ALL SELECT value + 1 FROM numbers WHERE value < 99\
         )\
         INSERT INTO scan_observation_batches (scan_session_id, sequence, previous_sequence, \
             request_hash, observation_count, accepted_at, cumulative_observation_count)\
         SELECT ?, value, CASE WHEN value = 0 THEN NULL ELSE value - 1 END, \
             printf('%064x', value), CASE WHEN value < 99 THEN 1000 ELSE ? END, \
             '1970-01-01T00:00:00Z', \
             CASE WHEN value < 99 THEN (value + 1) * 1000 ELSE ? END \
         FROM numbers ORDER BY value ASC",
    )
    .bind(session_id)
    .bind(final_batch_count)
    .bind(observation_total)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query(
        "WITH RECURSIVE numbers(value) AS (\
             SELECT 0 UNION ALL SELECT value + 1 FROM numbers WHERE value + 1 < ?\
         )\
         INSERT INTO scan_observations (scan_session_id, batch_sequence, ordinal, \
             provider_relative_locator, provider_object_identity, size_bytes, modified_at, \
             stability_started_at, stability_confirmed_at)\
         SELECT ?, value / 1000, value % 1000, 'capacity/' || value, 'object-' || value, 1, \
             '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', \
             '1970-01-01T00:00:00Z' FROM numbers ORDER BY value ASC",
    )
    .bind(observation_total)
    .bind(session_id)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 100, batch_count = 100, \
         observation_count = ? WHERE id = ?",
    )
    .bind(observation_total)
    .bind(session_id)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

#[tokio::test]
async fn corrupt_batch_progress_is_database_and_repair_allows_the_same_key() {
    let fixture = fixture().await;
    let running = running_session(&fixture, 30).await;
    fixture
        .cp
        .accept_scan_observation_batch(batch_input(
            &fixture,
            running.id,
            0,
            "corrupt-progress-baseline",
            'a',
        ))
        .await
        .unwrap();
    let before_events = total_event_count(&fixture.cp).await;
    let session_id = i64::try_from(running.id.0).unwrap();
    with_check_constraints_disabled(fixture.cp.pool_for_test(), move |connection| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE scan_sessions SET next_sequence = 2, batch_count = 1, \
                 observation_count = 1 WHERE id = ?",
            )
            .bind(session_id)
            .execute(connection)
            .await
        })
    })
    .await
    .unwrap();
    let input = batch_input(&fixture, running.id, 1, "repairable-corruption", 'b');

    let incoherent = fixture
        .cp
        .accept_scan_observation_batch(input.clone())
        .await
        .unwrap_err();
    assert!(matches!(incoherent, voom_core::VoomError::Database { .. }));
    assert_eq!(
        replay_rows_for_key(&fixture.cp, "repairable-corruption").await,
        0
    );
    assert_eq!(total_event_count(&fixture.cp).await, before_events);
    assert_eq!(observation_count(&fixture.cp, running.id).await, 1);
    assert_eq!(scan_progress(&fixture.cp, running.id).await, (2, 1, 1));

    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 2, batch_count = 2, \
         observation_count = 2 WHERE id = ?",
    )
    .bind(session_id)
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let missing_ledger = fixture
        .cp
        .accept_scan_observation_batch(input.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        missing_ledger,
        voom_core::VoomError::Database { .. }
    ));
    assert_eq!(
        replay_rows_for_key(&fixture.cp, "repairable-corruption").await,
        0
    );
    assert_eq!(total_event_count(&fixture.cp).await, before_events);
    assert_eq!(observation_count(&fixture.cp, running.id).await, 1);
    assert_eq!(scan_progress(&fixture.cp, running.id).await, (2, 2, 2));

    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 1, batch_count = 1, \
         observation_count = 1 WHERE id = ?",
    )
    .bind(session_id)
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let accepted = fixture
        .cp
        .accept_scan_observation_batch(input)
        .await
        .unwrap();
    assert_eq!(accepted.sequence, 1);
    assert_eq!(accepted.cumulative_observation_count, 2);
    assert_eq!(
        replay_rows_for_key(&fixture.cp, "repairable-corruption").await,
        1
    );
    assert_eq!(total_event_count(&fixture.cp).await, before_events + 1);
    assert_eq!(observation_count(&fixture.cp, running.id).await, 2);
}

#[tokio::test]
async fn public_new_and_replayed_batches_reject_broken_links_without_side_effects() {
    for case in [
        BatchLinkCorruption::MissingPredecessor,
        BatchLinkCorruption::PredecessorCumulative,
    ] {
        assert_public_batch_link_corruption(case).await;
    }
}

async fn assert_public_batch_link_corruption(case: BatchLinkCorruption) {
    let fixture = fixture().await;
    let running = running_session(&fixture, 30).await;
    let first = batch_input(&fixture, running.id, 0, "link-first", 'a');
    let second = batch_input(&fixture, running.id, 1, "link-second", 'b');
    fixture
        .cp
        .accept_scan_observation_batch(first)
        .await
        .unwrap();
    fixture
        .cp
        .accept_scan_observation_batch(second)
        .await
        .unwrap();
    corrupt_public_batch_link(&fixture.cp, running.id, case).await;
    let before = lifecycle_snapshot(&fixture, running.id).await;

    let replay = batch_input(&fixture, running.id, 1, "broken-link-replay", 'b');
    let new = batch_input(&fixture, running.id, 2, "broken-link-new", 'c');
    for input in [replay.clone(), new.clone()] {
        let key = input.idempotency_key.clone();
        let error = fixture
            .cp
            .accept_scan_observation_batch(input)
            .await
            .unwrap_err();
        assert!(matches!(error, voom_core::VoomError::Database { .. }));
        assert_eq!(replay_rows_for_key(&fixture.cp, &key).await, 0);
        assert_lifecycle_unchanged(&fixture, running.id, &before).await;
    }

    repair_public_batch_link(&fixture.cp, running.id, case).await;
    assert_eq!(
        fixture
            .cp
            .accept_scan_observation_batch(replay)
            .await
            .unwrap()
            .sequence,
        1
    );
    assert_eq!(
        fixture
            .cp
            .accept_scan_observation_batch(new)
            .await
            .unwrap()
            .sequence,
        2
    );
}

#[tokio::test]
async fn public_mutations_reject_cross_node_incarnation_but_completed_replay_stays_first() {
    let mutation_fixture = fixture().await;
    let running = running_session(&mutation_fixture, 30).await;
    let other_incarnation = seed_other_scan_incarnation(&mutation_fixture.cp).await;
    corrupt_public_owner_incarnation(&mutation_fixture.cp, running.id, &other_incarnation).await;
    let before = lifecycle_snapshot(&mutation_fixture, running.id).await;

    let batch = batch_input(&mutation_fixture, running.id, 0, "cross-node-batch", 'a');
    let batch_error = mutation_fixture
        .cp
        .accept_scan_observation_batch(batch)
        .await
        .unwrap_err();
    assert!(matches!(batch_error, voom_core::VoomError::Database { .. }));
    let fail_error = mutation_fixture
        .cp
        .fail_scan_session(fail_input(&mutation_fixture, running.id, "cross-node-fail"))
        .await
        .unwrap_err();
    assert!(matches!(fail_error, voom_core::VoomError::Database { .. }));
    let complete_error = mutation_fixture
        .cp
        .complete_scan_session(complete_input(
            &mutation_fixture,
            running.id,
            "cross-node-complete",
            None,
            0,
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        complete_error,
        voom_core::VoomError::Database { .. }
    ));
    for key in ["cross-node-batch", "cross-node-fail", "cross-node-complete"] {
        assert_eq!(replay_rows_for_key(&mutation_fixture.cp, key).await, 0);
    }
    assert_lifecycle_unchanged(&mutation_fixture, running.id, &before).await;

    let replay_fixture = fixture().await;
    let completed = running_session(&replay_fixture, 30).await;
    let input = complete_input(
        &replay_fixture,
        completed.id,
        "completed-before-corruption",
        None,
        0,
    );
    let outcome = replay_fixture
        .cp
        .complete_scan_session(input.clone())
        .await
        .unwrap();
    let other_incarnation = seed_other_scan_incarnation(&replay_fixture.cp).await;
    corrupt_public_owner_incarnation(&replay_fixture.cp, completed.id, &other_incarnation).await;
    assert_eq!(
        replay_fixture
            .cp
            .complete_scan_session(input)
            .await
            .unwrap(),
        outcome
    );
}

async fn seed_other_scan_incarnation(cp: &crate::ControlPlane) -> String {
    let node_id = seed_alternate_owner(cp).await;
    let incarnation = "78787878787878787878787878787878";
    sqlx::query(
        "INSERT INTO node_incarnations \
         (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES (?, ?, 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .bind(incarnation)
    .bind(i64::try_from(node_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    incarnation.to_owned()
}

async fn corrupt_public_owner_incarnation(
    cp: &crate::ControlPlane,
    session_id: ScanSessionId,
    incarnation: &str,
) {
    let mut connection = cp.pool_for_test().acquire().await.unwrap();
    connection.close_on_drop();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE scan_sessions SET owner_incarnation_id = ? WHERE id = ?")
        .bind(incarnation)
        .bind(i64::try_from(session_id.0).unwrap())
        .execute(&mut *connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
}

async fn corrupt_public_batch_link(
    cp: &crate::ControlPlane,
    session_id: ScanSessionId,
    case: BatchLinkCorruption,
) {
    let session_id = i64::try_from(session_id.0).unwrap();
    match case {
        BatchLinkCorruption::MissingPredecessor => {
            sqlx::query("DROP TRIGGER scan_observation_batches_no_delete")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let mut connection = cp.pool_for_test().acquire().await.unwrap();
            connection.close_on_drop();
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *connection)
                .await
                .unwrap();
            sqlx::query(
                "DELETE FROM scan_observation_batches WHERE scan_session_id = ? AND sequence = 0",
            )
            .bind(session_id)
            .execute(&mut *connection)
            .await
            .unwrap();
            connection.close().await.unwrap();
        }
        BatchLinkCorruption::PredecessorCumulative => {
            sqlx::query("DROP TRIGGER scan_observation_batches_no_update")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE scan_observation_batches SET cumulative_observation_count = 2 \
                 WHERE scan_session_id = ? AND sequence = 0",
            )
            .bind(session_id)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
    }
}

async fn repair_public_batch_link(
    cp: &crate::ControlPlane,
    session_id: ScanSessionId,
    case: BatchLinkCorruption,
) {
    let session_id = i64::try_from(session_id.0).unwrap();
    match case {
        BatchLinkCorruption::MissingPredecessor => {
            sqlx::query("DROP TRIGGER IF EXISTS scan_observation_batches_validate_parent_frontier")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO scan_observation_batches (scan_session_id, sequence, \
                 previous_sequence, request_hash, observation_count, accepted_at, \
                 cumulative_observation_count) VALUES (?, 0, NULL, ?, 1, \
                 '1970-01-01T00:00:00Z', 1)",
            )
            .bind(session_id)
            .bind("a".repeat(64))
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
        BatchLinkCorruption::PredecessorCumulative => {
            sqlx::query(
                "UPDATE scan_observation_batches SET cumulative_observation_count = 1 \
                 WHERE scan_session_id = ? AND sequence = 0",
            )
            .bind(session_id)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn deadline_boundary_makes_new_start_failure_and_cancel_stale() {
    let fixture = fixture().await;
    let start_root = fixture.root_id;
    let fail_root = create_root(&fixture.cp, fixture.node_id, "deadline-fail").await;
    let cancel_root = create_root(&fixture.cp, fixture.node_id, "deadline-cancel").await;
    let to_start = fixture
        .cp
        .request_scan_session(start_root, 10)
        .await
        .unwrap();
    let to_fail = fixture
        .cp
        .request_scan_session(fail_root, 10)
        .await
        .unwrap();
    fixture
        .cp
        .start_scan_session(start_input(&fixture, to_fail.id, "deadline-running"))
        .await
        .unwrap();
    let to_cancel = fixture
        .cp
        .request_scan_session(cancel_root, 10)
        .await
        .unwrap();
    fixture.clock.advance(Duration::seconds(10));

    let start_error = fixture
        .cp
        .start_scan_session(start_input(&fixture, to_start.id, "deadline-start"))
        .await
        .unwrap_err();
    let fail_error = fixture
        .cp
        .fail_scan_session(RemoteScanFailInput {
            node_id: fixture.node_id,
            scan_session_id: to_fail.id,
            incarnation_id: fixture.incarnation_id,
            token: fixture.token.clone(),
            idempotency_key: "deadline-fail".to_owned(),
            request_hash: "deadline-fail-route".to_owned(),
            reason: ScanTerminalReason::new("failed at deadline").unwrap(),
        })
        .await
        .unwrap_err();
    let cancel_error = fixture
        .cp
        .cancel_scan_session(
            to_cancel.id,
            ScanTerminalReason::new("cancelled at deadline").unwrap(),
        )
        .await
        .unwrap_err();

    for error in [start_error, fail_error, cancel_error] {
        assert_eq!(error.error_code(), ErrorCode::Conflict);
    }
    for id in [to_start.id, to_fail.id, to_cancel.id] {
        assert_eq!(
            fixture.cp.scan_session(id).await.unwrap().status,
            ScanSessionStatus::Stale
        );
    }
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        3
    );
}

#[tokio::test]
async fn root_epoch_drift_stales_new_batch_without_observations_or_pointer_changes() {
    let fixture = fixture().await;
    let session = running_session(&fixture, 30).await;
    sqlx::query("UPDATE library_roots SET root_epoch = root_epoch + 1 WHERE id = ?")
        .bind(i64::try_from(fixture.root_id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();

    let error = fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, session.id, 0, "epoch-drift", 'c'))
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert_eq!(observation_count(&fixture.cp, session.id).await, 0);
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        None
    );
    assert_eq!(
        fixture.cp.scan_session(session.id).await.unwrap().status,
        ScanSessionStatus::Stale
    );
}

#[tokio::test]
async fn cross_session_idempotency_key_conflicts_before_second_session_effects() {
    let fixture = fixture().await;
    let second_root = create_root(&fixture.cp, fixture.node_id, "two").await;
    let first = running_session(&fixture, 30).await;
    let second_requested = fixture
        .cp
        .request_scan_session(second_root, 30)
        .await
        .unwrap();
    let second = fixture
        .cp
        .start_scan_session(start_input(&fixture, second_requested.id, "start-two"))
        .await
        .unwrap();
    let shared_key = "shared-batch-key";
    fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, first.id, 0, shared_key, 'a'))
        .await
        .unwrap();

    let error = fixture
        .cp
        .accept_scan_observation_batch(batch_input(
            &fixture,
            second.scan_session_id,
            0,
            shared_key,
            'b',
        ))
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert_eq!(
        observation_count(&fixture.cp, second.scan_session_id).await,
        0
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await,
        1
    );
}

#[tokio::test]
async fn failure_and_cancellation_are_terminal_without_reconciliation() {
    let fixture = fixture().await;
    let running = running_session(&fixture, 30).await;
    let fail_input = RemoteScanFailInput {
        node_id: fixture.node_id,
        scan_session_id: running.id,
        incarnation_id: fixture.incarnation_id,
        token: fixture.token.clone(),
        idempotency_key: "fail-key".to_owned(),
        request_hash: "fail-hash".to_owned(),
        reason: ScanTerminalReason::new("scanner failed").unwrap(),
    };
    let failure = fixture
        .cp
        .fail_scan_session(fail_input.clone())
        .await
        .unwrap();
    assert_eq!(failure.status, ScanSessionStatus::Failed);
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionFailed).await,
        1
    );
    sqlx::query("UPDATE library_roots SET root_epoch = root_epoch + 1 WHERE id = ?")
        .bind(i64::try_from(fixture.root_id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(
        fixture.cp.fail_scan_session(fail_input).await.unwrap(),
        failure
    );

    let requested = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap();
    let cancelled = fixture
        .cp
        .cancel_scan_session(
            requested.id,
            ScanTerminalReason::new("operator cancelled").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.status, ScanSessionStatus::Cancelled);
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionCancelled).await,
        1
    );
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        None
    );
}

#[tokio::test]
async fn remote_inspection_requires_current_owner_without_idempotency_rows() {
    let fixture = fixture().await;
    let session = running_session(&fixture, 30).await;
    let before = completed_replay_count(&fixture.cp).await;
    let inspected = fixture
        .cp
        .inspect_remote_scan_session(RemoteScanInspectInput {
            node_id: fixture.node_id,
            scan_session_id: session.id,
            incarnation_id: fixture.incarnation_id,
            token: fixture.token.clone(),
        })
        .await
        .unwrap();
    let page = fixture
        .cp
        .inspect_remote_scan_reconciliation(RemoteScanReconciliationInput {
            auth: RemoteScanInspectInput {
                node_id: fixture.node_id,
                scan_session_id: session.id,
                incarnation_id: fixture.incarnation_id,
                token: fixture.token.clone(),
            },
            after_id: None,
            limit: 50,
        })
        .await
        .unwrap_err();

    assert_eq!(inspected.id, session.id);
    assert_eq!(page.error_code(), ErrorCode::Conflict);
    assert_eq!(completed_replay_count(&fixture.cp).await, before);
}

#[tokio::test]
async fn reconciliation_keeps_authorization_and_evidence_in_one_transaction() {
    let fixture = fixture().await;
    seed_rooted_location(&fixture.cp, fixture.root_id, "fenced-evidence.mkv").await;
    let running = running_session(&fixture, 30).await;
    fixture
        .cp
        .complete_scan_session(complete_input(
            &fixture,
            running.id,
            "complete-fenced-evidence",
            None,
            0,
        ))
        .await
        .unwrap();

    let fence = reconciliation_fence(&fixture).await;
    let fence_completed = fence.fenced.notified();
    fence.armed.store(true, Ordering::SeqCst);

    let page = fence
        .cp
        .inspect_remote_scan_reconciliation(RemoteScanReconciliationInput {
            auth: RemoteScanInspectInput {
                node_id: fixture.node_id,
                scan_session_id: running.id,
                incarnation_id: fixture.incarnation_id,
                token: fixture.token.clone(),
            },
            after_id: None,
            limit: 50,
        })
        .await
        .unwrap();
    let post_request_barrier = fence.barrier_pool.acquire().await.unwrap();
    fence.armed.store(false, Ordering::SeqCst);
    drop(post_request_barrier);
    fence_completed.await;

    assert_eq!(page.items.len(), 1);
    assert_eq!(fence.releases.load(Ordering::SeqCst), 1);
}

async fn reconciliation_fence(fixture: &Fixture) -> ReconciliationFence {
    let armed = Arc::new(AtomicBool::new(false));
    let releases = Arc::new(AtomicUsize::new(0));
    let fenced = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    let all_releases = Arc::new(AtomicUsize::new(0));
    let node_id = i64::try_from(fixture.node_id.0).unwrap();
    let hook_armed = Arc::clone(&armed);
    let hook_releases = Arc::clone(&releases);
    let hook_fenced = Arc::clone(&fenced);
    let hook_released = Arc::clone(&released);
    let hook_all_releases = Arc::clone(&all_releases);
    let url = format!("sqlite://{}", fixture.database.path().display());
    let options = url
        .parse::<SqliteConnectOptions>()
        .unwrap()
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(30))
        .disable_statement_logging();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_release(move |connection, _metadata| {
            let hook_armed = Arc::clone(&hook_armed);
            let hook_releases = Arc::clone(&hook_releases);
            let hook_fenced = Arc::clone(&hook_fenced);
            let hook_released = Arc::clone(&hook_released);
            let hook_all_releases = Arc::clone(&hook_all_releases);
            Box::pin(async move {
                if hook_armed.load(Ordering::SeqCst) {
                    let release = hook_releases.fetch_add(1, Ordering::SeqCst);
                    if release == 0 {
                        supersede_incarnation(connection, node_id).await?;
                        hook_fenced.notify_one();
                    }
                }
                hook_all_releases.fetch_add(1, Ordering::SeqCst);
                hook_released.notify_one();
                Ok(true)
            })
        })
        .connect_with(options)
        .await
        .unwrap();
    let barrier_pool = pool.clone();
    let cp = crate::ControlPlane::open_with_pool_and_rng(
        pool.into(),
        fixture.clock.clone(),
        Arc::new(Mutex::new(FrozenRng::new(420))),
    )
    .await
    .unwrap();
    drain_release_hooks(&barrier_pool, &all_releases, &released).await;
    assert_current_incarnation(fixture, node_id).await;
    assert_eq!(releases.load(Ordering::SeqCst), 0);
    ReconciliationFence {
        cp,
        barrier_pool,
        armed,
        releases,
        fenced,
    }
}

async fn supersede_incarnation(
    connection: &mut sqlx::SqliteConnection,
    node_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE nodes SET active_incarnation_id = NULL WHERE id = ?")
        .bind(node_id)
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "UPDATE node_incarnations SET status = 'superseded', ended_at = ?, \
         end_reason = 'superseded' WHERE incarnation_id = ?",
    )
    .bind("1970-01-01T00:00:01Z")
    .bind(INCARNATION)
    .execute(&mut *connection)
    .await?;
    Ok(())
}

async fn drain_release_hooks(
    pool: &sqlx::SqlitePool,
    all_releases: &AtomicUsize,
    released: &Notify,
) {
    let connection = pool.acquire().await.unwrap();
    let before = all_releases.load(Ordering::SeqCst);
    drop(connection);
    while all_releases.load(Ordering::SeqCst) == before {
        released.notified().await;
    }
}

async fn assert_current_incarnation(fixture: &Fixture, node_id: i64) {
    let current: Option<String> =
        sqlx::query_scalar("SELECT active_incarnation_id FROM nodes WHERE id = ?")
            .bind(node_id)
            .fetch_one(fixture.cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(current.as_deref(), Some(INCARNATION));
}

#[tokio::test]
async fn event_abort_rolls_back_request_and_start_replay() {
    let fixture = fixture().await;
    install_abort_trigger(&fixture.cp, "events", "reject_scan_events").await;
    let request_error = fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap_err();
    assert_eq!(request_error.error_code(), ErrorCode::DbUnreachable);
    assert_eq!(session_count(&fixture.cp).await, 0);
    drop_trigger(&fixture.cp, "reject_scan_events").await;

    let requested = request(&fixture).await;
    install_abort_trigger(&fixture.cp, "events", "reject_scan_start_event").await;
    let start_error = fixture
        .cp
        .start_scan_session(start_input(&fixture, requested.id, "rollback-start"))
        .await
        .unwrap_err();
    assert_eq!(start_error.error_code(), ErrorCode::DbUnreachable);
    assert_eq!(
        fixture.cp.scan_session(requested.id).await.unwrap().status,
        ScanSessionStatus::Requested
    );
    assert_eq!(replay_rows_for_key(&fixture.cp, "rollback-start").await, 0);
}

#[tokio::test]
async fn replay_completion_and_session_update_aborts_roll_back_start() {
    for trigger in [
        RollbackTrigger::ReplayCompletion,
        RollbackTrigger::SessionUpdate,
    ] {
        let fixture = fixture().await;
        let requested = request(&fixture).await;
        install_start_rollback_trigger(&fixture.cp, trigger).await;

        let error = fixture
            .cp
            .start_scan_session(start_input(&fixture, requested.id, "rollback-mutator"))
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{trigger:?}");
        assert_eq!(
            fixture.cp.scan_session(requested.id).await.unwrap().status,
            ScanSessionStatus::Requested
        );
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanSessionStarted).await,
            0
        );
        assert_eq!(
            replay_rows_for_key(&fixture.cp, "rollback-mutator").await,
            0
        );
    }
}

#[tokio::test]
async fn observation_and_batch_event_aborts_roll_back_the_whole_batch() {
    for trigger in [
        RollbackTrigger::ObservationInsert,
        RollbackTrigger::BatchEvent,
    ] {
        let fixture = fixture().await;
        let session = running_session(&fixture, 30).await;
        install_batch_rollback_trigger(&fixture.cp, trigger).await;

        let error = fixture
            .cp
            .accept_scan_observation_batch(batch_input(
                &fixture,
                session.id,
                0,
                "rollback-batch",
                'd',
            ))
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{trigger:?}");
        let stored = fixture.cp.scan_session(session.id).await.unwrap();
        assert_eq!(stored.next_sequence, 0);
        assert_eq!(stored.observation_count, 0);
        assert_eq!(observation_count(&fixture.cp, session.id).await, 0);
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await,
            0
        );
        assert_eq!(replay_rows_for_key(&fixture.cp, "rollback-batch").await, 0);
    }
}

#[tokio::test]
async fn failure_abort_points_roll_back_session_observations_replay_and_event() {
    for trigger in [
        TerminalRollbackTrigger::EventInsert,
        TerminalRollbackTrigger::ReplayCompletion,
        TerminalRollbackTrigger::SessionUpdate,
    ] {
        let fixture = fixture().await;
        let session = running_session_with_observation(&fixture).await;
        let before = lifecycle_snapshot(&fixture, session.id).await;
        install_failure_rollback_trigger(&fixture.cp, trigger).await;

        let error = fixture
            .cp
            .fail_scan_session(fail_input(&fixture, session.id, "rollback-failure"))
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{trigger:?}");
        assert_lifecycle_unchanged(&fixture, session.id, &before).await;
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanSessionFailed).await,
            0,
            "{trigger:?}"
        );
        assert_eq!(
            replay_rows_for_key(&fixture.cp, "rollback-failure").await,
            0,
            "{trigger:?}"
        );
    }
}

#[tokio::test]
async fn cancellation_abort_points_roll_back_session_observations_and_event() {
    for trigger in [
        CancelRollbackTrigger::EventInsert,
        CancelRollbackTrigger::SessionUpdate,
    ] {
        let fixture = fixture().await;
        let session = running_session_with_observation(&fixture).await;
        let before = lifecycle_snapshot(&fixture, session.id).await;
        install_cancel_rollback_trigger(&fixture.cp, trigger).await;

        let error = fixture
            .cp
            .cancel_scan_session(
                session.id,
                ScanTerminalReason::new("rollback cancellation").unwrap(),
            )
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{trigger:?}");
        assert_lifecycle_unchanged(&fixture, session.id, &before).await;
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanSessionCancelled).await,
            0,
            "{trigger:?}"
        );
    }
}

#[tokio::test]
async fn complete_empty_scan_retires_every_pre_start_location_with_one_summary_fact() {
    let fixture = fixture().await;
    let first = seed_rooted_location(&fixture.cp, fixture.root_id, "first-absent.mkv").await;
    let second = seed_rooted_location(&fixture.cp, fixture.root_id, "second-absent.mkv").await;
    let running = running_session(&fixture, 30).await;
    fixture.clock.advance(Duration::seconds(1));
    let input = complete_input(&fixture, running.id, "complete-empty", None, 0);

    let outcome = fixture
        .cp
        .complete_scan_session(input.clone())
        .await
        .unwrap();
    let replay = fixture.cp.complete_scan_session(input).await.unwrap();

    assert_eq!(outcome, replay);
    assert_eq!(outcome.status, ScanSessionStatus::Succeeded);
    assert_eq!(outcome.observation_count, 0);
    assert_eq!(outcome.retired_location_count, 2);
    let completed = fixture.cp.scan_session(running.id).await.unwrap();
    assert_eq!(completed.retired_location_count, 2);
    let first_state = location_retirement(&fixture.cp, first).await;
    let second_state = location_retirement(&fixture.cp, second).await;
    assert_eq!(first_state.0, completed.terminal_at);
    assert_eq!(second_state.0, completed.terminal_at);
    assert_eq!(first_state.1, 1);
    assert_eq!(second_state.1, 1);
    assert_eq!(first_state.2, Some(running.id));
    assert_eq!(second_state.2, Some(running.id));
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        Some(i64::try_from(running.id.0).unwrap())
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionSucceeded).await,
        1
    );
    assert_eq!(file_location_event_count(&fixture.cp).await, 0);
}

#[tokio::test]
async fn complete_retires_only_unobserved_pre_start_locations_from_the_session_root() {
    let fixture = fixture().await;
    let other_root = create_root(&fixture.cp, fixture.node_id, "completion-other").await;
    let observed = seed_rooted_location(&fixture.cp, fixture.root_id, "observed.mkv").await;
    let absent = seed_rooted_location(&fixture.cp, fixture.root_id, "absent.mkv").await;
    let other = seed_rooted_location(&fixture.cp, other_root, "other.mkv").await;
    let running = running_session(&fixture, 30).await;
    let concurrent = seed_rooted_location(&fixture.cp, fixture.root_id, "concurrent.mkv").await;
    let mut batch = batch_input(&fixture, running.id, 0, "complete-observation", 'a');
    batch.observations[0].provider_relative_locator =
        ProviderRelativeLocator::new("observed.mkv".to_owned()).unwrap();
    fixture
        .cp
        .accept_scan_observation_batch(batch)
        .await
        .unwrap();

    let outcome = fixture
        .cp
        .complete_scan_session(complete_input(
            &fixture,
            running.id,
            "complete-observed",
            Some(0),
            1,
        ))
        .await
        .unwrap();

    assert_eq!(outcome.retired_location_count, 1);
    assert!(location_retirement(&fixture.cp, observed).await.0.is_none());
    assert_eq!(
        location_retirement(&fixture.cp, absent).await.2,
        Some(running.id)
    );
    assert!(
        location_retirement(&fixture.cp, concurrent)
            .await
            .0
            .is_none()
    );
    assert!(location_retirement(&fixture.cp, other).await.0.is_none());
}

#[tokio::test]
async fn complete_keeps_the_locations_that_the_scan_could_not_read() {
    let fixture = fixture().await;
    let mut locations = Vec::new();
    for (locator, stays) in [
        ("shows/one/a.mkv", true),
        ("shows", true),
        ("films/b%_.mkv", true),
        ("\u{e9}t\u{e9}/c.mkv", true),
        ("shows2/d.mkv", false),
        ("Shows/e.mkv", false),
        ("films/b%_.mkv2", false),
        ("films/bxx.mkv", false),
        ("other/shows/f.mkv", false),
    ] {
        let location = seed_rooted_location(&fixture.cp, fixture.root_id, locator).await;
        locations.push((locator, location, stays));
    }
    let running = running_session(&fixture, 30).await;

    let mut input = complete_input(&fixture, running.id, "complete-unread", None, 0);
    input.unread = ["shows", "films/b%_.mkv", "\u{e9}t\u{e9}"]
        .map(|path| ProviderRelativeLocator::new(path.to_owned()).unwrap())
        .to_vec();
    let outcome = fixture.cp.complete_scan_session(input).await.unwrap();

    assert_eq!(outcome.retired_location_count, 5);
    for (locator, location, stays) in locations {
        let retired_at = location_retirement(&fixture.cp, location).await.0;
        assert_eq!(retired_at.is_none(), stays, "{locator}");
    }
}

#[tokio::test]
async fn complete_rejects_wrong_root_high_watermark_without_any_mutation() {
    let fixture = fixture().await;
    let pre_start = seed_rooted_location(&fixture.cp, fixture.root_id, "pre-start.mkv").await;
    let running = running_session(&fixture, 30).await;
    let post_start = seed_rooted_location(&fixture.cp, fixture.root_id, "post-start.mkv").await;
    let other_root = create_root(&fixture.cp, fixture.node_id, "watermark-other").await;
    let other = seed_rooted_location(&fixture.cp, other_root, "other-root.mkv").await;
    let mut connection = fixture.cp.pool_for_test().acquire().await.unwrap();
    connection.close_on_drop();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE scan_sessions SET location_high_watermark_id = ? WHERE id = ?")
        .bind(i64::try_from(other).unwrap())
        .bind(i64::try_from(running.id.0).unwrap())
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
    let before = lifecycle_snapshot(&fixture, running.id).await;
    let input = complete_input(&fixture, running.id, "wrong-root-watermark", None, 0);

    let error = fixture.cp.complete_scan_session(input).await.unwrap_err();

    assert!(matches!(error, voom_core::VoomError::Database { .. }));
    assert_lifecycle_unchanged(&fixture, running.id, &before).await;
    for location in [pre_start, post_start, other] {
        assert_eq!(
            location_retirement(&fixture.cp, location).await,
            (None, 0, None)
        );
    }
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionSucceeded).await,
        0
    );
    assert_eq!(
        replay_rows_for_key(&fixture.cp, "wrong-root-watermark").await,
        0
    );
}

#[tokio::test]
async fn complete_rejects_wrong_final_sequence_or_count_without_reconciliation() {
    for (last_sequence, observation_count) in [(Some(0), 0), (None, 1)] {
        let fixture = fixture().await;
        let location = seed_rooted_location(&fixture.cp, fixture.root_id, "still-live.mkv").await;
        let running = running_session(&fixture, 30).await;
        let input = complete_input(
            &fixture,
            running.id,
            "bad-watermark",
            last_sequence,
            observation_count,
        );

        let error = fixture
            .cp
            .complete_scan_session(input.clone())
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::Conflict);
        assert_eq!(replay_rows_for_key(&fixture.cp, "bad-watermark").await, 1);
        let replayed = fixture.cp.complete_scan_session(input).await.unwrap_err();
        assert_eq!(replayed.error_code(), ErrorCode::Conflict);
        assert_eq!(replay_rows_for_key(&fixture.cp, "bad-watermark").await, 1);
        assert_eq!(
            fixture.cp.scan_session(running.id).await.unwrap().status,
            ScanSessionStatus::Running
        );
        assert!(location_retirement(&fixture.cp, location).await.0.is_none());
        assert_eq!(
            reconciliation_pointer(&fixture.cp, fixture.root_id).await,
            None
        );
    }
}

#[tokio::test]
async fn completion_refresh_obeys_replay_fences_and_rollback() {
    let fixture = fixture().await;
    let first = refresh_completion(&fixture, 0).await;
    fixture.cp.complete_scan_session(first).await.unwrap();
    let original = refresh_history(&fixture.cp).await;
    let second = refresh_completion(&fixture, 1).await;
    let outcome = fixture
        .cp
        .complete_scan_session(second.clone())
        .await
        .unwrap();
    let history = refresh_history(&fixture.cp).await;
    assert_eq!(
        history.len(),
        2,
        "a successful rescan publishes its new facts"
    );
    assert_eq!(history[0], original[0]);
    assert_eq!(
        history[0].1, history[1].1,
        "content version must not change"
    );
    assert_ne!(history[0].2, history[1].2);

    fixture.clock.advance(Duration::seconds(10));
    assert_eq!(
        fixture.cp.complete_scan_session(second).await.unwrap(),
        outcome
    );
    assert_eq!(refresh_history(&fixture.cp).await, history);
    assert_eq!(
        event_count(&fixture.cp, EventKind::MediaSnapshotRecorded).await,
        2
    );

    let stale = refresh_completion(&fixture, 2).await;
    let history = refresh_history(&fixture.cp).await;
    assert_eq!(history.len(), 3, "the accepted batch publishes its facts");
    fixture.clock.advance(Duration::seconds(10));
    let error = fixture.cp.complete_scan_session(stale).await.unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert!(error.to_string().contains("marked stale"));
    assert_eq!(refresh_history(&fixture.cp).await, history);
    assert_eq!(
        event_count(&fixture.cp, EventKind::MediaSnapshotRecorded).await,
        3
    );
}

#[tokio::test]
async fn rejected_completion_watermark_keeps_batch_refresh_and_records_error_replay() {
    let fixture = fixture().await;
    let first = refresh_completion(&fixture, 0).await;
    fixture.cp.complete_scan_session(first).await.unwrap();
    let mut rejected = refresh_completion(&fixture, 1).await;
    let published = refresh_history(&fixture.cp).await;
    assert_eq!(published.len(), 2);
    rejected.observation_count = 0;

    for _ in 0..2 {
        let error = fixture
            .cp
            .complete_scan_session(rejected.clone())
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::Conflict);
        assert_eq!(refresh_history(&fixture.cp).await, published);
        assert_eq!(
            event_count(&fixture.cp, EventKind::MediaSnapshotRecorded).await,
            2
        );
        assert_eq!(
            replay_rows_for_key(&fixture.cp, &rejected.idempotency_key).await,
            1
        );
        assert_eq!(
            fixture
                .cp
                .scan_session(rejected.scan_session_id)
                .await
                .unwrap()
                .status,
            ScanSessionStatus::Running
        );
    }
}

#[tokio::test]
async fn completion_failure_after_refresh_preserves_previous_history() {
    for (trigger, legacy) in [
        CompleteRollbackTrigger::SessionUpdate,
        CompleteRollbackTrigger::EventInsert,
        CompleteRollbackTrigger::ReplayCompletion,
    ]
    .into_iter()
    .flat_map(|trigger| [(trigger, false), (trigger, true)])
    {
        let fixture = fixture().await;
        let first = refresh_completion(&fixture, 0).await;
        fixture.cp.complete_scan_session(first).await.unwrap();
        let rejected = refresh_completion_with(&fixture, 1, legacy).await;
        let original = refresh_history(&fixture.cp).await;
        assert_eq!(original.len(), if legacy { 1 } else { 2 }, "{trigger:?}");
        install_completion_rollback_trigger(&fixture.cp, trigger).await;

        let error = fixture
            .cp
            .complete_scan_session(rejected.clone())
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{trigger:?}");
        assert_eq!(refresh_history(&fixture.cp).await, original, "{trigger:?}");
        assert_eq!(
            event_count(&fixture.cp, EventKind::MediaSnapshotRecorded).await,
            i64::try_from(original.len()).unwrap()
        );
        assert_eq!(
            replay_rows_for_key(&fixture.cp, &rejected.idempotency_key).await,
            0
        );
        assert_eq!(
            fixture
                .cp
                .scan_session(rejected.scan_session_id)
                .await
                .unwrap()
                .status,
            ScanSessionStatus::Running,
            "{trigger:?}"
        );
    }
}

async fn refresh_completion(fixture: &Fixture, attempt: u32) -> RemoteScanCompleteInput {
    refresh_completion_with(fixture, attempt, false).await
}

/// `legacy` accepts the batch as a completion-only build would.
async fn refresh_completion_with(
    fixture: &Fixture,
    attempt: u32,
    legacy: bool,
) -> RemoteScanCompleteInput {
    let session = fixture
        .cp
        .request_scan_session(fixture.root_id, 10)
        .await
        .unwrap();
    fixture
        .cp
        .start_scan_session(start_input(
            fixture,
            session.id,
            &format!("refresh-start-{attempt}"),
        ))
        .await
        .unwrap();
    let mut batch = batch_input(
        fixture,
        session.id,
        0,
        &format!("refresh-batch-{attempt}"),
        'b',
    );
    batch.observations[0].provider_relative_locator =
        ProviderRelativeLocator::new("legacy.mp4".to_owned()).unwrap();
    batch.observations[0].evidence = Some(voom_core::ScanObservationEvidence {
        content_hash: format!("blake3:{}", "b".repeat(64)),
        size_bytes: 1,
        modified_at: "1970-01-01T00:00:00Z".to_owned(),
        file_key: None,
        sidecars: Vec::new(),
        probe_snapshot: json!({
            "streams": [
                {"index": 0, "kind": "video", "codec_name": "h264"},
                {"index": 1, "kind": "video", "codec_name": "mjpeg",
                 "disposition": {"attached_pic": attempt > 0}}
            ]
        }),
        hash_source: None,
    });
    if legacy {
        batch_publication::accept_legacy_batch(fixture, batch).await;
    } else {
        fixture
            .cp
            .accept_scan_observation_batch(batch)
            .await
            .unwrap();
    }
    complete_input(
        fixture,
        session.id,
        &format!("refresh-complete-{attempt}"),
        Some(0),
        1,
    )
}

async fn refresh_history(cp: &crate::ControlPlane) -> Vec<(i64, i64, String)> {
    sqlx::query_as("SELECT id, file_version_id, payload FROM media_snapshots ORDER BY id ASC")
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap()
}

#[tokio::test]
async fn complete_validates_corrupt_session_counters_before_request_watermark() {
    let fixture = fixture().await;
    let observed = seed_rooted_location(&fixture.cp, fixture.root_id, "batch/0-a.mkv").await;
    let absent =
        seed_rooted_location(&fixture.cp, fixture.root_id, "absent-after-corruption.mkv").await;
    let running = running_session(&fixture, 30).await;
    fixture
        .cp
        .accept_scan_observation_batch(batch_input(
            &fixture,
            running.id,
            0,
            "corrupt-ledger-batch",
            'a',
        ))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 0, batch_count = 0, observation_count = 0 \
         WHERE id = ?",
    )
    .bind(i64::try_from(running.id.0).unwrap())
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let input = complete_input(&fixture, running.id, "corrupt-ledger-complete", Some(0), 1);

    let error = fixture
        .cp
        .complete_scan_session(input.clone())
        .await
        .unwrap_err();

    assert!(matches!(error, voom_core::VoomError::Database { .. }));
    assert_eq!(
        fixture.cp.scan_session(running.id).await.unwrap().status,
        ScanSessionStatus::Running
    );
    assert!(location_retirement(&fixture.cp, observed).await.0.is_none());
    assert!(location_retirement(&fixture.cp, absent).await.0.is_none());
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        None
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionSucceeded).await,
        0
    );
    assert_eq!(
        replay_rows_for_key(&fixture.cp, "corrupt-ledger-complete").await,
        0
    );

    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 1, batch_count = 1, observation_count = 1 \
         WHERE id = ?",
    )
    .bind(i64::try_from(running.id.0).unwrap())
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let outcome = fixture.cp.complete_scan_session(input).await.unwrap();
    assert_eq!(outcome.status, ScanSessionStatus::Succeeded);
    assert!(location_retirement(&fixture.cp, observed).await.0.is_none());
    assert_eq!(
        location_retirement(&fixture.cp, absent).await.2,
        Some(running.id)
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionSucceeded).await,
        1
    );
}

#[tokio::test]
async fn complete_never_reconciles_failed_cancelled_or_stale_sessions() {
    let failed = fixture().await;
    let failed_location = seed_rooted_location(&failed.cp, failed.root_id, "failed.mkv").await;
    let failed_session = running_session(&failed, 30).await;
    failed
        .cp
        .fail_scan_session(fail_input(&failed, failed_session.id, "terminal-failed"))
        .await
        .unwrap();
    assert_terminal_completion_rejected(&failed, failed_session.id, failed_location).await;

    let cancelled = fixture().await;
    let cancelled_location =
        seed_rooted_location(&cancelled.cp, cancelled.root_id, "cancelled.mkv").await;
    let cancelled_session = running_session(&cancelled, 30).await;
    cancelled
        .cp
        .cancel_scan_session(
            cancelled_session.id,
            ScanTerminalReason::new("operator cancelled").unwrap(),
        )
        .await
        .unwrap();
    assert_terminal_completion_rejected(&cancelled, cancelled_session.id, cancelled_location).await;

    let stale = fixture().await;
    let stale_location = seed_rooted_location(&stale.cp, stale.root_id, "stale.mkv").await;
    let stale_session = running_session(&stale, 30).await;
    stale.clock.advance(Duration::seconds(30));
    let _ = stale
        .cp
        .fail_scan_session(fail_input(&stale, stale_session.id, "terminal-stale"))
        .await
        .unwrap_err();
    assert_terminal_completion_rejected(&stale, stale_session.id, stale_location).await;
}

#[tokio::test]
async fn complete_fence_drift_marks_session_stale_without_reconciliation() {
    for fence in ["epoch", "unavailable", "owner"] {
        let fixture = fixture().await;
        let location = seed_rooted_location(&fixture.cp, fixture.root_id, "fenced.mkv").await;
        let running = running_session(&fixture, 30).await;
        match fence {
            "epoch" => {
                sqlx::query("UPDATE library_roots SET root_epoch = root_epoch + 1 WHERE id = ?")
                    .bind(i64::try_from(fixture.root_id.0).unwrap())
                    .execute(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            "unavailable" => {
                sqlx::query("UPDATE library_roots SET state = 'unavailable' WHERE id = ?")
                    .bind(i64::try_from(fixture.root_id.0).unwrap())
                    .execute(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            "owner" => {
                let owner = seed_alternate_owner(&fixture.cp).await;
                sqlx::query("UPDATE library_roots SET owner_node_id = ? WHERE id = ?")
                    .bind(i64::try_from(owner.0).unwrap())
                    .bind(i64::try_from(fixture.root_id.0).unwrap())
                    .execute(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }

        let error = fixture
            .cp
            .complete_scan_session(complete_input(
                &fixture,
                running.id,
                "complete-fenced",
                None,
                0,
            ))
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::Conflict);
        assert_eq!(
            fixture.cp.scan_session(running.id).await.unwrap().status,
            ScanSessionStatus::Stale
        );
        assert!(location_retirement(&fixture.cp, location).await.0.is_none());
        assert_eq!(
            reconciliation_pointer(&fixture.cp, fixture.root_id).await,
            None
        );
    }
}

#[tokio::test]
async fn complete_post_preflight_failures_roll_back_every_write() {
    for trigger in [
        CompleteRollbackTrigger::LocationUpdate,
        CompleteRollbackTrigger::SessionUpdate,
        CompleteRollbackTrigger::EventInsert,
        CompleteRollbackTrigger::ReplayCompletion,
    ] {
        let fixture = fixture().await;
        let location = seed_rooted_location(&fixture.cp, fixture.root_id, "rollback.mkv").await;
        let running = running_session(&fixture, 30).await;
        install_completion_rollback_trigger(&fixture.cp, trigger).await;

        let error = fixture
            .cp
            .complete_scan_session(complete_input(
                &fixture,
                running.id,
                "complete-rollback",
                None,
                0,
            ))
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{trigger:?}");
        assert_eq!(
            fixture.cp.scan_session(running.id).await.unwrap().status,
            ScanSessionStatus::Running,
            "{trigger:?}"
        );
        assert!(
            location_retirement(&fixture.cp, location).await.0.is_none(),
            "{trigger:?}"
        );
        assert_eq!(
            reconciliation_pointer(&fixture.cp, fixture.root_id).await,
            None,
            "{trigger:?}"
        );
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanSessionSucceeded).await,
            0,
            "{trigger:?}"
        );
        assert_eq!(
            replay_rows_for_key(&fixture.cp, "complete-rollback").await,
            0,
            "{trigger:?}"
        );
    }
}

#[tokio::test]
async fn complete_commit_locks_are_retryable_and_leave_the_session_running() {
    for state in ["pending", "authorized", "recovery_required"] {
        let fixture = fixture().await;
        let location =
            seed_rooted_location(&fixture.cp, fixture.root_id, "commit-locked.mkv").await;
        let running = running_session(&fixture, 30).await;
        let intent_id = seed_completion_artifact_intent(&fixture, location, state).await;

        let input = complete_input(&fixture, running.id, "locked-completion", None, 0);
        let error = fixture
            .cp
            .complete_scan_session(input.clone())
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::Conflict, "{state}");
        assert_eq!(
            fixture.cp.scan_session(running.id).await.unwrap().status,
            ScanSessionStatus::Running,
            "{state}"
        );
        assert!(location_retirement(&fixture.cp, location).await.0.is_none());
        assert_eq!(
            reconciliation_pointer(&fixture.cp, fixture.root_id).await,
            None
        );
        assert_eq!(
            replay_rows_for_key(&fixture.cp, "locked-completion").await,
            0
        );

        sqlx::query("DELETE FROM artifact_commit_intents WHERE id = ?")
            .bind(intent_id)
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
        let retried = fixture.cp.complete_scan_session(input).await.unwrap();
        assert_eq!(retried.status, ScanSessionStatus::Succeeded, "{state}");
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanSessionSucceeded).await,
            1,
            "{state}"
        );
    }
}

#[test]
fn replay_outcomes_reject_unknown_fields() {
    let incarnation_id = INCARNATION.parse().unwrap();
    assert_unknown_rejected(RemoteScanStartOutcome {
        membership: None,
        scan_session_id: ScanSessionId(1),
        status: ScanSessionStatus::Running,
        owner_incarnation_id: incarnation_id,
        location_high_watermark_id: None,
        progress_deadline_at: T0,
    });
    assert_unknown_rejected(RemoteScanBatchOutcome {
        scan_session_id: ScanSessionId(1),
        sequence: 0,
        accepted_observation_count: 1,
        cumulative_observation_count: 1,
    });
    assert_unknown_rejected(RemoteScanTerminalOutcome {
        scan_session_id: ScanSessionId(1),
        status: ScanSessionStatus::Failed,
        terminal_at: T0,
        terminal_reason: ScanTerminalReason::new("failed").unwrap(),
    });
    assert_unknown_rejected(RemoteScanCompleteOutcome {
        scan_session_id: ScanSessionId(1),
        status: ScanSessionStatus::Succeeded,
        observation_count: 2,
        retired_location_count: 3,
    });
}

async fn acquire_scan_lease(
    fixture: &Fixture,
    ticket_id: voom_core::TicketId,
    ttl: Duration,
) -> Lease {
    let worker = sqlx::query_scalar::<_, i64>("SELECT id FROM workers WHERE node_id IS NOT NULL")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    let worker_id = WorkerId(worker.try_into().unwrap());
    fixture
        .cp
        .remote_worker_readiness(RemoteWorkerReadinessInput {
            node_id: fixture.node_id,
            token: fixture.token.clone(),
            incarnation_id: fixture.incarnation_id,
            worker_id,
            readiness: WorkerReadiness::Ready,
            quality_metrics: Vec::new(),
            scorers: Vec::new(),
        })
        .await
        .unwrap();
    fixture
        .cp
        .acquire_lease(NewLease {
            ticket_id,
            worker_id,
            ttl,
            now: fixture.cp.clock().now(),
        })
        .await
        .unwrap()
}

/// A scan run that its agent has started, with the lease of its ticket.
async fn leased_scan(
    fixture: &Fixture,
    idle_seconds: u32,
    ttl: Duration,
) -> (ScanSessionId, Lease) {
    let ScanRunOutcome::Requested(run) = fixture
        .cp
        .request_scan_run(fixture.root_id, idle_seconds)
        .await
        .unwrap()
    else {
        unreachable!("the root is available");
    };
    let lease = acquire_scan_lease(fixture, run.ticket_id, ttl).await;
    fixture
        .cp
        .start_scan_session(start_input(fixture, run.scan_session_id, "start-leased"))
        .await
        .unwrap();
    (run.scan_session_id, lease)
}

#[tokio::test]
async fn inventory_lease_cannot_route_another_root_on_the_same_owner() {
    let fixture = fixture().await;
    let cp = &fixture.cp;
    let other = create_root(cp, fixture.node_id, "second").await;
    let ScanRunOutcome::Requested(first) = cp.request_inventory(fixture.root_id, 30).await.unwrap()
    else {
        unreachable!()
    };
    let ScanRunOutcome::Requested(second) = cp.request_inventory(other, 30).await.unwrap() else {
        unreachable!()
    };
    let lease = acquire_scan_lease(&fixture, first.ticket_id, Duration::seconds(30)).await;
    let target = second.scan_session_id;
    let start = start_input(&fixture, target, "foreign-ticket");
    let err = cp
        .start_scoped_scan_session(start, Some(lease.id))
        .await
        .unwrap_err();
    assert!(matches!(err, voom_core::VoomError::Conflict(_)), "{err}");
    sqlx::query("UPDATE tickets SET payload=json_set(payload, '$.rendered_payload.scan_session_id', ?,'$.plan_id',?,'$.branch_id',?) WHERE id=?")
        .bind(target.to_string()).bind(target.to_string()).bind(format!("scan-run-{target}"))
        .bind(i64::try_from(first.ticket_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
    let err = cp
        .start_scoped_scan_session(
            start_input(&fixture, target, "check-payload"),
            Some(lease.id),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, voom_core::VoomError::Database { .. }),
        "{err}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM scan_sessions WHERE id=?")
        .bind(i64::try_from(target.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(status, "requested");
}

#[tokio::test]
async fn a_scan_stays_valid_while_its_lease_is_renewed() {
    let fixture = fixture().await;
    let ttl = Duration::seconds(30);
    let (id, lease) = leased_scan(&fixture, 40, ttl).await;

    // No file is finished for longer than the idle timeout.
    for _ in 0..5 {
        fixture.clock.advance(Duration::seconds(20));
        let now = fixture.cp.clock().now();
        fixture
            .cp
            .heartbeat_lease(lease.id, ttl, now)
            .await
            .unwrap();
    }
    // The idle timeout begins again with a renewal, also when it is longer than the lease.
    fixture.clock.advance(Duration::seconds(35));
    fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, id, 0, "after-renewal", 'a'))
        .await
        .unwrap();

    // The agent is gone.
    fixture.clock.advance(Duration::seconds(40));
    let error = fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, id, 1, "too-late", 'b'))
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    let session = fixture.cp.scan_session(id).await.unwrap();
    assert_eq!(session.status, ScanSessionStatus::Stale);
}

#[tokio::test]
async fn a_renewed_scan_lasts_as_long_as_its_lease() {
    let fixture = fixture().await;
    let ttl = Duration::seconds(30);
    let (id, lease) = leased_scan(&fixture, 5, ttl).await;

    fixture.cp.heartbeat_lease(lease.id, ttl, T0).await.unwrap();

    let session = fixture.cp.scan_session(id).await.unwrap();
    assert_eq!(session.progress_deadline_at, T0 + ttl);
}

#[tokio::test]
async fn neither_the_start_nor_a_batch_ends_a_scan_before_its_lease() {
    let fixture = fixture().await;
    let ttl = Duration::hours(1);
    let (id, lease) = leased_scan(&fixture, 600, ttl).await;
    let deadline = async || {
        let session = fixture.cp.scan_session(id).await.unwrap();
        session.progress_deadline_at
    };
    assert_eq!(deadline().await, T0 + ttl);

    fixture.clock.advance(Duration::minutes(30));
    let now = fixture.cp.clock().now();
    fixture
        .cp
        .heartbeat_lease(lease.id, ttl, now)
        .await
        .unwrap();
    fixture
        .cp
        .accept_scan_observation_batch(batch_input(&fixture, id, 0, "after-heartbeat", 'a'))
        .await
        .unwrap();

    assert_eq!(deadline().await, now + ttl);
}

#[tokio::test]
async fn a_renewed_lease_neither_shortens_nor_revives_a_scan() {
    let fixture = fixture().await;
    let ttl = Duration::seconds(60);
    let (id, lease) = leased_scan(&fixture, 30, ttl).await;

    // The deadline may already be later than the renewal would set it.
    set_deadline(&fixture, id, "1970-01-01T01:00:00Z").await;
    fixture.cp.heartbeat_lease(lease.id, ttl, T0).await.unwrap();
    let session = fixture.cp.scan_session(id).await.unwrap();
    assert_eq!(session.progress_deadline_at, T0 + Duration::hours(1));

    set_deadline(&fixture, id, "1970-01-01T00:00:10Z").await;
    let now = T0 + Duration::seconds(10);
    fixture
        .cp
        .heartbeat_lease(lease.id, ttl, now)
        .await
        .unwrap();
    let session = fixture.cp.scan_session(id).await.unwrap();
    assert_eq!(session.progress_deadline_at, now);
}

async fn set_deadline(fixture: &Fixture, id: ScanSessionId, deadline: &str) {
    sqlx::query("UPDATE scan_sessions SET progress_deadline_at = ? WHERE id = ?")
        .bind(deadline)
        .bind(i64::try_from(id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
}

async fn fixture() -> Fixture {
    let database = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", database.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let clock = Arc::new(ManualClock::new(T0));
    let cp = crate::ControlPlane::open_with_pool_and_rng(
        pool.into(),
        clock.clone(),
        Arc::new(Mutex::new(FrozenRng::new(419))),
    )
    .await
    .unwrap();
    let registered = cp
        .register_node(RegisterNodeInput {
            name: "scan-owner".to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 60,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let incarnation_id = INCARNATION.parse().unwrap();
    cp.remote_activate(RemoteActivateInput {
        storage_roots: Vec::new(),
        max_parallel_jobs: 1,
        node_id: registered.node.id,
        token: registered.token.clone(),
        idempotency_key: "activate-scan-owner".to_owned(),
        request_hash: "activate-scan-owner-body".to_owned(),
        incarnation_id,
        workers: vec![RemoteWorkerDeclaration {
            logical_name: "scan".to_owned(),
            operations: vec![OperationKind::ScanLibrary, OperationKind::ProbeFile],
            artifact_access: vec![ArtifactAccessMode::SharedMount],
            accelerator: None,
            max_parallel: 1,
        }],
    })
    .await
    .unwrap();
    let root_id = create_root(&cp, registered.node.id, "one").await;
    Fixture {
        cp,
        clock,
        token: registered.token,
        node_id: registered.node.id,
        incarnation_id,
        root_id,
        database,
    }
}

async fn create_root(cp: &crate::ControlPlane, owner: NodeId, suffix: &str) -> StorageRootId {
    let library = cp
        .create_library(NewLibrary {
            slug: format!("scan-{suffix}"),
            display_name: format!("Scan {suffix}"),
            media_kind: LibraryMediaKind::Movie,
            description: None,
            enabled: true,
        })
        .await
        .unwrap();
    let root = cp
        .create_library_root(new_root(library.id, owner, suffix))
        .await
        .unwrap();
    cp.activate_library_root(root.id, format!("scan-{suffix}"))
        .await
        .unwrap();
    root.id
}

fn new_root(library_id: LibraryId, owner: NodeId, suffix: &str) -> NewLibraryRoot {
    NewLibraryRoot {
        library_id,
        owner_node_id: owner,
        provider_kind: StorageProviderKind::LocalFilesystem,
        provider_locator: ProviderLocator::new(format!("/scan/{suffix}")).unwrap(),
        display_locator: format!("/scan/{suffix}"),
        include_globs: Vec::new(),
        exclude_globs: Vec::new(),
        extension_allowlist: Vec::new(),
        scan_mode: LibraryScanMode::ManualRecursive,
        symlink_policy: SymlinkPolicy::Reject,
        hidden_file_policy: HiddenFilePolicy::Ignore,
        max_depth: None,
        stability_seconds: 0,
        debounce_seconds: 0,
        default_output_root_id: None,
        default_staging_root_id: None,
        default_backup_root_id: None,
        enabled: true,
    }
}

async fn assert_start_root_fence(fence: StartRootFence) {
    let fixture = fixture().await;
    seed_rooted_location(&fixture.cp, fixture.root_id, "must-not-be-captured.mkv").await;
    let requested = request(&fixture).await;
    apply_start_root_fence(&fixture, fence).await;
    let before_events = total_event_count(&fixture.cp).await;
    let before_replays = replay_count(&fixture.cp).await;
    let before_routing = routing_counts(&fixture.cp).await;
    let input = start_input(&fixture, requested.id, "start-root-fence");

    let first_error = fixture
        .cp
        .start_scan_session(input.clone())
        .await
        .unwrap_err();

    assert_eq!(first_error.error_code(), ErrorCode::Conflict, "{fence:?}");
    let stale = fixture.cp.scan_session(requested.id).await.unwrap();
    assert_eq!(stale.status, ScanSessionStatus::Stale, "{fence:?}");
    assert_eq!(stale.owner_incarnation_id, None, "{fence:?}");
    assert_eq!(stale.started_at, None, "{fence:?}");
    assert_eq!(stale.location_high_watermark_id, None, "{fence:?}");
    assert_eq!(observation_count(&fixture.cp, requested.id).await, 0);
    assert_eq!(total_event_count(&fixture.cp).await, before_events + 1);
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStale).await,
        1
    );
    assert_eq!(
        event_count(&fixture.cp, EventKind::ScanSessionStarted).await,
        0
    );
    assert_eq!(replay_count(&fixture.cp).await, before_replays + 1);
    assert_eq!(routing_counts(&fixture.cp).await, before_routing);
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        None
    );
    assert_conflict_replay(&fixture.cp, "start-root-fence").await;

    let replay_error = fixture.cp.start_scan_session(input).await.unwrap_err();
    assert_eq!(
        replay_error.to_string(),
        first_error.to_string(),
        "{fence:?}"
    );
    assert_eq!(total_event_count(&fixture.cp).await, before_events + 1);
    assert_eq!(replay_count(&fixture.cp).await, before_replays + 1);
}

async fn apply_start_root_fence(fixture: &Fixture, fence: StartRootFence) {
    let sql = match fence {
        StartRootFence::EpochDrift => {
            "UPDATE library_roots SET root_epoch = root_epoch + 1 WHERE id = ?"
        }
        StartRootFence::Unavailable => {
            "UPDATE library_roots SET state = 'unavailable' WHERE id = ?"
        }
    };
    sqlx::query(sql)
        .bind(i64::try_from(fixture.root_id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
}

async fn request(fixture: &Fixture) -> voom_store::repo::scan::sessions::ScanSession {
    fixture
        .cp
        .request_scan_session(fixture.root_id, 30)
        .await
        .unwrap()
}

async fn running_session(
    fixture: &Fixture,
    idle_timeout_seconds: u32,
) -> voom_store::repo::scan::sessions::ScanSession {
    let requested = fixture
        .cp
        .request_scan_session(fixture.root_id, idle_timeout_seconds)
        .await
        .unwrap();
    fixture
        .cp
        .start_scan_session(start_input(fixture, requested.id, "start-running"))
        .await
        .unwrap();
    fixture.cp.scan_session(requested.id).await.unwrap()
}

async fn running_session_with_observation(fixture: &Fixture) -> ScanSession {
    let running = running_session(fixture, 30).await;
    fixture
        .cp
        .accept_scan_observation_batch(batch_input(
            fixture,
            running.id,
            0,
            "terminal-rollback-baseline",
            'e',
        ))
        .await
        .unwrap();
    fixture.cp.scan_session(running.id).await.unwrap()
}

fn start_input(fixture: &Fixture, id: ScanSessionId, key: &str) -> RemoteScanStartInput {
    RemoteScanStartInput {
        node_id: fixture.node_id,
        scan_session_id: id,
        incarnation_id: fixture.incarnation_id,
        token: fixture.token.clone(),
        idempotency_key: key.to_owned(),
        request_hash: format!("{key}-route-instance"),
    }
}

fn batch_input(
    fixture: &Fixture,
    id: ScanSessionId,
    sequence: u64,
    key: &str,
    hash: char,
) -> RemoteScanBatchInput {
    RemoteScanBatchInput {
        node_id: fixture.node_id,
        scan_session_id: id,
        incarnation_id: fixture.incarnation_id,
        token: fixture.token.clone(),
        idempotency_key: key.to_owned(),
        request_hash: hash.to_string().repeat(64),
        sequence,
        observations: vec![ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new(format!(
                "batch/{sequence}-{hash}.mkv"
            ))
            .unwrap(),
            provider_object_identity: format!("object-{sequence}-{hash}"),
            size_bytes: 1,
            modified_at: T0,
            stability_started_at: T0,
            stability_confirmed_at: T0,
            evidence: None,
        }],
    }
}

fn fail_input(fixture: &Fixture, id: ScanSessionId, key: &str) -> RemoteScanFailInput {
    RemoteScanFailInput {
        node_id: fixture.node_id,
        scan_session_id: id,
        incarnation_id: fixture.incarnation_id,
        token: fixture.token.clone(),
        idempotency_key: key.to_owned(),
        request_hash: format!("{key}-route-instance"),
        reason: ScanTerminalReason::new("scanner failed during rollback proof").unwrap(),
    }
}

fn complete_input(
    fixture: &Fixture,
    id: ScanSessionId,
    key: &str,
    last_sequence: Option<u64>,
    observation_count: u64,
) -> RemoteScanCompleteInput {
    RemoteScanCompleteInput {
        node_id: fixture.node_id,
        scan_session_id: id,
        incarnation_id: fixture.incarnation_id,
        token: fixture.token.clone(),
        idempotency_key: key.to_owned(),
        request_hash: format!("{key}-route-instance"),
        last_sequence,
        observation_count,
        unread: Vec::new(),
    }
}

async fn assert_terminal_completion_rejected(fixture: &Fixture, id: ScanSessionId, location: u64) {
    let error = fixture
        .cp
        .complete_scan_session(complete_input(fixture, id, "terminal-completion", None, 0))
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert!(location_retirement(&fixture.cp, location).await.0.is_none());
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        None
    );
}

async fn seed_rooted_location(
    cp: &crate::ControlPlane,
    root_id: StorageRootId,
    locator: &str,
) -> u64 {
    let asset = sqlx::query("INSERT INTO file_assets (created_at, epoch) VALUES (?, 0)")
        .bind("1970-01-01T00:00:00Z")
        .execute(cp.pool_for_test())
        .await
        .unwrap()
        .last_insert_rowid();
    let version = sqlx::query(
        "INSERT INTO file_versions (file_asset_id, content_hash, size_bytes, produced_by, \
         produced_from_version_id, created_at, retired_at, epoch) \
         VALUES (?, 'scan-hash', 1, 'ingest', NULL, ?, NULL, 0)",
    )
    .bind(asset)
    .bind("1970-01-01T00:00:00Z")
    .execute(cp.pool_for_test())
    .await
    .unwrap()
    .last_insert_rowid();
    let location = sqlx::query(
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
         provider_relative_locator, observed_at, epoch) VALUES (?, 'rooted', ?, ?, ?, 0)",
    )
    .bind(version)
    .bind(i64::try_from(root_id.0).unwrap())
    .bind(locator)
    .bind("1970-01-01T00:00:00Z")
    .execute(cp.pool_for_test())
    .await
    .unwrap()
    .last_insert_rowid();
    u64::try_from(location).unwrap()
}

async fn apply_root_case(fixture: &Fixture, root_case: RootCase) {
    match root_case {
        RootCase::LibraryDisabled => {
            let library_id: i64 =
                sqlx::query_scalar("SELECT library_id FROM library_roots WHERE id = ?")
                    .bind(i64::try_from(fixture.root_id.0).unwrap())
                    .fetch_one(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
            sqlx::query("UPDATE libraries SET enabled = 0 WHERE id = ?")
                .bind(library_id)
                .execute(fixture.cp.pool_for_test())
                .await
                .unwrap();
        }
        RootCase::Unavailable => {
            sqlx::query("UPDATE library_roots SET state = 'unavailable' WHERE id = ?")
                .bind(i64::try_from(fixture.root_id.0).unwrap())
                .execute(fixture.cp.pool_for_test())
                .await
                .unwrap();
        }
        RootCase::Unassigned => {
            sqlx::query(
                "UPDATE library_roots SET state = 'unassigned', owner_node_id = NULL, \
                 activation_identity = NULL WHERE id = ?",
            )
            .bind(i64::try_from(fixture.root_id.0).unwrap())
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
        }
        RootCase::Retired => {
            sqlx::query(
                "UPDATE library_roots SET state = 'retired', enabled = 0, \
                 activation_identity = NULL WHERE id = ?",
            )
            .bind(i64::try_from(fixture.root_id.0).unwrap())
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
        }
        RootCase::OwnerRetired => {
            sqlx::query("UPDATE nodes SET status = 'retired', retired_at = ? WHERE id = ?")
                .bind("1970-01-01T00:00:01Z")
                .bind(i64::try_from(fixture.node_id.0).unwrap())
                .execute(fixture.cp.pool_for_test())
                .await
                .unwrap();
        }
    }
}

async fn corrupt_root_epoch(cp: &crate::ControlPlane, root_id: StorageRootId) {
    let root_id = i64::try_from(root_id.0).unwrap();
    with_check_constraints_disabled(cp.pool_for_test(), move |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE library_roots SET root_epoch = -1 WHERE id = ?")
                .bind(root_id)
                .execute(&mut *connection)
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();
}

async fn install_start_rollback_trigger(cp: &crate::ControlPlane, trigger: RollbackTrigger) {
    let sql = match trigger {
        RollbackTrigger::ReplayCompletion => {
            "CREATE TRIGGER reject_scan_replay_completion \
             BEFORE UPDATE OF status ON remote_idempotency_keys \
             WHEN NEW.status = 'completed' \
             BEGIN SELECT RAISE(ABORT, 'forced replay completion rollback'); END"
        }
        RollbackTrigger::SessionUpdate => {
            "CREATE TRIGGER reject_scan_session_update \
             BEFORE UPDATE OF status ON scan_sessions \
             BEGIN SELECT RAISE(ABORT, 'forced session rollback'); END"
        }
        RollbackTrigger::ObservationInsert | RollbackTrigger::BatchEvent => {
            panic!("invalid start rollback trigger")
        }
    };
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

async fn install_batch_rollback_trigger(cp: &crate::ControlPlane, trigger: RollbackTrigger) {
    let sql = match trigger {
        RollbackTrigger::ObservationInsert => {
            "CREATE TRIGGER reject_scan_observation \
             BEFORE INSERT ON scan_observations \
             BEGIN SELECT RAISE(ABORT, 'forced observation rollback'); END"
        }
        RollbackTrigger::BatchEvent => {
            "CREATE TRIGGER reject_scan_batch_event \
             BEFORE INSERT ON events \
             WHEN NEW.kind = 'scan_session.observation_batch_accepted' \
             BEGIN SELECT RAISE(ABORT, 'forced batch event rollback'); END"
        }
        RollbackTrigger::ReplayCompletion | RollbackTrigger::SessionUpdate => {
            panic!("invalid batch rollback trigger")
        }
    };
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

async fn install_failure_rollback_trigger(
    cp: &crate::ControlPlane,
    trigger: TerminalRollbackTrigger,
) {
    let sql = match trigger {
        TerminalRollbackTrigger::EventInsert => {
            "CREATE TRIGGER reject_scan_failure_event BEFORE INSERT ON events \
             WHEN NEW.kind = 'scan_session.failed' \
             BEGIN SELECT RAISE(ABORT, 'forced failure event rollback'); END"
        }
        TerminalRollbackTrigger::ReplayCompletion => {
            "CREATE TRIGGER reject_scan_failure_replay \
             BEFORE UPDATE OF status ON remote_idempotency_keys \
             WHEN NEW.status = 'completed' \
             AND NEW.route_key = 'POST /v1/scan/session/fail' \
             BEGIN SELECT RAISE(ABORT, 'forced failure replay rollback'); END"
        }
        TerminalRollbackTrigger::SessionUpdate => {
            "CREATE TRIGGER reject_scan_failure_update BEFORE UPDATE OF status ON scan_sessions \
             WHEN NEW.status = 'failed' \
             BEGIN SELECT RAISE(ABORT, 'forced failure session rollback'); END"
        }
    };
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

async fn install_cancel_rollback_trigger(cp: &crate::ControlPlane, trigger: CancelRollbackTrigger) {
    let sql = match trigger {
        CancelRollbackTrigger::EventInsert => {
            "CREATE TRIGGER reject_scan_cancel_event BEFORE INSERT ON events \
             WHEN NEW.kind = 'scan_session.cancelled' \
             BEGIN SELECT RAISE(ABORT, 'forced cancel event rollback'); END"
        }
        CancelRollbackTrigger::SessionUpdate => {
            "CREATE TRIGGER reject_scan_cancel_update BEFORE UPDATE OF status ON scan_sessions \
             WHEN NEW.status = 'cancelled' \
             BEGIN SELECT RAISE(ABORT, 'forced cancel session rollback'); END"
        }
    };
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

async fn install_completion_rollback_trigger(
    cp: &crate::ControlPlane,
    trigger: CompleteRollbackTrigger,
) {
    let sql = match trigger {
        CompleteRollbackTrigger::LocationUpdate => {
            "CREATE TRIGGER reject_scan_completion_location BEFORE UPDATE OF retired_at \
             ON file_locations WHEN NEW.retired_by_scan_session_id IS NOT NULL \
             BEGIN SELECT RAISE(ABORT, 'forced completion location rollback'); END"
        }
        CompleteRollbackTrigger::SessionUpdate => {
            "CREATE TRIGGER reject_scan_completion_session BEFORE UPDATE OF status \
             ON scan_sessions WHEN NEW.status = 'succeeded' \
             BEGIN SELECT RAISE(ABORT, 'forced completion session rollback'); END"
        }
        CompleteRollbackTrigger::EventInsert => {
            "CREATE TRIGGER reject_scan_completion_event BEFORE INSERT ON events \
             WHEN NEW.kind = 'scan_session.succeeded' \
             BEGIN SELECT RAISE(ABORT, 'forced completion event rollback'); END"
        }
        CompleteRollbackTrigger::ReplayCompletion => {
            "CREATE TRIGGER reject_scan_completion_replay BEFORE UPDATE OF status \
             ON remote_idempotency_keys WHEN NEW.status = 'completed' \
             AND NEW.route_key = 'POST /v1/scan/session/complete' \
             BEGIN SELECT RAISE(ABORT, 'forced completion replay rollback'); END"
        }
    };
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

async fn seed_alternate_owner(cp: &crate::ControlPlane) -> NodeId {
    let id = sqlx::query(
        "INSERT INTO nodes \
         (name, kind, status, registered_at, last_seen_at, heartbeat_ttl_seconds, \
          auth_token_hash, auth_token_hint, metadata, epoch) \
         VALUES ('alternate-scan-owner', 'local', 'active', ?, ?, 60, \
                 'hash', 'hint', '{}', 0)",
    )
    .bind("1970-01-01T00:00:00Z")
    .bind("1970-01-01T00:00:00Z")
    .execute(cp.pool_for_test())
    .await
    .unwrap()
    .last_insert_rowid();
    NodeId(u64::try_from(id).unwrap())
}

const SEED_AT: &str = "1970-01-01T00:00:00Z";

/// Seed the artifact handle, verification and pending commit record an
/// `artifact_commit_intents` row references; returns their row IDs.
async fn seed_artifact_commit_record(pool: &sqlx::SqlitePool, version: i64) -> (i64, i64, i64) {
    let handle = sqlx::query(
        "INSERT INTO artifact_handles (privacy_class, durability_class, allowed_access_modes, \
         mutability, created_at) VALUES ('private', 'durable', '[]', 'immutable', ?)",
    )
    .bind(SEED_AT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let worker = sqlx::query(
        "INSERT INTO workers (name, kind, status, registered_at, last_seen_at, epoch) \
         VALUES ('scan-lock-worker', 'local', 'active', ?, ?, 0)",
    )
    .bind(SEED_AT)
    .bind(SEED_AT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let artifact_location = sqlx::query(
        "INSERT INTO artifact_locations (artifact_handle_id, kind, value, observed_at) \
         VALUES (?, 'staging', 'commit-locked.mkv', ?)",
    )
    .bind(handle)
    .bind(SEED_AT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let verification = sqlx::query(
        "INSERT INTO artifact_verifications (artifact_handle_id, artifact_location_id, path, \
         worker_id, status, expected_size_bytes, expected_checksum, observed_size_bytes, \
         observed_checksum, report, started_at, finished_at) \
         VALUES (?, ?, 'commit-locked.mkv', ?, 'succeeded', 1, 'scan-hash', 1, 'scan-hash', \
         '{}', ?, ?)",
    )
    .bind(handle)
    .bind(artifact_location)
    .bind(worker)
    .bind(SEED_AT)
    .bind(SEED_AT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let record = sqlx::query(
        "INSERT INTO artifact_commit_records (artifact_handle_id, source_file_version_id, \
         verification_id, target_path, state, report, started_at, placement_intent) \
         VALUES (?, ?, ?, 'committed/commit-locked.mkv', 'pending', '{}', ?, 'retained')",
    )
    .bind(handle)
    .bind(version)
    .bind(verification)
    .bind(SEED_AT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    (handle, verification, record)
}

/// Pin `location` as the staging location of a fenced artifact commit intent
/// (ADR 0074) in `state`: the lock scan completion must respect.
async fn seed_completion_artifact_intent(fixture: &Fixture, location: u64, state: &str) -> i64 {
    let pool = fixture.cp.pool_for_test();
    let location = i64::try_from(location).unwrap();
    let root = i64::try_from(fixture.root_id.0).unwrap();
    let node = i64::try_from(fixture.node_id.0).unwrap();
    let version: i64 =
        sqlx::query_scalar("SELECT file_version_id FROM file_locations WHERE id = ?")
            .bind(location)
            .fetch_one(pool)
            .await
            .unwrap();
    let (handle, verification, record) = seed_artifact_commit_record(pool, version).await;
    let intent = sqlx::query(
        "INSERT INTO artifact_commit_intents (commit_record_id, artifact_handle_id, \
         source_file_version_id, verification_id, staging_location_id, staging_location_epoch, \
         source_storage_root_id, source_provider_relative_locator, target_storage_root_id, \
         target_root_epoch, target_provider_relative_locator, owner_node_id, expected_facts, \
         state, requested_at) \
         VALUES (?, ?, ?, ?, ?, 0, ?, 'commit-locked.mkv', ?, 0, 'committed/commit-locked.mkv', \
         ?, '{\"size_bytes\":1,\"content_hash\":\"scan-hash\"}', 'pending', ?)",
    )
    .bind(record)
    .bind(handle)
    .bind(version)
    .bind(verification)
    .bind(location)
    .bind(root)
    .bind(root)
    .bind(node)
    .bind(SEED_AT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    if state != "pending" {
        // Shape CHECK (migration 0043): authorized and recovery_required carry a
        // 32-byte fence, authorized_at and the owner incarnation;
        // recovery_required also carries terminal_at.
        let terminal_at = (state == "recovery_required").then_some(SEED_AT);
        sqlx::query(
            "UPDATE artifact_commit_intents SET state = ?, commit_fence = zeroblob(32), \
             authorized_at = ?, owner_incarnation_id = ?, terminal_at = ? WHERE id = ?",
        )
        .bind(state)
        .bind(SEED_AT)
        .bind(fixture.incarnation_id.to_string())
        .bind(terminal_at)
        .bind(intent)
        .execute(pool)
        .await
        .unwrap();
    }
    intent
}

async fn lifecycle_snapshot(fixture: &Fixture, id: ScanSessionId) -> LifecycleSnapshot {
    LifecycleSnapshot {
        session: fixture.cp.scan_session(id).await.unwrap(),
        observations: observation_count(&fixture.cp, id).await,
        events: total_event_count(&fixture.cp).await,
        replays: replay_count(&fixture.cp).await,
        routing: routing_counts(&fixture.cp).await,
        reconciliation_pointer: reconciliation_pointer(&fixture.cp, fixture.root_id).await,
    }
}

async fn assert_lifecycle_unchanged(
    fixture: &Fixture,
    id: ScanSessionId,
    before: &LifecycleSnapshot,
) {
    assert_eq!(fixture.cp.scan_session(id).await.unwrap(), before.session);
    assert_eq!(
        observation_count(&fixture.cp, id).await,
        before.observations
    );
    assert_eq!(total_event_count(&fixture.cp).await, before.events);
    assert_eq!(replay_count(&fixture.cp).await, before.replays);
    assert_eq!(routing_counts(&fixture.cp).await, before.routing);
    assert_eq!(
        reconciliation_pointer(&fixture.cp, fixture.root_id).await,
        before.reconciliation_pointer
    );
}

async fn routing_counts(cp: &crate::ControlPlane) -> (i64, i64) {
    let tickets = sqlx::query_scalar("SELECT COUNT(*) FROM tickets")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let leases = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    (tickets, leases)
}

async fn event_count(cp: &crate::ControlPlane, kind: EventKind) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE kind = ?")
        .bind(kind.as_str())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn total_event_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM events")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn session_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM scan_sessions")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn observation_count(cp: &crate::ControlPlane, id: ScanSessionId) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM scan_observations WHERE scan_session_id = ?")
        .bind(i64::try_from(id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn scan_progress(cp: &crate::ControlPlane, id: ScanSessionId) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(id.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap()
}

async fn completed_replay_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM remote_idempotency_keys WHERE status = 'completed'")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn replay_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM remote_idempotency_keys")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn replay_rows_for_key(cp: &crate::ControlPlane, key: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM remote_idempotency_keys WHERE idempotency_key LIKE ?")
        .bind(format!("%:{key}"))
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn assert_conflict_replay(cp: &crate::ControlPlane, key: &str) {
    let response: String = sqlx::query_scalar(
        "SELECT response_json FROM remote_idempotency_keys \
         WHERE idempotency_key LIKE ? AND status = 'completed'",
    )
    .bind(format!("%:{key}"))
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    let replay: RemoteMutationReplay = serde_json::from_str(&response).unwrap();
    let RemoteMutationReplay::Error { code, .. } = replay else {
        panic!("expected a replayed error")
    };
    assert_eq!(code, ErrorCode::Conflict.as_str());
}

async fn reconciliation_pointer(cp: &crate::ControlPlane, root: StorageRootId) -> Option<i64> {
    sqlx::query_scalar("SELECT last_scan_session_id FROM library_roots WHERE id = ?")
        .bind(i64::try_from(root.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn location_retirement(
    cp: &crate::ControlPlane,
    location: u64,
) -> (Option<OffsetDateTime>, i64, Option<ScanSessionId>) {
    let row: (Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT retired_at, epoch, retired_by_scan_session_id FROM file_locations WHERE id = ?",
    )
    .bind(i64::try_from(location).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    (
        row.0.map(|value| {
            OffsetDateTime::parse(
                &value,
                &time::format_description::well_known::Iso8601::DEFAULT,
            )
            .unwrap()
        }),
        row.1,
        row.2.map(|id| ScanSessionId(u64::try_from(id).unwrap())),
    )
}

async fn file_location_event_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE kind LIKE 'file_location.%'")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn install_abort_trigger(cp: &crate::ControlPlane, table: &str, name: &str) {
    sqlx::query(&format!(
        "CREATE TRIGGER {name} BEFORE INSERT ON {table} \
         BEGIN SELECT RAISE(ABORT, 'forced rollback'); END"
    ))
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

async fn drop_trigger(cp: &crate::ControlPlane, name: &str) {
    sqlx::query(&format!("DROP TRIGGER {name}"))
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

fn assert_unknown_rejected<T>(value: T)
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let mut json = serde_json::to_value(value).unwrap();
    json["unexpected"] = json!(true);
    assert!(serde_json::from_value::<T>(json).is_err());
}

/// Batch-time publication and mixed-ledger completion (ADR 0144).
mod batch_publication {
    use voom_core::{FileVersionId, MediaSnapshotId, ScanObservationEvidence, ScanSidecarEvidence};
    use voom_store::repo::scan::sessions::{NewScanObservationBatch, SqliteScanSessionRepo};

    use super::*;
    use crate::policy::PolicyInputFromScanInput;

    /// One observation; `payload` marks its probe snapshot, `None` is presence only.
    fn seen(locator: &str, content: char, payload: Option<&str>) -> ScanObservation {
        ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new(locator.to_owned()).unwrap(),
            provider_object_identity: format!("object-{locator}"),
            size_bytes: 1,
            modified_at: T0,
            stability_started_at: T0,
            stability_confirmed_at: T0,
            evidence: payload.map(|payload| ScanObservationEvidence {
                content_hash: format!("blake3:{}", content.to_string().repeat(64)),
                size_bytes: 1,
                modified_at: "1970-01-01T00:00:00Z".to_owned(),
                file_key: None,
                sidecars: Vec::new(),
                probe_snapshot: json!({
                    "payload": payload,
                    "streams": [{"index": 0, "kind": "video", "codec_name": "h264"}]
                }),
                hash_source: None,
            }),
        }
    }

    fn with_sidecar(mut file: ScanObservation, locator: &str, content: char) -> ScanObservation {
        file.evidence
            .as_mut()
            .unwrap()
            .sidecars
            .push(ScanSidecarEvidence {
                provider_relative_locator: locator.to_owned(),
                role: "external_subtitle".to_owned(),
                blake3_hex: content.to_string().repeat(64),
                size_bytes: 1,
            });
        file
    }

    /// Starts a scan that finds `files`.
    async fn find(fixture: &Fixture, files: Vec<ScanObservation>) -> ScanSessionId {
        let session = fixture
            .cp
            .request_scan_session(fixture.root_id, 30)
            .await
            .unwrap()
            .id;
        let key = |step: &str| format!("{step}-{session}");
        fixture
            .cp
            .start_scan_session(start_input(fixture, session, &key("start")))
            .await
            .unwrap();
        fixture
            .cp
            .accept_scan_observation_batch(batch_of(fixture, session, 0, &key("batch"), files))
            .await
            .unwrap();
        session
    }

    /// Runs a scan that is stopped before it looks for missing files.
    async fn scan(fixture: &Fixture, files: Vec<ScanObservation>) {
        let session = find(fixture, files).await;
        let stop = ScanTerminalReason::new("enough").unwrap();
        fixture.cp.cancel_scan_session(session, stop).await.unwrap();
    }

    /// Runs a whole scan and returns how many missing files it found.
    async fn whole_scan(fixture: &Fixture, files: Vec<ScanObservation>) -> u64 {
        let count = u64::try_from(files.len()).unwrap();
        let session = find(fixture, files).await;
        let key = format!("done-{session}");
        fixture
            .cp
            .complete_scan_session(complete_input(fixture, session, &key, Some(0), count))
            .await
            .unwrap()
            .retired_location_count
    }

    /// Every location as `<path> <first letter of the hash> <file asset>`, with the main file of
    /// its bundle, and `-` in front when it is retired.
    async fn files(cp: &crate::ControlPlane) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT iif(location.retired_at IS NULL, '', '-') || provider_relative_locator || ' ' \
             || substr(content_hash, 8, 1) || ' ' || version.file_asset_id || coalesce( \
               (SELECT ' of ' || main.file_asset_id FROM asset_bundle_members AS member \
                JOIN asset_bundle_members AS main ON main.bundle_id = member.bundle_id \
                AND main.role = 'primary_video' \
                WHERE member.file_asset_id = version.file_asset_id), '') \
             FROM file_locations AS location \
             JOIN file_versions AS version ON version.id = file_version_id ORDER BY location.id",
        )
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn changed_files_become_new_files_and_the_scan_goes_on() {
        let fixture = fixture().await;
        let main = |content| seen("a.mkv", content, Some("a"));
        let other = || seen("b.mkv", 'b', Some("b"));
        scan(
            &fixture,
            vec![with_sidecar(main('a'), "a.srt", '5'), other()],
        )
        .await;
        assert_eq!(
            files(&fixture.cp).await,
            ["a.mkv a 1 of 1", "a.srt 5 2 of 1", "b.mkv b 3"]
        );

        // The main file changed, and its sidecar goes with the new one.
        scan(
            &fixture,
            vec![with_sidecar(main('c'), "a.srt", '5'), other()],
        )
        .await;
        assert_eq!(
            files(&fixture.cp).await,
            [
                "-a.mkv a 1 of 1",
                "a.srt 5 2 of 4",
                "b.mkv b 3",
                "a.mkv c 4 of 4"
            ]
        );

        // The sidecar changed.
        let same = || with_sidecar(main('c'), "a.srt", '7');
        scan(&fixture, vec![same(), other()]).await;
        let expected = [
            "-a.mkv a 1 of 1",
            "-a.srt 5 2 of 4",
            "b.mkv b 3",
            "a.mkv c 4 of 4",
            "a.srt 7 5 of 4",
        ];
        assert_eq!(files(&fixture.cp).await, expected);
        scan(&fixture, vec![same(), other()]).await;
        assert_eq!(files(&fixture.cp).await, expected);
    }

    #[tokio::test]
    async fn a_renamed_file_that_was_deleted_later_is_a_new_file_when_it_comes_back() {
        let fixture = fixture().await;
        let file = |path, content, ino| {
            let mut file = seen(path, content, Some("film"));
            file.evidence.as_mut().unwrap().file_key = Some(voom_core::FileKeyFacts {
                dev: 1,
                ino,
                nlink: 1,
            });
            file
        };
        let new = || file("film.mkv", 'b', 2);
        whole_scan(&fixture, vec![file("film.mkv", 'a', 1)]).await;
        whole_scan(&fixture, vec![new(), file("film.old.mkv", 'a', 1)]).await;
        assert_eq!(whole_scan(&fixture, vec![new()]).await, 1);
        whole_scan(&fixture, vec![new(), file("film.back.mkv", 'a', 1)]).await;

        assert_eq!(
            files(&fixture.cp).await,
            [
                "-film.mkv a 1",
                "film.mkv b 2",
                "-film.old.mkv a 1",
                "film.back.mkv a 3"
            ]
        );
    }

    /// Issue #1342: the second scan retired the sidecars, and the third one added them as new files.
    #[tokio::test]
    async fn sidecars_keep_their_records_over_repeated_scans() {
        let fixture = fixture().await;
        let main = || seen("a.mkv", 'a', Some("a"));
        let both = || with_sidecar(with_sidecar(main(), "a.srt", '5'), "a.de.srt", '6');
        let other = || with_sidecar(seen("b.mkv", 'b', Some("b")), "b.srt", '7');
        let expected = [
            "a.mkv a 1 of 1",
            "a.srt 5 2 of 1",
            "a.de.srt 6 3 of 1",
            "b.mkv b 4 of 4",
            "b.srt 7 5 of 4",
        ];
        for _ in 0..3 {
            assert_eq!(whole_scan(&fixture, vec![both(), other()]).await, 0);
            assert_eq!(files(&fixture.cp).await, expected);
        }

        // Without usable facts of the main file, nothing is known about its sidecars.
        let unusable = seen("a.mkv", 'a', None);
        assert_eq!(whole_scan(&fixture, vec![unusable, other()]).await, 0);
        assert_eq!(files(&fixture.cp).await, expected);

        // The same holds for a main file that could not be read.
        let session = find(&fixture, vec![other()]).await;
        let mut input = complete_input(&fixture, session, "unread", Some(0), 1);
        input.unread = vec![ProviderRelativeLocator::new("a.mkv".to_owned()).unwrap()];
        let completed = fixture.cp.complete_scan_session(input).await.unwrap();
        assert_eq!(completed.retired_location_count, 0);
        assert_eq!(files(&fixture.cp).await, expected);

        // One sidecar was deleted, and then the other main file with its sidecar.
        let one = || with_sidecar(main(), "a.srt", '5');
        assert_eq!(whole_scan(&fixture, vec![one(), other()]).await, 1);
        assert_eq!(whole_scan(&fixture, vec![one()]).await, 2);
        assert_eq!(
            files(&fixture.cp).await,
            [
                "a.mkv a 1 of 1",
                "a.srt 5 2 of 1",
                "-a.de.srt 6 3 of 1",
                "-b.mkv b 4 of 4",
                "-b.srt 7 5 of 4"
            ]
        );
    }

    fn with_audio(film: ScanObservation, content: char) -> ScanObservation {
        let mut film = with_sidecar(film, AUDIO, content);
        let sidecars = &mut film.evidence.as_mut().unwrap().sidecars;
        sidecars.last_mut().unwrap().role = "external_audio".to_owned();
        film
    }

    const AUDIO: &str = "s2/a.audio-1.opus.ogg";

    /// Records file 2 as the finished extraction of a commentary of file 1. The output row refers to
    /// the bundle member, so that this cannot be deleted.
    async fn extracted(fixture: &Fixture) {
        let rows = "UPDATE asset_bundle_members SET role = 'commentary_audio' \
               WHERE file_asset_id = 2; \
             INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
               VALUES (900, 2, '1970-01-01T00:00:00Z', '{}'); \
             INSERT INTO audio_extract_operations (id, operation_key, source_file_version_id, \
               source_bundle_id, source_media_snapshot_id, state, created_at, finished_at) \
               SELECT 900, 'k', 1, bundle_id, (SELECT min(id) FROM media_snapshots), 'committed', \
               '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z' \
               FROM asset_bundle_members WHERE file_asset_id = 2; \
             INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, \
               source_snapshot_stream_id, source_provider_stream_index, bundle_role, target_path, \
               result_file_asset_id, result_file_version_id, result_file_location_id, \
               result_media_snapshot_id, bundle_member_id) \
               SELECT 900, 0, 's', 0, 'commentary_audio', '/t/a.ogg', 2, 2, 2, 900, id \
               FROM asset_bundle_members WHERE file_asset_id = 2;";
        sqlx::raw_sql(rows)
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
    }

    /// Issue #1359: scans did not list extracted audio, so they retired it.
    #[tokio::test]
    async fn extracted_audio_keeps_its_record_until_the_file_is_gone() {
        let fixture = fixture().await;
        let film = |content| seen("s2/a.mkv", content, Some("a"));
        whole_scan(&fixture, vec![with_sidecar(film('a'), AUDIO, '5')]).await;
        extracted(&fixture).await;
        let audio = format!("{AUDIO} 5 2 of 1");

        // Unchanged, found beside a film of the same name in another folder, and after another film
        // took the place of the old one.
        let other = || seen("s1/a.mkv", 'b', Some("b"));
        for (retired, scanned) in [
            (0, vec![with_audio(film('a'), '5')]),
            (0, vec![with_audio(other(), '5'), film('a')]),
            (0, vec![other(), with_audio(film('c'), '5')]),
        ] {
            assert_eq!(whole_scan(&fixture, scanned).await, retired);
            assert!(files(&fixture.cp).await.contains(&audio));
        }
        let role: String =
            sqlx::query_scalar("SELECT role FROM asset_bundle_members WHERE file_asset_id = 2")
                .fetch_one(fixture.cp.pool_for_test())
                .await
                .unwrap();
        assert_eq!(role, "commentary_audio");

        assert_eq!(whole_scan(&fixture, vec![other(), film('c')]).await, 1);
        assert!(files(&fixture.cp).await.contains(&format!("-{audio}")));
    }

    #[tokio::test]
    async fn only_known_audio_beside_a_film_is_recorded() {
        let fixture = fixture().await;
        let film = || seen("s2/a.mkv", 'a', Some("a"));
        whole_scan(&fixture, vec![with_audio(film(), '5')]).await;
        assert_eq!(files(&fixture.cp).await, ["s2/a.mkv a 1"]);

        whole_scan(&fixture, vec![with_sidecar(film(), AUDIO, '5')]).await;
        extracted(&fixture).await;
        whole_scan(&fixture, vec![with_audio(film(), '6')]).await;
        assert_eq!(
            files(&fixture.cp).await,
            ["s2/a.mkv a 1 of 1".to_owned(), format!("-{AUDIO} 5 2 of 1")]
        );
    }

    /// The film was converted beside itself and has a newer version. Its audio does not stop a scan.
    #[tokio::test]
    async fn audio_beside_a_film_with_a_newer_version_does_not_stop_the_scan() {
        let fixture = fixture().await;
        let film = || seen("s2/a.mkv", 'a', Some("a"));
        whole_scan(&fixture, vec![with_sidecar(film(), AUDIO, '5')]).await;
        extracted(&fixture).await;
        let newer = "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, \
               produced_by, produced_from_version_id, created_at) \
               VALUES (900, 1, 'blake3:cc', 1, 'transcode', 1, '1970-01-01T00:00:00Z'); \
             INSERT INTO file_locations (id, file_version_id, observed_at, address_state, \
               storage_root_id, provider_relative_locator) \
               SELECT 900, 900, observed_at, address_state, storage_root_id, 's2/a.2.mkv' \
               FROM file_locations WHERE id = 1";
        sqlx::raw_sql(newer)
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
        scan(&fixture, vec![with_audio(film(), '5')]).await;
        assert!(
            files(&fixture.cp)
                .await
                .contains(&format!("{AUDIO} 5 2 of 1"))
        );
    }

    /// Records version 900 as the conversion of `s2/a.mkv`, located at `s2/a.2.mkv`. `replaced`
    /// means that the result took the place of the original, which is held elsewhere.
    async fn converted(fixture: &Fixture, replaced: bool) {
        let newer = "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, \
               produced_by, produced_from_version_id, created_at) \
               SELECT 900, 1, 'blake3:' || replace(hex(zeroblob(32)), '0', 'c'), 1, 'transcode', \
               1, '1970-01-01T00:00:00Z'; \
             INSERT INTO file_locations (id, file_version_id, observed_at, address_state, \
               storage_root_id, provider_relative_locator) \
               SELECT 900, 900, observed_at, address_state, storage_root_id, 's2/a.2.mkv' \
               FROM file_locations WHERE id = 1";
        let in_place = "UPDATE file_locations SET retired_at = '1970-01-01T00:00:00Z' WHERE id = 1; \
             UPDATE file_locations SET provider_relative_locator = 's2/a.mkv' WHERE id = 900";
        for sql in [newer].into_iter().chain(replaced.then_some(in_place)) {
            sqlx::raw_sql(sql)
                .execute(fixture.cp.pool_for_test())
                .await
                .unwrap();
        }
    }

    /// A subtitle beside a converted film, found before or after the conversion, or changed since.
    #[tokio::test]
    async fn a_subtitle_beside_a_converted_film_is_recorded() {
        const SRT: &str = "s2/a.srt";
        for replaced in [false, true] {
            for (before, after) in [(Some('5'), '5'), (None, '5'), (Some('5'), '7')] {
                let case = format!("replaced {replaced}, before {before:?}, after {after}");
                let fixture = fixture().await;
                let original = || seen("s2/a.mkv", 'a', Some("a"));
                let first = before.map_or_else(original, |srt| with_sidecar(original(), SRT, srt));
                whole_scan(&fixture, vec![first]).await;
                converted(&fixture, replaced).await;
                let film = || {
                    let content = if replaced { 'c' } else { 'a' };
                    with_sidecar(seen("s2/a.mkv", content, Some("a")), SRT, after)
                };

                for _ in 0..2 {
                    whole_scan(&fixture, vec![film()]).await;
                }

                let live: Vec<_> = files(&fixture.cp)
                    .await
                    .into_iter()
                    .filter(|file| file.starts_with(SRT))
                    .collect();
                let asset = if before == Some('5') && after == '7' {
                    3
                } else {
                    2
                };
                assert_eq!(live, [format!("{SRT} {after} {asset} of 1")], "{case}");
            }
        }
    }

    #[tokio::test]
    async fn a_sidecar_stays_when_its_file_is_replaced_under_another_name() {
        let fixture = fixture().await;
        let old = with_sidecar(seen("a.avi", 'a', Some("old")), "a.srt", '5');
        scan(&fixture, vec![old]).await;

        let new = with_sidecar(seen("a.mkv", 'b', Some("new")), "a.srt", '5');
        scan(&fixture, vec![new]).await;

        assert_eq!(
            files(&fixture.cp).await,
            ["a.avi a 1 of 1", "a.srt 5 2 of 3", "a.mkv b 3 of 3"]
        );
    }

    #[tokio::test]
    async fn a_changed_file_in_use_is_recorded_by_a_later_scan() {
        let fixture = fixture().await;
        let file = |content| with_sidecar(seen("a.mkv", content, Some("a")), "a.srt", '5');
        let other = |content| with_sidecar(seen("b.mkv", 'b', Some("b")), "b.srt", content);
        scan(&fixture, vec![file('a'), other('7')]).await;
        let before = files(&fixture.cp).await;
        assert_eq!(before.len(), 4);
        let intent = seed_completion_artifact_intent(&fixture, 1, "pending").await;
        // The delivery uses only location 1, then only version 1, and then the sidecar.
        for (location, version, main, sidecar) in
            [(1, 3, 'c', '7'), (3, 1, 'c', '7'), (4, 4, 'a', 'c')]
        {
            sqlx::query(
                "UPDATE artifact_commit_intents SET staging_location_id = ?, \
                 source_file_version_id = ? WHERE id = ?",
            )
            .bind(location)
            .bind(version)
            .bind(intent)
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();

            scan(&fixture, vec![file(main), other(sidecar)]).await;

            assert_eq!(files(&fixture.cp).await, before, "location {location}");
        }
        sqlx::query("DELETE FROM artifact_commit_intents")
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();

        scan(&fixture, vec![file('c'), other('c')]).await;

        assert_eq!(files(&fixture.cp).await.len(), 6);
    }

    #[tokio::test]
    async fn a_whole_scan_records_a_changed_file_unless_a_replacement_needs_it() {
        let fixture = fixture().await;
        whole_scan(&fixture, vec![seen("a.mkv", 'a', Some("a"))]).await;
        let missing = whole_scan(&fixture, vec![seen("a.mkv", 'c', Some("c"))]).await;
        assert_eq!(missing, 0);
        let before = files(&fixture.cp).await;
        sqlx::query(
            "INSERT INTO original_swaps (id, state, stuck, reason, file_asset_id, \
             original_version_id, converted_version_id, check_ticket_id, storage_root_id, \
             original_locator, held_locator, converted_root_id, converted_locator, title_locator, \
             undone_locator, requested_at, changed_at) \
             SELECT 1, 'replacing', 1, 'stopped', 2, 2, 2, 1, id, 'a.mkv', 'h', id, 'c', 'a.mkv', \
             'u', ?1, ?1 FROM library_roots WHERE id = ?2",
        )
        .bind(SEED_AT)
        .bind(i64::try_from(fixture.root_id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();

        assert_eq!(before, ["-a.mkv a 1", "a.mkv c 2"]);
        for state in ["replacing", "held", "deleting", "deleted"] {
            let set = "UPDATE original_swaps SET state = ?1, stuck = ?1 = 'replacing', \
                       held_at = requested_at";
            sqlx::query(set)
                .bind(state)
                .execute(fixture.cp.pool_for_test())
                .await
                .unwrap();

            let missing = whole_scan(&fixture, vec![seen("a.mkv", 'b', Some("b"))]).await;

            assert_eq!(missing, 0);
            let kept = files(&fixture.cp).await == before;
            assert_eq!(kept, state != "deleted", "{state}");
            if state == "replacing" {
                publish_inventory(&fixture, &["a"], vec![]).await;
                let held:Option<i64> = sqlx::query_scalar("SELECT withheld_location_id FROM inventory_entries WHERE provider_relative_locator='a.mkv'").fetch_one(fixture.cp.pool_for_test()).await.unwrap();
                assert_eq!(held, Some(2));
                assert_eq!(files(&fixture.cp).await, before);
            }
        }
    }

    #[tokio::test]
    async fn a_whole_scan_goes_back_to_the_original_of_a_lost_converted_file() {
        for (left, now_there) in [
            (None, vec!["a.mkv a 1", "-out/a.mkv b 1"]),
            (
                Some(seen("out/a.mkv", 'c', Some("c"))),
                vec!["a.mkv a 1", "-out/a.mkv b 1", "out/a.mkv c 2"],
            ),
        ] {
            let fixture = fixture().await;
            let original = || seen("a.mkv", 'a', Some("a"));
            whole_scan(&fixture, vec![original()]).await;
            for sql in [
                "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, \
                 produced_by, produced_from_version_id, created_at) \
                 SELECT 2, 1, 'blake3:' || replace(substr(content_hash, 8), 'a', 'b'), 1, 'transcode', 1, created_at \
                 FROM file_versions",
                "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
                 provider_relative_locator, observed_at) \
                 SELECT 2, 'rooted', storage_root_id, 'out/a.mkv', observed_at \
                 FROM file_locations",
            ] {
                sqlx::query(sql)
                    .execute(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            let active = || async {
                let asset = voom_core::FileAssetId(1);
                let found = fixture
                    .cp
                    .identity()
                    .list_file_versions_by_asset(asset)
                    .await;
                let live = found
                    .unwrap()
                    .into_iter()
                    .filter(|v| v.retired_at.is_none());
                live.map(|version| version.id.0).max()
            };
            let converted = || seen("out/a.mkv", 'b', Some("b"));
            whole_scan(&fixture, vec![original(), converted()]).await;
            assert_eq!(active().await, Some(2));

            whole_scan(&fixture, [original()].into_iter().chain(left).collect()).await;

            assert_eq!(active().await, Some(1));
            assert_eq!(files(&fixture.cp).await, now_there);
        }
    }

    fn batch_of(
        fixture: &Fixture,
        session: ScanSessionId,
        sequence: u64,
        key: &str,
        observations: Vec<ScanObservation>,
    ) -> RemoteScanBatchInput {
        let hash = char::from_digit(u32::try_from(sequence).unwrap() + 1, 10).unwrap();
        RemoteScanBatchInput {
            observations,
            ..batch_input(fixture, session, sequence, key, hash)
        }
    }

    /// Accept a batch the way a completion-only build does: mark 0, nothing published.
    pub(super) async fn accept_legacy_batch(fixture: &Fixture, input: RemoteScanBatchInput) {
        let pool = fixture.cp.pool_for_test();
        let mut tx = voom_store::test_support::begin_test_tx(pool).await.unwrap();
        let guard: String = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE name = 'scan_observation_batches_no_update'",
        )
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        SqliteScanSessionRepo::new(pool.clone().into())
            .accepted_batch_in_tx(
                &mut tx,
                NewScanObservationBatch {
                    scan_session_id: input.scan_session_id,
                    sequence: input.sequence,
                    request_hash: input.request_hash,
                    observations: input.observations,
                    accepted_at: T0,
                    next_progress_deadline_at: T0 + Duration::seconds(30),
                },
            )
            .await
            .unwrap();
        sqlx::query("DROP TRIGGER scan_observation_batches_no_update")
            .execute(&mut **tx)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE scan_observation_batches SET published_at_acceptance = 0 \
         WHERE scan_session_id = ? AND sequence = ?",
        )
        .bind(i64::try_from(input.scan_session_id.0).unwrap())
        .bind(i64::try_from(input.sequence).unwrap())
        .execute(&mut **tx)
        .await
        .unwrap();
        sqlx::query(&guard).execute(&mut **tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    async fn marks(cp: &crate::ControlPlane, session: ScanSessionId) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT published_at_acceptance FROM scan_observation_batches \
         WHERE scan_session_id = ? ORDER BY sequence",
        )
        .bind(i64::try_from(session.0).unwrap())
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap()
    }

    /// The `payload` marker of every snapshot, in creation order.
    async fn published(cp: &crate::ControlPlane) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT json_extract(payload, '$.payload') FROM media_snapshots ORDER BY id",
        )
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap()
    }

    async fn live_locators(cp: &crate::ControlPlane) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT provider_relative_locator FROM file_locations \
         WHERE retired_at IS NULL ORDER BY provider_relative_locator",
        )
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn batch_publication_replays_without_new_facts() {
        let fixture = fixture().await;
        let session = running_session(&fixture, 30).await.id;
        let first = batch_of(
            &fixture,
            session,
            0,
            "first",
            vec![seen("a.mkv", 'a', Some("a0"))],
        );
        let outcome = fixture
            .cp
            .accept_scan_observation_batch(first.clone())
            .await
            .unwrap();

        assert_eq!(published(&fixture.cp).await, ["a0"]);
        assert_eq!(live_locators(&fixture.cp).await, ["a.mkv"]);
        assert_eq!(marks(&fixture.cp, session).await, [1]);
        assert_eq!(
            fixture.cp.scan_session(session).await.unwrap().status,
            ScanSessionStatus::Running
        );

        fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                1,
                "second",
                vec![seen("b.mkv", 'b', Some("b1"))],
            ))
            .await
            .unwrap();
        let events = total_event_count(&fixture.cp).await;
        let progress = scan_progress(&fixture.cp, session).await;

        let exact = fixture
            .cp
            .accept_scan_observation_batch(first.clone())
            .await
            .unwrap();
        let ledger = fixture
            .cp
            .accept_scan_observation_batch(RemoteScanBatchInput {
                idempotency_key: "first-again".to_owned(),
                ..first
            })
            .await
            .unwrap();

        assert_eq!(exact, outcome);
        assert_eq!(ledger, outcome);
        assert_eq!(published(&fixture.cp).await, ["a0", "b1"]);
        assert_eq!(total_event_count(&fixture.cp).await, events);
        assert_eq!(scan_progress(&fixture.cp, session).await, progress);
    }

    #[tokio::test]
    async fn one_published_file_is_planned_while_its_scan_runs() {
        let fixture = fixture().await;
        let session = running_session(&fixture, 30).await.id;
        let work = || async {
            let mut counts = Vec::new();
            for table in ["jobs", "tickets", "leases", "issues"] {
                let query = format!("SELECT COUNT(*) FROM {table}");
                let count: i64 = sqlx::query_scalar(&query)
                    .fetch_one(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
                counts.push(count);
            }
            counts
        };
        let before = work().await;
        fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                0,
                "first",
                vec![seen("a.mp4", 'a', Some("a0"))],
            ))
            .await
            .unwrap();
        assert_eq!(work().await, before);

        let (snapshot, version): (i64, i64) =
            sqlx::query_as("SELECT id, file_version_id FROM media_snapshots")
                .fetch_one(fixture.cp.pool_for_test())
                .await
                .unwrap();
        let input = fixture
            .cp
            .create_policy_input_set_from_scan(PolicyInputFromScanInput {
                slug: "early".to_owned(),
                file_version_id: FileVersionId(u64::try_from(version).unwrap()),
                media_snapshot_id: MediaSnapshotId(u64::try_from(snapshot).unwrap()),
                container: "mp4".to_owned(),
                video_codec: "h264".to_owned(),
            })
            .await
            .unwrap();
        let policy = fixture
            .cp
            .create_policy_document(
                "early",
                "policy \"early\" {\n  phase one {\n    container mkv\n  }\n}\n",
            )
            .await
            .unwrap();
        let report = fixture
            .cp
            .generate_compliance_report(policy.version.id, input.input_set_id)
            .await
            .unwrap();

        assert_eq!(report.plan.nodes.len(), 1);
        assert_eq!(work().await, before);
        assert_eq!(
            fixture.cp.scan_session(session).await.unwrap().status,
            ScanSessionStatus::Running
        );
    }

    #[tokio::test]
    async fn simultaneous_submissions_of_one_batch_publish_once() {
        let fixture = fixture().await;
        let session = running_session(&fixture, 30).await.id;
        let submit = |key: &str| {
            fixture.cp.accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                0,
                key,
                vec![seen("a.mkv", 'a', Some("a0"))],
            ))
        };

        let (left, right) = tokio::join!(submit("left"), submit("right"));

        assert_eq!(left.unwrap(), right.unwrap());
        assert_eq!(published(&fixture.cp).await, ["a0"]);
        assert_eq!(marks(&fixture.cp, session).await, [1]);
        assert_eq!(
            event_count(&fixture.cp, EventKind::ScanObservationBatchAccepted).await,
            1
        );
        for key in ["left", "right"] {
            assert_eq!(replay_rows_for_key(&fixture.cp, key).await, 1);
        }
    }

    #[tokio::test]
    async fn batch_publication_error_rolls_back_before_replay() {
        let fixture = fixture().await;
        let session = running_session(&fixture, 30).await.id;
        fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                0,
                "good",
                vec![with_sidecar(seen("a.mkv", 'a', Some("a0")), "a.srt", '5')],
            ))
            .await
            .unwrap();
        fixture
            .cp
            .complete_scan_session(complete_input(&fixture, session, "done", Some(0), 1))
            .await
            .unwrap();
        let requested = fixture
            .cp
            .request_scan_session(fixture.root_id, 30)
            .await
            .unwrap()
            .id;
        fixture
            .cp
            .start_scan_session(start_input(&fixture, requested, "start-again"))
            .await
            .unwrap();
        let events = total_event_count(&fixture.cp).await;
        // The first row is publishable; the second has the main file of another one as a sidecar.
        let rejected = batch_of(
            &fixture,
            requested,
            0,
            "conflict",
            vec![
                seen("new.mkv", 'c', Some("new")),
                with_sidecar(seen("b.mkv", 'b', Some("wrong")), "a.mkv", 'a'),
            ],
        );

        for _ in 0..2 {
            let error = fixture
                .cp
                .accept_scan_observation_batch(rejected.clone())
                .await
                .unwrap_err();
            assert_eq!(error.error_code(), ErrorCode::Conflict);
            assert!(
                error.to_string().contains("is the main file of bundle"),
                "unexpected: {error}"
            );
            assert_eq!(scan_progress(&fixture.cp, requested).await, (0, 0, 0));
            assert!(marks(&fixture.cp, requested).await.is_empty());
            assert_eq!(observation_count(&fixture.cp, requested).await, 0);
            assert_eq!(live_locators(&fixture.cp).await, ["a.mkv", "a.srt"]);
            assert_eq!(published(&fixture.cp).await, ["a0"]);
            assert_eq!(total_event_count(&fixture.cp).await, events);
            assert_eq!(replay_rows_for_key(&fixture.cp, "conflict").await, 1);
        }

        fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                requested,
                0,
                "corrected",
                vec![seen("new.mkv", 'c', Some("new"))],
            ))
            .await
            .unwrap();
        assert_eq!(published(&fixture.cp).await, ["a0", "new"]);
    }

    #[tokio::test]
    async fn batch_publication_aborts_leave_nothing_and_free_the_key() {
        for (name, sql) in [
            (
                "snapshot event",
                "CREATE TRIGGER forced_abort BEFORE INSERT ON events \
             WHEN NEW.kind = 'media_snapshot.recorded' \
             BEGIN SELECT RAISE(ABORT, 'forced'); END",
            ),
            (
                "batch event",
                "CREATE TRIGGER forced_abort BEFORE INSERT ON events \
             WHEN NEW.kind = 'scan_session.observation_batch_accepted' \
             BEGIN SELECT RAISE(ABORT, 'forced'); END",
            ),
            (
                "replay completion",
                "CREATE TRIGGER forced_abort BEFORE UPDATE OF status ON remote_idempotency_keys \
             WHEN NEW.status = 'completed' BEGIN SELECT RAISE(ABORT, 'forced'); END",
            ),
        ] {
            let fixture = fixture().await;
            let session = running_session(&fixture, 30).await.id;
            let events = total_event_count(&fixture.cp).await;
            let input = batch_of(
                &fixture,
                session,
                0,
                "retry",
                vec![seen("a.mkv", 'a', Some("a0"))],
            );
            sqlx::query(sql)
                .execute(fixture.cp.pool_for_test())
                .await
                .unwrap();

            let error = fixture
                .cp
                .accept_scan_observation_batch(input.clone())
                .await
                .unwrap_err();

            assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{name}");
            assert!(marks(&fixture.cp, session).await.is_empty(), "{name}");
            assert_eq!(scan_progress(&fixture.cp, session).await, (0, 0, 0));
            assert!(published(&fixture.cp).await.is_empty(), "{name}");
            assert!(live_locators(&fixture.cp).await.is_empty(), "{name}");
            assert_eq!(total_event_count(&fixture.cp).await, events, "{name}");
            assert_eq!(replay_rows_for_key(&fixture.cp, "retry").await, 0, "{name}");

            drop_trigger(&fixture.cp, "forced_abort").await;
            fixture
                .cp
                .accept_scan_observation_batch(input)
                .await
                .unwrap();
            assert_eq!(marks(&fixture.cp, session).await, [1], "{name}");
            assert_eq!(published(&fixture.cp).await, ["a0"], "{name}");
            assert_eq!(
                event_count(&fixture.cp, EventKind::MediaSnapshotRecorded).await,
                1
            );
        }
    }

    async fn membership(cp: &crate::ControlPlane) -> Vec<Option<ScanSessionId>> {
        let ids: Vec<Option<i64>> = sqlx::query_scalar(
            "SELECT membership_session_id FROM inventory_entries ORDER BY provider_relative_locator",
        ).fetch_all(cp.pool_for_test()).await.unwrap();
        ids.into_iter()
            .map(|id| id.map(|v| ScanSessionId(u64::try_from(v).unwrap())))
            .collect()
    }

    #[tokio::test]
    async fn missing_inventory_page_replays_even_after_the_session_can_accept_it() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let key = start_input(&fixture, ScanSessionId(1), "too-soon");
        let page = vec![inventory_group("a")];
        let error = cp
            .stage_inventory_groups(key.clone(), page.clone())
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::NotFound);
        let (id, _) = start_reinventory(&fixture).await;
        assert_eq!(id, key.scan_session_id);
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "sighting",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        let retry = cp
            .stage_inventory_groups(key.clone(), page.clone())
            .await
            .unwrap_err();
        assert_eq!(retry.to_string(), error.to_string());
        let mut changed = key;
        changed.request_hash = "changed".to_owned();
        assert_eq!(
            cp.stage_inventory_groups(changed, vec![inventory_group("b")])
                .await
                .unwrap_err()
                .error_code(),
            ErrorCode::Conflict
        );
        let input = start_input(&fixture, id, "fresh-page");
        sqlx::query("CREATE TRIGGER forced_abort BEFORE INSERT ON inventory_groups BEGIN SELECT RAISE(ABORT,'test'); END")
            .execute(cp.pool_for_test()).await.unwrap();
        assert!(matches!(
            cp.stage_inventory_groups(input.clone(), page.clone()).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(replay_rows_for_key(cp, "fresh-page").await, 0);
        drop_trigger(cp, "forced_abort").await;
        for _ in 0..2 {
            assert_eq!(
                cp.stage_inventory_groups(input.clone(), page.clone())
                    .await
                    .unwrap(),
                1
            );
        }
        let partial = complete_input(&fixture, id, "wrong-count", Some(0), 1);
        assert_eq!(
            cp.complete_scoped_scan_session(partial, Some(0))
                .await
                .unwrap_err()
                .error_code(),
            ErrorCode::Conflict
        );
        assert_eq!(membership(cp).await, [None]);
        cp.fail_scan_session(fail_input(&fixture, id, "interrupted"))
            .await
            .unwrap();
        assert_eq!(membership(cp).await, [None]);
    }

    #[tokio::test]
    async fn inventory_filter_changes_are_replayable_even_after_restoring_the_root() {
        use voom_store::repo::library::library_roots::LibraryRootUpdate;

        let fixture = fixture().await;
        let cp = &fixture.cp;
        let (id, _) = start_reinventory(&fixture).await;
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "first",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        let key = start_input(&fixture, id, "policy-page");
        for exclude in [vec!["a.mkv".to_owned()], Vec::new()] {
            cp.libraries()
                .update_library_root(
                    fixture.root_id,
                    LibraryRootUpdate {
                        exclude_globs: Some(exclude),
                        ..Default::default()
                    },
                    cp.clock().now(),
                )
                .await
                .unwrap();
            let err = cp
                .stage_inventory_groups(key.clone(), vec![inventory_group("a")])
                .await
                .unwrap_err();
            assert_eq!(err.error_code(), ErrorCode::Conflict, "{err}");
            assert_eq!(replay_rows_for_key(cp, "policy-page").await, 1);
        }
        cp.stage_inventory_groups(
            start_input(&fixture, id, "fresh"),
            vec![inventory_group("a")],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn inventory_ticket_damage_can_be_repaired_without_consuming_the_page_key() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let (id, lease) = start_reinventory(&fixture).await;
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "first",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        let key = start_input(&fixture, id, "damaged-page");
        let ticket = i64::try_from(lease.ticket_id.0).unwrap();
        let original: String = sqlx::query_scalar("SELECT payload FROM tickets WHERE id=?")
            .bind(ticket)
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        for target in ["2", "0", "01", "9223372036854775808"] {
            sqlx::query("UPDATE tickets SET payload=json_set(?, '$.rendered_payload.scan_session_id', ?) WHERE id=?")
                .bind(&original).bind(target).bind(ticket)
                .execute(cp.pool_for_test()).await.unwrap();
            let err = cp
                .stage_inventory_groups(key.clone(), vec![inventory_group("a")])
                .await
                .unwrap_err();
            assert!(
                matches!(err, voom_core::VoomError::Database { .. }),
                "{err}"
            );
            assert_eq!(replay_rows_for_key(cp, "damaged-page").await, 0);
        }
        sqlx::query("UPDATE tickets SET payload=? WHERE id=?")
            .bind(original)
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        cp.stage_inventory_groups(key, vec![inventory_group("a")])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn expired_lease_rejections_outlive_the_current_lease_state() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let (id, lease) = start_reinventory(&fixture).await;
        let page = start_input(&fixture, id, "expired-page");
        let batch = batch_of(
            &fixture,
            id,
            0,
            "expired-batch",
            vec![seen("a.mkv", 'a', None)],
        );
        let done = complete_input(&fixture, id, "expired-complete", None, 0);
        let fail = fail_input(&fixture, id, "expired-fail");
        // Expire only the lease, keeping the session deadline open.
        sqlx::query("UPDATE leases SET expires_at=acquired_at WHERE id=?")
            .bind(i64::try_from(lease.id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        for _ in 0..2 {
            for error in [
                cp.stage_inventory_groups(page.clone(), vec![inventory_group("a")])
                    .await
                    .unwrap_err(),
                cp.accept_scan_observation_batch(batch.clone())
                    .await
                    .unwrap_err(),
                cp.complete_scoped_scan_session(done.clone(), Some(0))
                    .await
                    .unwrap_err(),
                cp.fail_scan_session(fail.clone()).await.unwrap_err(),
            ] {
                assert_eq!(error.error_code(), ErrorCode::Conflict);
                assert!(error.to_string().contains("lease"), "{error}");
            }
            sqlx::query("UPDATE leases SET expires_at=? WHERE id=?")
                .bind(voom_core::format_iso8601(lease.expires_at))
                .bind(i64::try_from(lease.id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        }
        cp.complete_scoped_scan_session(complete_input(&fixture, id, "fresh", None, 0), Some(0))
            .await
            .unwrap();
    }

    async fn publish_inventory(
        fixture: &Fixture,
        names: &[&str],
        groups: Vec<voom_core::InventoryGroup>,
    ) -> ScanSessionId {
        let (id, lease) = start_reinventory(fixture).await;
        finish_inventory(fixture, id, lease, names, groups).await
    }

    async fn finish_inventory(
        fixture: &Fixture,
        id: ScanSessionId,
        lease: Lease,
        names: &[&str],
        groups: Vec<voom_core::InventoryGroup>,
    ) -> ScanSessionId {
        let cp = &fixture.cp;
        let sightings = names
            .iter()
            .map(|name| {
                let mut file = seen(&format!("{name}.mkv"), 'a', None);
                if let Some(group) = groups
                    .iter()
                    .find(|g| g.primary.provider_relative_locator == file.provider_relative_locator)
                {
                    file.provider_object_identity
                        .clone_from(&group.primary.provider_object_identity);
                }
                file
            })
            .collect();
        cp.accept_scan_observation_batch(batch_of(
            fixture,
            id,
            0,
            &format!("seen-{id}"),
            sightings,
        ))
        .await
        .unwrap();
        let count = u64::try_from(groups.len()).unwrap();
        if count > 0 {
            assert_eq!(
                cp.stage_inventory_groups(start_input(fixture, id, &format!("page-{id}")), groups)
                    .await
                    .unwrap(),
                count
            );
        }
        let done = complete_input(
            fixture,
            id,
            &format!("inventory-done-{id}"),
            Some(0),
            u64::try_from(names.len()).unwrap(),
        );
        cp.complete_scoped_scan_session(done, Some(count))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn reassigned_sidecar_withholds_both_changed_primaries_and_keeps_the_prior_revision() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let names = ["a", "b", "c"];
        whole_scan(
            &fixture,
            names
                .map(|n| seen(&format!("{n}.mkv"), n.chars().next().unwrap(), Some(n)))
                .to_vec(),
        )
        .await;
        let first = publish_inventory(&fixture, &names, vec![]).await;
        assert_eq!(membership(cp).await, [Some(first); 3]);
        assert!(
            cp.inventory_page(fixture.root_id, None, 10)
                .await
                .unwrap()
                .iter()
                .all(|e| e.verified_at.is_some())
        );
        let prior = publish_inventory(&fixture, &names, vec![inventory_group("a")]).await;
        let mut moved = inventory_group("b");
        moved.sidecars = inventory_group("a").sidecars;
        let current = publish_inventory(&fixture, &names, vec![moved]).await;
        assert_eq!(membership(cp).await, [Some(current); 3]);
        let entries = cp.inventory_page(fixture.root_id, None, 10).await.unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|e| e.verified_at.is_some())
                .collect::<Vec<_>>(),
            [false, false, true]
        );
        let sources: Vec<(i64,String)> = sqlx::query_as("SELECT session_id,primary_locator FROM inventory_groups WHERE json_array_length(sidecars_json)=1 ORDER BY session_id").fetch_all(cp.pool_for_test()).await.unwrap();
        assert_eq!(
            sources,
            [
                (i64::try_from(prior.0).unwrap(), "a.mkv".to_owned()),
                (i64::try_from(current.0).unwrap(), "b.mkv".to_owned())
            ]
        );
    }

    fn inventory_group(name: &str) -> voom_core::InventoryGroup {
        let member = |extension: &str, role: Option<&str>| voom_core::InventoryMember {
            provider_relative_locator: ProviderRelativeLocator::new(format!("{name}.{extension}"))
                .unwrap(),
            provider_object_identity: format!("object-{name}.{extension}"),
            size_bytes: 1,
            modified_at: voom_core::format_iso8601(T0),
            kind: role.map(str::to_owned),
        };
        voom_core::InventoryGroup {
            primary: member("mkv", None),
            sidecars: vec![member("srt", Some("external_subtitle"))],
        }
    }

    async fn start_reinventory(fixture: &Fixture) -> (ScanSessionId, Lease) {
        let cp = &fixture.cp;
        let ScanRunOutcome::Requested(run) =
            cp.request_inventory(fixture.root_id, 30).await.unwrap()
        else {
            unreachable!()
        };
        let id = run.scan_session_id;
        let lease = acquire_scan_lease(fixture, run.ticket_id, Duration::seconds(60)).await;
        cp.start_scoped_scan_session(
            start_input(fixture, id, &format!("start-reinventory-{id}")),
            Some(lease.id),
        )
        .await
        .unwrap();
        (id, lease)
    }

    #[tokio::test]
    async fn inventory_replays_rejected_associations_without_partial_staging() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let (id, _lease) = start_reinventory(&fixture).await;
        let page = vec![inventory_group("a"), inventory_group("b")];
        let key = start_input(&fixture, id, "too-early");
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "first",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        let original = cp
            .stage_inventory_groups(key.clone(), page.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(original, voom_core::VoomError::Conflict(_)),
            "{original}"
        );
        let staged: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_groups")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(staged, 0);
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            1,
            "second",
            vec![seen("b.mkv", 'b', None)],
        ))
        .await
        .unwrap();
        let replay = cp
            .stage_inventory_groups(key.clone(), page.clone())
            .await
            .unwrap_err();
        assert_eq!(replay.to_string(), original.to_string());
        let mut changed = key;
        changed.request_hash = "different".to_owned();
        assert!(
            cp.stage_inventory_groups(changed, vec![inventory_group("a")])
                .await
                .is_err()
        );
        assert_eq!(
            cp.stage_inventory_groups(start_input(&fixture, id, "fresh"), page)
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn inventory_rejects_excluded_singleton_before_the_sighting_can_escape() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let (id, _lease) = start_reinventory(&fixture).await;
        let err = cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                id,
                0,
                "excluded",
                vec![seen(".voom-held/a.mkv", 'a', None)],
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, voom_core::VoomError::Conflict(_)), "{err}");
        assert!(
            cp.inventory_page(fixture.root_id, None, 1)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn full_scan_preserves_unverified_sightings_below_unread_paths_only() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let crate::scan::ScanRunOutcome::Requested(request) =
            cp.request_inventory(fixture.root_id, 30).await.unwrap()
        else {
            panic!("blocked")
        };
        let id = request.scan_session_id;
        let lease = acquire_scan_lease(&fixture, request.ticket_id, Duration::seconds(60)).await;
        cp.start_scoped_scan_session(start_input(&fixture, id, "inventory-start"), Some(lease.id))
            .await
            .unwrap();
        let sightings =
            ["shows/a.mkv", "shows2/a.mkv", "b.mkv"].map(|locator| seen(locator, 'a', None));
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "inventory",
            sightings.to_vec(),
        ))
        .await
        .unwrap();
        cp.complete_scoped_scan_session(complete_input(&fixture, id, "done", Some(0), 3), Some(0))
            .await
            .unwrap();
        assert!(published(cp).await.is_empty());

        let full = running_session(&fixture, 30).await;
        let mut input = complete_input(&fixture, full.id, "partial-full", None, 0);
        input.unread = ["shows", "b.mkv"]
            .map(|path| ProviderRelativeLocator::new(path.to_owned()).unwrap())
            .to_vec();
        cp.complete_scan_session(input).await.unwrap();
        let entries = cp.inventory_page(fixture.root_id, None, 10).await.unwrap();
        let states: Vec<_> = entries
            .iter()
            .map(|entry| (entry.provider_relative_locator.as_str(), entry.missing))
            .collect();
        assert_eq!(
            states,
            [
                ("shows/a.mkv", false),
                ("shows2/a.mkv", true),
                ("b.mkv", false)
            ]
        );
    }

    #[tokio::test]
    async fn first_inventory_preserves_legacy_inputs_unless_the_size_contradicts_them() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        whole_scan(
            &fixture,
            vec![
                seen("same.mkv", 'a', Some("old")),
                seen("changed.mkv", 'b', Some("other")),
            ],
        )
        .await;
        // Simulate the old catalog immediately after 0059, with evidence but no inventory.
        sqlx::query("DELETE FROM inventory_entries")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let crate::scan::ScanRunOutcome::Requested(request) =
            cp.request_inventory(fixture.root_id, 30).await.unwrap()
        else {
            unreachable!()
        };
        let id = request.scan_session_id;
        let lease = acquire_scan_lease(&fixture, request.ticket_id, Duration::seconds(60)).await;
        cp.start_scoped_scan_session(start_input(&fixture, id, "legacy-start"), Some(lease.id))
            .await
            .unwrap();
        let mut changed = seen("changed.mkv", 'b', None);
        changed.size_bytes += 1;
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "legacy-batch",
            vec![seen("same.mkv", 'a', None), changed],
        ))
        .await
        .unwrap();
        cp.complete_scoped_scan_session(
            complete_input(&fixture, id, "legacy-done", Some(0), 2),
            Some(0),
        )
        .await
        .unwrap();
        let withheld:Vec<String>=sqlx::query_scalar("SELECT provider_relative_locator FROM inventory_entries WHERE withheld_location_id IS NOT NULL")
            .fetch_all(cp.pool_for_test()).await.unwrap();
        assert_eq!(withheld, ["changed.mkv"]);
        assert!(
            cp.inventory_page(fixture.root_id, None, 10)
                .await
                .unwrap()
                .iter()
                .all(|item| item.verified_at.is_none())
        );
        assert_eq!(published(cp).await.len(), 2);
    }

    #[tokio::test]
    async fn inventory_changes_withhold_only_stale_locations_and_never_refresh_proof() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        whole_scan(
            &fixture,
            vec![
                seen("a.mkv", 'a', Some("first")),
                seen("b.mkv", 'b', Some("second")),
            ],
        )
        .await;
        let before = cp.inventory_page(fixture.root_id, None, 10).await.unwrap();
        assert_eq!(before.len(), 2);
        let (snapshot, version): (i64, i64) =
            sqlx::query_as("SELECT id,file_version_id FROM media_snapshots ORDER BY id LIMIT 1")
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
        let version = FileVersionId(u64::try_from(version).unwrap());
        let available = || async {
            cp.policy_inputs()
                .list_live_rooted_locations_for_versions(&[version])
                .await
                .unwrap()
                .len()
        };
        assert_eq!(available().await, 1);
        let pointer = reconciliation_pointer(cp, fixture.root_id).await;
        let crate::scan::ScanRunOutcome::Requested(run) =
            cp.request_inventory(fixture.root_id, 30).await.unwrap()
        else {
            unreachable!()
        };
        let id = run.scan_session_id;
        let lease = acquire_scan_lease(&fixture, run.ticket_id, Duration::seconds(60)).await;
        cp.start_scoped_scan_session(start_input(&fixture, id, "partial-start"), Some(lease.id))
            .await
            .unwrap();
        let mut changed = seen("a.mkv", 'a', None);
        changed.size_bytes += 1;
        cp.accept_scan_observation_batch(batch_of(&fixture, id, 0, "partial-seen", vec![changed]))
            .await
            .unwrap();
        let failure = fail_input(&fixture, id, "partial-failed");
        let failed = cp.fail_scan_session(failure.clone()).await.unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        assert_eq!(failed, cp.fail_scan_session(failure).await.unwrap());
        let after = cp.inventory_page(fixture.root_id, None, 10).await.unwrap();
        assert_eq!(after[0].id, before[0].id);
        assert!(after[0].verified_at.is_none());
        assert_eq!(available().await, 0);
        assert!(
            cp.create_policy_input_set_from_scan(PolicyInputFromScanInput {
                slug: "stale".to_owned(),
                file_version_id: version,
                media_snapshot_id: MediaSnapshotId(u64::try_from(snapshot).unwrap()),
                container: "mkv".to_owned(),
                video_codec: "h264".to_owned()
            })
            .await
            .is_err()
        );
        assert!(!after[1].missing, "a partial walk cannot claim absence");
        assert!(after[1].verified_at.is_some());
        assert_eq!(reconciliation_pointer(cp, fixture.root_id).await, pointer);
        assert_eq!(live_locators(cp).await, ["a.mkv", "b.mkv"]);
        whole_scan(&fixture, vec![seen("a.mkv", 'a', Some("verified"))]).await;
        assert_eq!(available().await, 1);
        let end = cp
            .inventory_page(fixture.root_id, Some(before[0].id), 1)
            .await
            .unwrap();
        assert!(end[0].missing);
        assert!(
            cp.request_inventory_verification(end[0].id, 30)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn inventory_is_visible_before_completion_without_publishing_or_reconciling() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let old = seed_rooted_location(cp, fixture.root_id, "unrelated.mkv").await;
        let crate::scan::ScanRunOutcome::Requested(request) =
            cp.request_inventory(fixture.root_id, 30).await.unwrap()
        else {
            panic!("blocked")
        };
        let id = request.scan_session_id;
        let lease = acquire_scan_lease(&fixture, request.ticket_id, Duration::seconds(60)).await;
        cp.start_scoped_scan_session(start_input(&fixture, id, "inventory-start"), Some(lease.id))
            .await
            .unwrap();
        let batch = batch_of(
            &fixture,
            id,
            0,
            "inventory",
            vec![keyed("new.mkv", 'a', None)],
        );
        let first = cp
            .accept_scan_observation_batch(batch.clone())
            .await
            .unwrap();
        assert_eq!(
            first,
            cp.accept_scan_observation_batch(batch).await.unwrap()
        );
        let entries = cp.inventory_page(fixture.root_id, None, 10).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(membership(cp).await, [None]);
        assert_eq!(entries[0].provider_relative_locator.as_str(), "new.mkv");
        assert!(entries[0].verified_at.is_none());
        assert!(
            cp.accept_scan_observation_batch(batch_of(
                &fixture,
                id,
                1,
                "injected",
                vec![seen("other.mkv", 'b', Some("injected"))]
            ))
            .await
            .is_err()
        );
        let done = complete_input(&fixture, id, "inventory-done", Some(0), 1);
        let outcome = cp
            .complete_scoped_scan_session(done.clone(), Some(0))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            cp.complete_scoped_scan_session(done, Some(0))
                .await
                .unwrap()
        );
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        assert_eq!(outcome.retired_location_count, 0);
        assert_eq!(membership(cp).await, [Some(id)]);
        assert!(location_retirement(cp, old).await.0.is_none());
        assert!(
            cp.scan_session_repo()
                .latest_succeeded_for_root(fixture.root_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(published(cp).await.is_empty());

        verify_single_sighting(&fixture, entries[0].id, old, id).await;
    }

    fn keyed(locator: &str, content: char, payload: Option<&str>) -> ScanObservation {
        let mut file = seen(locator, content, payload);
        file.provider_object_identity = "dev=1;ino=2".into();
        if let Some(evidence) = &mut file.evidence {
            evidence.file_key = Some(voom_core::FileKeyFacts {
                dev: 1,
                ino: 2,
                nlink: 1,
            });
        }
        file
    }

    fn keyed_group() -> voom_core::InventoryGroup {
        let mut group = inventory_group("a");
        group.primary.provider_object_identity = keyed("a.mkv", 'a', None).provider_object_identity;
        group
    }

    async fn proof_errors(f: &Fixture) -> [voom_core::VoomError; 2] {
        let cp = &f.cp;
        let events = total_event_count(cp).await;
        let page = cp.inventory_page(f.root_id, None, 32).await;
        let (entry, before): (i64, i64) = sqlx::query_as(
            "SELECT id,(SELECT count(*) FROM scan_requests) FROM inventory_entries
             WHERE provider_relative_locator='a.mkv'",
        )
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
        let id = voom_core::InventoryEntryId(u64::try_from(entry).unwrap());
        let rejected = cp.request_inventory_verification(id, 30).await.unwrap_err();
        assert_eq!(events, total_event_count(cp).await);
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM scan_requests")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(before, after);
        [rejected, page.unwrap_err()]
    }

    async fn reject_bad_proof(f: &Fixture) {
        for error in proof_errors(f).await {
            assert!(matches!(error, voom_core::VoomError::Database { .. }));
            let message = error.to_string();
            assert!(!message.contains("bad-time"));
            assert!(!message.contains("9223372036854775808"));
            assert!(!message.contains("-9374"));
        }
    }

    async fn redirect_owner(f: &Fixture, id: ScanSessionId) {
        // A valid incarnation of the wrong node still satisfies both foreign keys.
        let other = seed_other_scan_incarnation(&f.cp).await;
        sqlx::query(
            "UPDATE scan_sessions SET owner_incarnation_id=?1,
            owner_node_id=(SELECT node_id FROM node_incarnations WHERE incarnation_id=?1)
            WHERE id=?2",
        )
        .bind(other)
        .bind(i64::try_from(id.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn inventory_authority_rejects_another_owner_before_queueing() {
        let f = fixture().await;
        let revision = publish_inventory(&f, &["a", "b"], vec![]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, entries[1].id).await;
        redirect_owner(&f, revision).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_authority_rejects_another_owner_in_retained_proof() {
        let f = fixture().await;
        whole_scan(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
        let source = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].last_session_id;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        redirect_owner(&f, source).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_authority_accepts_the_same_owner_at_a_later_root_epoch() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, None, 1).await.unwrap();
        assert!(page[0].verified_at.is_some());
        let id = page[0].id;
        sqlx::query("UPDATE library_roots SET root_epoch=root_epoch+1 WHERE id=?")
            .bind(i64::try_from(f.root_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let stale = cp.inventory_page(f.root_id, None, 1).await.unwrap();
        assert!(stale[0].stale_root && stale[0].verified_at.is_none());
        let report = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!(
            (
                report.stale,
                report.ungrouped,
                report.verified,
                report.pending_bytes
            ),
            (1, 0, 0, 0)
        );
        assert_eq!(
            cp.inventory_listing(f.root_id, None, 1, None, Some("stale"))
                .await
                .unwrap()[0]
                .entry
                .id,
            id
        );
        assert!(
            cp.inventory_listing(f.root_id, None, 1, None, Some("ungrouped"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            cp.request_inventory_verification(id, 30).await,
            Err(voom_core::VoomError::Conflict(_))
        ));
    }

    async fn upgraded_pin(f: &Fixture) -> (ScanSessionId, ScanSessionId) {
        let cp = &f.cp;
        let original = publish_inventory(f, &["a", "b"], vec![keyed_group()]).await;
        let selected = verify_keyed_group(f).await;
        // 0066 assigned a ticket and lease before 0067 introduced requests.
        // Keep the original publication, digest and released lease intact.
        let id = i64::try_from(selected.0).unwrap();
        let request: i64 = sqlx::query_scalar("SELECT request_id FROM scan_sessions WHERE id=?")
            .bind(id)
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("UPDATE scan_sessions SET request_id=NULL WHERE id=?")
            .bind(id)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("DELETE FROM scan_request_attempts WHERE session_id=?")
            .bind(id)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("DELETE FROM scan_requests WHERE id=?")
            .bind(request)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert_eq!(page[0].membership_session_id, Some(original));
        assert!(page[0].verified_at.is_some());
        (original, selected)
    }

    async fn check_publisher_settlements(f: &Fixture, ticket: i64, lease: i64) {
        let cp = &f.cp;
        // One attempt exhausts the budget. Every settlement below is
        // atomic with its ticket, even if the session finished earlier.
        for (outcome, state, reason, valid) in [
            ("succeeded", "expired", Some("issuer_lost"), false),
            ("succeeded", "force_released", Some("force_released"), false),
            ("succeeded", "released", Some("failed_terminal"), false),
            ("failed", "released", Some("released"), false),
            ("failed", "released", Some("failed_retriable"), false),
            ("failed", "expired", Some("bad-time"), false),
            ("failed", "force_released", Some("issuer_lost"), false),
            ("leased", "held", None, true),
            ("failed", "expired", Some("issuer_lost"), true),
            ("failed", "force_released", Some("force_released"), true),
            ("failed", "released", Some("failed_terminal"), true),
            ("succeeded", "released", Some("released"), true),
        ] {
            sqlx::query(
                "UPDATE tickets SET state=?1, result=CASE WHEN ?1='succeeded' THEN '{}' END
                 WHERE id=?2",
            )
            .bind(outcome)
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE leases SET state=?1, release_reason=?2, released_at=CASE WHEN ?2 IS NOT NULL
                 THEN (SELECT state_changed_at FROM tickets WHERE id=leases.ticket_id) END
                 WHERE id=?3",
            )
            .bind(state)
            .bind(reason)
            .bind(lease)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            if valid {
                let item = cp
                    .inventory_page(f.root_id, None, 1)
                    .await
                    .unwrap()
                    .remove(0);
                assert!(item.verified_at.is_some());
                let mut tx = voom_store::test_support::begin_test_immediate_tx(cp.pool_for_test())
                    .await
                    .unwrap();
                SqliteScanSessionRepo::inventory_selection_in_tx(&mut tx, item.id)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            } else {
                reject_bad_proof(f).await;
            }
        }
        for time in ["bad-time", "2001-01-01T00:00:00Z"] {
            sqlx::query("UPDATE leases SET released_at=? WHERE id=?")
                .bind(time)
                .bind(lease)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(f).await;
        }
        sqlx::query(
            "UPDATE leases SET released_at=(SELECT state_changed_at FROM tickets
             WHERE id=leases.ticket_id) WHERE id=?",
        )
        .bind(lease)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn inventory_pre_request_pin_checks_its_own_settlement() {
        let f = fixture().await;
        let (_, selected) = upgraded_pin(&f).await;
        let (ticket, lease): (i64, i64) = sqlx::query_as(
            "SELECT ticket_id,lease_id FROM verification_membership WHERE session_id=?",
        )
        .bind(i64::try_from(selected.0).unwrap())
        .fetch_one(f.cp.pool_for_test())
        .await
        .unwrap();
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        check_publisher_settlements(&f, ticket, lease).await;
    }

    async fn linked_full_publisher() -> (Fixture, voom_core::TicketId, voom_core::LeaseId) {
        let f = fixture().await;
        let cp = &f.cp;
        let walk = queued_walk(&f, false).await;
        let session = walk.scan_session_id.unwrap();
        let ticket = walk.ticket_id.unwrap();
        let lease = acquire_scan_lease(&f, ticket, Duration::seconds(5)).await;
        cp.start_scan_session(start_input(&f, session, "linked"))
            .await
            .unwrap();
        cp.accept_scan_observation_batch(batch_of(
            &f,
            session,
            0,
            "linked-seen",
            vec![seen("a.mkv", 'a', Some("film"))],
        ))
        .await
        .unwrap();
        cp.complete_scan_session(complete_input(&f, session, "linked-done", Some(0), 1))
            .await
            .unwrap();
        // Completion can precede settlement. Both states have real evidence.
        assert!(
            cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        let mut tx = voom_store::test_support::begin_test_immediate_tx(cp.pool_for_test())
            .await
            .unwrap();
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut tx, page[0].id)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        (f, ticket, lease.id)
    }

    async fn historical_pin() -> Fixture {
        let f = fixture().await;
        upgraded_pin(&f).await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        f
    }

    #[tokio::test]
    async fn inventory_masks_signed_historical_links_in_both_readers() {
        // Negative keys can satisfy every foreign key. The malformed
        // reference must never appear in an error or its source.
        const TICKET: &str = "INSERT INTO tickets(id,kind,state,priority,payload,attempt,
            max_attempts,next_eligible_at,created_at,state_changed_at)
            SELECT -9374,kind,state,priority,payload,attempt,max_attempts,next_eligible_at,
                created_at,state_changed_at FROM tickets LIMIT 1;";
        for (pin, setup, mutation) in [
            (false, TICKET, "UPDATE scan_request_attempts SET ticket_id=-9374
                WHERE session_id=(SELECT id FROM scan_sessions WHERE scope='full')"),
            (false, "", "INSERT INTO scan_requests(id,storage_root_id,scope,idle_timeout_seconds,status)
                SELECT -9374,storage_root_id,scope,idle_timeout_seconds,status FROM scan_requests WHERE scope='full';
                UPDATE scan_sessions SET request_id=-9374 WHERE scope='full';
                UPDATE scan_request_attempts SET request_id=-9374
                WHERE session_id=(SELECT id FROM scan_sessions WHERE scope='full')"),
            (false, "", "UPDATE leases SET id=-9374 WHERE ticket_id=(
                SELECT ticket_id FROM scan_request_attempts a JOIN scan_sessions s
                ON a.session_id=s.id WHERE s.scope='full')"),
            (true, TICKET, "UPDATE verification_membership SET ticket_id=-9374 WHERE primary_locator='a.mkv'"),
            (true, "", "INSERT INTO leases(id,ticket_id,worker_id,state,acquired_at,expires_at,
                last_heartbeat_at,ttl_seconds,release_reason,released_at,epoch)
                SELECT -9374,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,
                ttl_seconds,release_reason,released_at,epoch FROM leases WHERE id=(
                SELECT lease_id FROM verification_membership WHERE primary_locator='a.mkv');
                UPDATE verification_membership SET lease_id=-9374 WHERE primary_locator='a.mkv'"),
        ] {
            let f = if pin {historical_pin().await} else {linked_full_publisher().await.0};
            let pool = f.cp.pool_for_test();
            sqlx::raw_sql(&format!("{setup}{mutation}")).execute(pool).await.unwrap();
            let broken: i64 = sqlx::query_scalar("SELECT count(*) FROM pragma_foreign_key_check")
                .fetch_one(pool).await.unwrap();
            assert_eq!(broken, 0);
            for err in proof_errors(&f).await {
                assert!(matches!(&err,voom_core::VoomError::Database{message,source:None}
                    if message=="inventory verification contradicts its publication history"),"{err:?}");
            }
        }
    }

    #[tokio::test]
    async fn inventory_distinguishes_malformed_ticket_values_from_missing_columns() {
        let (f, ticket, _) = linked_full_publisher().await;
        let pool = f.cp.pool_for_test();
        sqlx::query("UPDATE tickets SET created_at='bad-time' WHERE id=?")
            .bind(i64::try_from(ticket.0).unwrap())
            .execute(pool)
            .await
            .unwrap();
        for err in proof_errors(&f).await {
            assert!(
                matches!(&err, voom_core::VoomError::Database {message, source: None}
                if message == "inventory verification contradicts its publication history"),
                "{err:?}"
            );
        }

        // A wildcard query would still succeed and mask this schema error
        // as another malformed ticket value during decoding.
        sqlx::query("ALTER TABLE tickets RENAME COLUMN created_at TO old_created_at")
            .execute(pool)
            .await
            .unwrap();
        for err in proof_errors(&f).await {
            assert!(
                matches!(&err, voom_core::VoomError::Database {message, source: Some(source)}
                if message.starts_with("tickets get_in_tx")
                    && source.is::<sqlx::Error>()
                    && source.to_string().contains("no such column: created_at")),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_keeps_the_source_of_a_failed_historical_pin_query() {
        let f = historical_pin().await;
        sqlx::query("ALTER TABLE verification_groups RENAME COLUMN digest TO old_digest")
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        for err in proof_errors(&f).await {
            assert!(
                matches!(&err, voom_core::VoomError::Database {message, source:Some(source)}
                if message.contains("read verification pin") && source.is::<sqlx::Error>()),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_linked_full_publisher_requires_a_single_dispatched_lease() {
        let (f, ticket, lease) = linked_full_publisher().await;
        let cp = &f.cp;
        let ticket = i64::try_from(ticket.0).unwrap();
        let lease = i64::try_from(lease.0).unwrap();
        check_publisher_settlements(&f, ticket, lease).await;
        for sql in [
            "UPDATE tickets SET created_at='bad-time' WHERE id=?",
            "UPDATE tickets SET created_at=state_changed_at, attempt=0 WHERE id=?",
        ] {
            sqlx::query(sql)
                .bind(ticket)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
        sqlx::query("UPDATE tickets SET attempt=1 WHERE id=?")
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let duplicate = sqlx::query(
            "INSERT INTO leases(ticket_id,worker_id,state,acquired_at,expires_at,
                last_heartbeat_at,ttl_seconds,release_reason,released_at,epoch)
             SELECT ticket_id,worker_id,state,acquired_at,expires_at,
                last_heartbeat_at,ttl_seconds,release_reason,released_at,epoch FROM leases WHERE id=?",
        ).bind(lease).execute(cp.pool_for_test()).await.unwrap();
        assert_eq!(duplicate.rows_affected(), 1);
        reject_bad_proof(&f).await;
        sqlx::query("DELETE FROM leases WHERE id=?")
            .bind(duplicate.last_insert_rowid())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(
            cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        // Redirect to the old inventory ticket. Neither the current walk
        // nor the active selection needs that retired ticket.
        let changed = sqlx::query(
            "UPDATE leases SET ticket_id=(SELECT min(id) FROM tickets WHERE id<>leases.ticket_id) WHERE id=?"
        ).bind(lease).execute(cp.pool_for_test()).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    async fn redirect_upgraded_pin(refresh: bool) {
        let f = fixture().await;
        let (original, selected) = upgraded_pin(&f).await;
        if refresh {
            publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        }
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        // The lease still belongs to this ticket, but both name an inventory.
        sqlx::query(
            "UPDATE verification_membership SET (ticket_id,lease_id)=(
            SELECT l.ticket_id,l.id FROM leases l JOIN scan_sessions s ON s.scoped_lease_id=l.id
            WHERE s.id=?) WHERE session_id=?",
        )
        .bind(i64::try_from(original.0).unwrap())
        .bind(i64::try_from(selected.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_upgraded_pin_requires_the_publishing_ticket() {
        redirect_upgraded_pin(false).await;
    }

    #[tokio::test]
    async fn inventory_upgraded_pin_requires_the_original_ticket_after_reinventory() {
        redirect_upgraded_pin(true).await;
    }

    #[tokio::test]
    async fn inventory_assignment_upgraded_pin_cannot_move_to_an_intermediate_inventory() {
        let f = fixture().await;
        let (_, selected) = upgraded_pin(&f).await;
        let middle = publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        sqlx::query("UPDATE verification_membership SET session_id=? WHERE session_id=?")
            .bind(i64::try_from(middle.0).unwrap())
            .bind(i64::try_from(selected.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_rejects_a_superseded_0066_assignment() {
        let f = fixture().await;
        let mut older = keyed_group();
        // The published sidecar carries size and role but no object identity.
        older.sidecars[0].provider_object_identity = "previous-object".into();
        let old = publish_inventory(&f, &["a", "b"], vec![older]).await;
        let (id, lease) = select_group(&f).await;
        f.cp.fail_scan_session(fail_input(&f, id, "before-batch"))
            .await
            .unwrap();
        f.cp.release_lease(lease.id, json!({}), T0).await.unwrap();

        let (_, selected) = upgraded_pin(&f).await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        sqlx::query("UPDATE verification_membership SET inventory_session_id=? WHERE session_id=?")
            .bind(i64::try_from(old.0).unwrap())
            .bind(i64::try_from(selected.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_checks_the_previous_selection_before_a_repeat() {
        for damage in [
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                 '$.probe_snapshot',json('{\"streams\":[0]}')) WHERE scan_session_id=?",
            "UPDATE verification_membership SET primary_locator='b.mkv' WHERE session_id=?",
            "UPDATE verification_membership SET lease_id=NULL WHERE session_id=?",
            "UPDATE scan_sessions SET target_locator='b.mkv' WHERE id=?",
            "UPDATE scan_sessions SET root_epoch=root_epoch+1 WHERE id=?",
            "UPDATE scan_request_attempts SET ticket_id=(
                SELECT l.ticket_id FROM leases l JOIN scan_sessions s ON s.scoped_lease_id=l.id)
             WHERE session_id=?",
            "UPDATE scan_requests SET entry_id=(SELECT id FROM inventory_entries
                 WHERE provider_relative_locator='b.mkv')
             WHERE id=(SELECT request_id FROM scan_sessions WHERE id=?)",
            "UPDATE scan_sessions SET batch_count=0,observation_count=0,next_sequence=0 WHERE id=?",
            "DELETE FROM scan_observations WHERE scan_session_id=?",
            "UPDATE scan_observations SET provider_relative_locator='other.mkv' WHERE scan_session_id=?",
            "UPDATE scan_sessions SET started_at='bad-time' WHERE id=?",
            "UPDATE scan_sessions SET status='failed',terminal_reason='cancelled',started_at=NULL,
                owner_incarnation_id=NULL,location_high_watermark_id=NULL WHERE id=?",
        ] {
            let f = fixture().await;
            let revision = publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
            let first = verify_keyed_group(&f).await;
            let repeated = verify_keyed_group(&f).await;
            let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert_eq!(page[0].last_session_id, repeated);
            assert_eq!(page[0].membership_session_id, Some(revision));
            assert!(page[0].verified_at.is_some());

            // b keeps the root busy and provides another valid assignment
            // on the same revision. It could never have authorized a.
            select_entry(&f, page[1].id).await;
            let changed = sqlx::query(damage)
                .bind(i64::try_from(first.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_repeat_cannot_lose_both_the_pin_and_the_sighting() {
        for batch_only in [false, true] {
            let f = fixture().await;
            publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
            let first = verify_keyed_group(&f).await;
            verify_keyed_group(&f).await;
            let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            // A succeeded session needs its sighting. Even without success
            // or counters, the surviving accepted batch proves one existed.
            for sql in [
                "DELETE FROM scan_observations WHERE scan_session_id=?",
                "DELETE FROM verification_membership WHERE session_id=?",
            ] {
                let changed = sqlx::query(sql)
                    .bind(i64::try_from(first.0).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
                assert_eq!(changed.rows_affected(), 1);
            }
            if batch_only {
                sqlx::query(
                    "UPDATE scan_sessions SET status='failed',terminal_reason='interrupted',
                     batch_count=0,observation_count=0,next_sequence=0 WHERE id=?",
                )
                .bind(i64::try_from(first.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            }
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_repeat_checks_the_walk_that_gated_the_prior_request() {
        let f = fixture().await;
        let cp = &f.cp;
        let start_walk = async |root, key: &str| {
            let id = cp.request_scan_session(root, 30).await.unwrap().id;
            cp.start_scan_session(start_input(&f, id, key))
                .await
                .unwrap();
            id
        };
        let older = start_walk(f.root_id, "older-start").await;
        cp.complete_scan_session(complete_input(&f, older, "older", None, 0))
            .await
            .unwrap();
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let failed = start_walk(f.root_id, "failed-start").await;
        cp.fail_scan_session(fail_input(&f, failed, "interrupted"))
            .await
            .unwrap();
        let other = create_root(cp, f.node_id, "other-walk").await;
        let wrong = start_walk(other, "other-start").await;
        cp.complete_scan_session(complete_input(&f, wrong, "other-done", None, 0))
            .await
            .unwrap();

        let walk = start_walk(f.root_id, "walk-start").await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Queued(wait) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected to wait on an unfinished full traversal")
        };
        assert_eq!(wait.waiting_for_session_id, Some(walk));
        let mut completed = complete_input(&f, walk, "walk", None, 0);
        completed.unread = vec![ProviderRelativeLocator::new("a.mkv".to_owned()).unwrap()];
        cp.complete_scan_session(completed).await.unwrap();
        cp.remote_recover(T0).await.unwrap();
        let first = verify_keyed_group(&f).await;
        let next = verify_keyed_group(&f).await;
        let active = start_walk(f.root_id, "active-start").await;

        // Both history readers must agree on which walk could have
        // released this request. Only the last link restores the real wait.
        for id in [first, next, older, wrong, failed, active, walk] {
            sqlx::query("UPDATE scan_requests SET walk_id=? WHERE id=?")
                .bind(i64::try_from(id.0).unwrap())
                .bind(i64::try_from(wait.request_id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let history = cp.scan_request(wait.request_id).await;
            if id == walk {
                assert_eq!(history.unwrap().scan_session_id, Some(first));
                let page = cp.inventory_page(f.root_id, None, 1).await.unwrap();
                assert_eq!(page[0].last_session_id, next);
                let ScanRunOutcome::Queued(request) =
                    cp.request_inventory_verification(entry, 30).await.unwrap()
                else {
                    panic!("expected the new verification to wait on the current walk")
                };
                assert_eq!(request.waiting_for_session_id, Some(active));
            } else {
                assert!(matches!(
                    history,
                    Err(voom_core::VoomError::Database { .. })
                ));
                reject_bad_proof(&f).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_repeat_published_attempt_cannot_precede_another_attempt() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let first = verify_keyed_group(&f).await;
        let second = verify_keyed_group(&f).await;
        verify_keyed_group(&f).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        // Both published, so the second cannot be a retry of the first.
        // Keep both tickets and both directions of the request link intact.
        let request: i64 = sqlx::query_scalar("SELECT request_id FROM scan_sessions WHERE id=?")
            .bind(i64::try_from(first.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        for sql in [
            "UPDATE scan_request_attempts SET request_id=?,attempt=2 WHERE session_id=?",
            "UPDATE scan_sessions SET request_id=? WHERE id=?",
        ] {
            let changed = sqlx::query(sql)
                .bind(request)
                .bind(i64::try_from(second.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
        }
        assert!(matches!(
            cp.scan_request(voom_core::ScanRequestId(u64::try_from(request).unwrap()))
                .await,
            Err(voom_core::VoomError::Database { .. })
        ));
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_published_attempt_cannot_claim_routing_failure() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let first = verify_keyed_group(&f).await;
        verify_keyed_group(&f).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        sqlx::query("UPDATE scan_request_attempts SET failed_by_routing=1 WHERE session_id=?")
            .bind(i64::try_from(first.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_published_attempt_after_empty_retry_and_upgrade() {
        let f = fixture().await;
        let cp = &f.cp;
        // A requestless 0066 selection followed by a genuine retry. Its
        // interrupted first attempt never delivered evidence.
        upgraded_pin(&f).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (interrupted, _) = select_entry(&f, entry).await;
        let request = request_state(&f, entry).await.0;
        f.clock.advance(Duration::seconds(6));
        cp.remote_recover(cp.clock().now()).await.unwrap();
        let published = verify_keyed_group(&f).await;
        assert_ne!(published, interrupted);
        assert_eq!(
            request_state(&f, entry).await,
            (request, "succeeded".into(), 2)
        );
        let repeat = verify_keyed_group(&f).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert_eq!(page[0].last_session_id, repeat);
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        // The first ticket failed in routing. The same text from the
        // owner is a refusal and cannot authorize this second attempt.
        let parent = voom_core::ScanRequestId(u64::try_from(request).unwrap());
        for (from, to) in [(1_i64, 0_i64), (0, 1)] {
            let changed = sqlx::query(
                "UPDATE scan_request_attempts SET failed_by_routing=?
                 WHERE session_id=? AND attempt=1 AND failed_by_routing=?",
            )
            .bind(to)
            .bind(i64::try_from(interrupted.0).unwrap())
            .bind(from)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            if to == 0 {
                assert!(matches!(
                    cp.scan_request(parent).await,
                    Err(voom_core::VoomError::Database { .. })
                ));
                reject_bad_proof(&f).await;
            }
        }
        assert_eq!(cp.scan_request(parent).await.unwrap().attempts, 2);
        assert!(
            cp.inventory_page(f.root_id, None, 2).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        assert!(matches!(
            cp.request_inventory_verification(entry, 30).await.unwrap(),
            ScanRunOutcome::Queued(_)
        ));
    }

    #[tokio::test]
    async fn inventory_repeat_prior_retry_can_expire_before_dispatch() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Requested(first) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected immediate admission")
        };
        f.clock.advance(Duration::seconds(31));
        cp.remote_recover(cp.clock().now()).await.unwrap();
        let second = verify_keyed_group(&f).await;
        let request = first.request_id.unwrap();
        let history = cp.scan_request(request).await.unwrap();
        assert_eq!(history.attempts, 2);
        assert_eq!(history.scan_session_id, Some(second));
        verify_keyed_group(&f).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        // The missing lease is legitimate. The original pin is required
        // even for an attempt that never reached its owner.
        sqlx::query("DELETE FROM verification_membership WHERE session_id=?")
            .bind(i64::try_from(first.scan_session_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(matches!(
            cp.scan_request(request).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        reject_bad_proof(&f).await;
    }

    async fn prior_selection_with_location(
        f: &Fixture,
    ) -> (ScanSessionId, voom_core::ScanRequestId, u64) {
        let cp = &f.cp;
        publish_inventory(f, &["a", "b"], vec![keyed_group()]).await;
        let mark = seed_rooted_location(cp, f.root_id, "other.mkv").await;
        let first = verify_keyed_group(f).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let request =
            voom_core::ScanRequestId(u64::try_from(request_state(f, entry).await.0).unwrap());
        verify_keyed_group(f).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(f, page[1].id).await;
        assert_eq!(
            cp.scan_request(request).await.unwrap().scan_session_id,
            Some(first)
        );
        (first, request, mark)
    }

    #[tokio::test]
    async fn inventory_repeat_cannot_retire_an_unrelated_location() {
        let f = fixture().await;
        let (first, request, location) = prior_selection_with_location(&f).await;
        // The target itself was never retired. A verification has no
        // authority to reconcile any other movie either.
        sqlx::query(
            "UPDATE file_locations SET retired_at=observed_at,
            retired_by_scan_session_id=?,epoch=epoch+1 WHERE id=?",
        )
        .bind(i64::try_from(first.0).unwrap())
        .bind(i64::try_from(location).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert!(matches!(
            f.cp.scan_request(request).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_requires_a_same_root_start_location() {
        let f = fixture().await;
        let cp = &f.cp;
        let (first, request, original) = prior_selection_with_location(&f).await;
        let root = create_root(cp, f.node_id, "foreign-mark").await;
        let foreign = seed_rooted_location(cp, root, "other.mkv").await;
        // The numeric watermark alone could establish a matching occupant
        // even though the location belongs to another root or does not exist.
        for mark in [foreign, foreign + 1, original] {
            let mut writer = cp.pool_for_test().acquire().await.unwrap();
            writer.close_on_drop();
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *writer)
                .await
                .unwrap();
            sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE id=?")
                .bind(i64::try_from(mark).unwrap())
                .bind(i64::try_from(first.0).unwrap())
                .execute(&mut *writer)
                .await
                .unwrap();
            writer.close().await.unwrap();
            let history = cp.scan_request(request).await;
            if mark == original {
                assert_eq!(history.unwrap().scan_session_id, Some(first));
                let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
                assert!(page[0].verified_at.is_some());
                assert!(matches!(
                    cp.request_inventory_verification(page[0].id, 30)
                        .await
                        .unwrap(),
                    ScanRunOutcome::Queued(_)
                ));
            } else {
                assert!(matches!(
                    history,
                    Err(voom_core::VoomError::Database { .. })
                ));
                reject_bad_proof(&f).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_repeat_checks_the_preexisting_location_at_each_start() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let second = verify_keyed_group(&f).await;
        verify_keyed_group(&f).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        // The first publication established the unmoved live location
        // before the second verification started.
        sqlx::query(
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
             '$.content_hash',?) WHERE scan_session_id=?",
        )
        .bind(format!("blake3:{}", "b".repeat(64)))
        .bind(i64::try_from(second.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_checks_every_previous_owner_before_waiting() {
        for change_owner in [true, false] {
            let f = fixture().await;
            let cp = &f.cp;
            let revision = publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
            let first = verify_keyed_group(&f).await;
            verify_keyed_group(&f).await;
            let latest = verify_keyed_group(&f).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;

            // The valid repeat is still selectable while b holds the slot.
            let requests = || async {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM scan_requests")
                    .fetch_one(cp.pool_for_test())
                    .await
                    .unwrap()
            };
            let before = (requests().await, total_event_count(cp).await);
            let listed = cp.inventory_page(f.root_id, None, 1).await.unwrap();
            let mut tx = voom_store::test_support::begin_test_immediate_tx(cp.pool_for_test())
                .await
                .unwrap();
            let (selected, _) =
                SqliteScanSessionRepo::inventory_selection_in_tx(&mut tx, page[0].id)
                    .await
                    .unwrap();
            tx.commit().await.unwrap();
            for entry in [&listed[0], &selected] {
                assert_eq!(entry.last_session_id, latest);
                assert_eq!(entry.membership_session_id, Some(revision));
                assert!(entry.verified_at.is_some());
            }

            assert_eq!(before, (requests().await, total_event_count(cp).await));

            // Matching the immediately preceding owner is insufficient.
            if change_owner {
                redirect_owner(&f, first).await;
            } else {
                let other = seed_other_scan_incarnation(cp).await;
                corrupt_public_owner_incarnation(cp, first, &other).await;
            }
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_repeat_dispatch_checks_state_budget_and_attempt_count() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let first = verify_keyed_group(&f).await;
        verify_keyed_group(&f).await;
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        let ticket: i64 =
            sqlx::query_scalar("SELECT ticket_id FROM verification_membership WHERE session_id=?")
                .bind(i64::try_from(first.0).unwrap())
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
        // The same released lease contradicts every one of these states.
        for (state, attempt, budget) in [
            ("ready", 0, 1),
            ("succeeded", 0, 1),
            ("succeeded", 1, 2),
            ("leased", 1, 1),
        ] {
            sqlx::query("UPDATE tickets SET state=?,attempt=?,max_attempts=? WHERE id=?")
                .bind(state)
                .bind(attempt)
                .bind(budget)
                .bind(ticket)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
        // The session may finish before its ticket settles.
        sqlx::query(
            "UPDATE leases SET state='held',released_at=NULL,release_reason=NULL WHERE ticket_id=?",
        )
        .bind(ticket)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        assert!(
            cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        let mut tx = voom_store::test_support::begin_test_immediate_tx(cp.pool_for_test())
            .await
            .unwrap();
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut tx, page[0].id)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        sqlx::query("UPDATE tickets SET state='succeeded' WHERE id=?")
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_dispatch_requires_a_unique_lease_even_before_requests() {
        let f = fixture().await;
        let (_, first) = upgraded_pin(&f).await;
        verify_keyed_group(&f).await;
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        let duplicate = sqlx::query(
            "INSERT INTO leases(ticket_id,worker_id,state,acquired_at,expires_at,
                last_heartbeat_at,ttl_seconds,release_reason,released_at,epoch)
             SELECT ticket_id,worker_id,state,acquired_at,expires_at,
                last_heartbeat_at,ttl_seconds,release_reason,released_at,epoch FROM leases
             WHERE id=(SELECT lease_id FROM verification_membership WHERE session_id=?)",
        )
        .bind(i64::try_from(first.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(duplicate.rows_affected(), 1);
        reject_bad_proof(&f).await;
        sqlx::query("UPDATE verification_membership SET lease_id=? WHERE session_id=?")
            .bind(duplicate.last_insert_rowid())
            .bind(i64::try_from(first.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_dispatch_checks_the_next_page_before_waiting() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        for _ in 0..32 {
            verify_keyed_group(&f).await;
        }
        let next = verify_keyed_group(&f).await;
        verify_keyed_group(&f).await;
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        // The first 32 are valid. Only the 33rd has a broken attempt number.
        sqlx::query("UPDATE scan_request_attempts SET attempt=2 WHERE session_id=?")
            .bind(i64::try_from(next.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_requires_the_previous_root_holder_to_have_ended() {
        for status in ["running", "requested"] {
            let f = fixture().await;
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            let gap = running_session(&f, 30).await.id;
            f.cp.fail_scan_session(fail_input(&f, gap, "interrupted"))
                .await
                .unwrap();
            verify_keyed_group(&f).await;
            let page = f.cp.inventory_page(f.root_id, None, 1).await.unwrap();
            assert!(page[0].verified_at.is_some());
            // This is the only holder now, but it predates the selection
            // and could never have yielded the root to it.
            sqlx::query(
                "UPDATE scan_sessions SET status=?1,terminal_at=NULL,terminal_reason=NULL,
                    progress_deadline_at='2030-01-01T00:00:00Z',
                    started_at=CASE WHEN ?1='running' THEN started_at END,
                    owner_incarnation_id=CASE WHEN ?1='running' THEN owner_incarnation_id END,
                    location_high_watermark_id=NULL WHERE id=?2",
            )
            .bind(status)
            .bind(i64::try_from(gap.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_assignment_counts_failed_inventory_attempts() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let gap = running_session(&f, 30).await.id;
        f.cp.fail_scan_session(fail_input(&f, gap, "interrupted"))
            .await
            .unwrap();
        verify_keyed_group(&f).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        // An interrupted full walk left this primary untouched. An interrupted
        // inventory in the same position would already have blocked selection.
        sqlx::query("UPDATE scan_sessions SET scope='inventory' WHERE id=?")
            .bind(i64::try_from(gap.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    async fn pin_after_unrelated_walk() -> (Fixture, ScanSessionId) {
        let f = fixture().await;
        sqlx::query("UPDATE library_roots SET root_epoch=2 WHERE id=?")
            .bind(i64::try_from(f.root_id.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let gap = find(&f, vec![seen("other.mkv", 'a', None)]).await;
        f.cp.fail_scan_session(fail_input(&f, gap, "partial"))
            .await
            .unwrap();
        verify_keyed_group(&f).await;
        publish_inventory(&f, &["a", "b", "other"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        (f, gap)
    }

    #[tokio::test]
    async fn inventory_assignment_checks_the_owner_between_revision_and_start() {
        let (f, gap) = pin_after_unrelated_walk().await;
        redirect_owner(&f, gap).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_checks_epochs_before_admission() {
        let (f, gap) = pin_after_unrelated_walk().await;
        // The pinned revision and selection agree on epoch 2. A full
        // walk at epoch 1 in between would require a backwards change.
        sqlx::query("UPDATE scan_sessions SET root_epoch=1 WHERE id=?")
            .bind(i64::try_from(gap.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_distinguishes_an_unrelated_full_sighting() {
        let (f, gap) = pin_after_unrelated_walk().await;
        // A full sighting of a would have displaced its selectable group.
        sqlx::query("UPDATE scan_observations SET provider_relative_locator='a.mkv' WHERE scan_session_id=?")
            .bind(i64::try_from(gap.0).unwrap()).execute(f.cp.pool_for_test()).await.unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_rejects_lost_pre_request_assignment() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let (id, lease) = select_group(&f).await;
        f.cp.fail_scan_session(fail_input(&f, id, "before-batch"))
            .await
            .unwrap();
        f.cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        let (assigned, selected) = upgraded_pin(&f).await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        // The earlier pin proves even this requestless selection needed one.
        let changed = sqlx::query("DELETE FROM verification_membership WHERE session_id=?")
            .bind(i64::try_from(selected.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        // Remove the digest too, so only the earlier pin witnesses the upgrade.
        sqlx::query("DELETE FROM verification_groups WHERE inventory_session_id=?")
            .bind(i64::try_from(assigned.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_lease_checks_the_original_pin() {
        let f = fixture().await;
        let original = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let current = publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        redirect_lease(&f, original, current).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_checks_the_original_pin_after_an_omission() {
        let f = fixture().await;
        let rev = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        publish_inventory(&f, &["b"], vec![]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].missing && page[0].verified_at.is_none());
        select_entry(&f, page[1].id).await;
        // Absence explains clearing, but cannot explain a missing source lease.
        sqlx::query("UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=?")
            .bind(i64::try_from(rev.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_retained_pin_requires_its_original_inventory_lease() {
        let f = fixture().await;
        let cp = &f.cp;
        let source = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let first =
            voom_core::ScanRequestId(u64::try_from(request_state(&f, entry).await.0).unwrap());
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let other = cp.inventory_page(f.root_id, Some(entry), 1).await.unwrap()[0].id;
        cp.request_inventory_verification(other, 30).await.unwrap();
        let ScanRunOutcome::Queued(refresh) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("refresh must wait")
        };
        cp.cancel_scan_request(refresh.request_id).await.unwrap();

        // The latest request checks a newer revision. Retained evidence still
        // depends on the revision pinned by the first request.
        assert_eq!(
            cp.scan_request(refresh.request_id).await.unwrap().status,
            voom_core::ScanRequestStatus::Cancelled
        );
        let cancelled = cp.inventory_page(f.root_id, None, 1).await.unwrap();
        assert_eq!(cancelled[0].id, entry);
        assert!(cancelled[0].verified_at.is_some());
        assert!(cp.scan_request(first).await.is_ok());
        sqlx::query("UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=?")
            .bind(i64::try_from(source.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(matches!(
            cp.scan_request(first).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_counts_physical_observations() {
        let f = fixture().await;
        let (_, first) = upgraded_pin(&f).await;
        verify_keyed_group(&f).await;
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        // Unique per locator, yet both counters still report one movie.
        let mut writer = cp.pool_for_test().acquire().await.unwrap();
        writer.close_on_drop();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *writer)
            .await
            .unwrap();
        let extra = sqlx::query(
            "INSERT INTO scan_observations(scan_session_id,batch_sequence,ordinal,
                provider_relative_locator,provider_object_identity,size_bytes,
                modified_at,stability_started_at,stability_confirmed_at,evidence_json)
             SELECT scan_session_id,1,0,'other.mkv',provider_object_identity,
                size_bytes,modified_at,stability_started_at,stability_confirmed_at,evidence_json
             FROM scan_observations WHERE scan_session_id=?",
        )
        .bind(i64::try_from(first.0).unwrap())
        .execute(&mut *writer)
        .await
        .unwrap();
        writer.close().await.unwrap();
        assert_eq!(extra.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_checks_prior_settlement() {
        let f = fixture().await;
        let (_, first) = upgraded_pin(&f).await;
        verify_keyed_group(&f).await;
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        let (ticket, lease): (i64, i64) = sqlx::query_as(
            "SELECT ticket_id,lease_id FROM verification_membership WHERE session_id=?",
        )
        .bind(i64::try_from(first.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
        check_publisher_settlements(&f, ticket, lease).await;
    }

    #[tokio::test]
    async fn inventory_assignment_checks_retirement_before_admission() {
        let (f, gap) = pin_after_unrelated_walk().await;
        let changed = sqlx::query(
            "INSERT INTO file_locations(file_version_id,address_state,storage_root_id,
                 provider_relative_locator,observed_at,retired_at,retired_by_scan_session_id)
             SELECT file_version_id,address_state,storage_root_id,provider_relative_locator,
                 observed_at,observed_at,? FROM file_locations
             WHERE provider_relative_locator='a.mkv' AND retired_at IS NULL",
        )
        .bind(i64::try_from(gap.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_preserves_an_original_group_after_replacement() {
        let f = fixture().await;
        let (original, _) = upgraded_pin(&f).await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_none());
        select_entry(&f, page[1].id).await;
        let damaged = sqlx::query(
            "UPDATE verification_groups SET digest=zeroblob(32)
             WHERE inventory_session_id=? AND primary_locator='a.mkv'",
        )
        .bind(i64::try_from(original.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(damaged.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_repeat_failed_before_acceptance_still_has_a_root_epoch() {
        let f = fixture().await;
        sqlx::query("UPDATE library_roots SET root_epoch=2 WHERE id=?")
            .bind(i64::try_from(f.root_id.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let (first, lease) = select_group(&f).await;
        f.cp.fail_scan_session(fail_input(&f, first, "no-batch"))
            .await
            .unwrap();
        f.cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        verify_keyed_group(&f).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        sqlx::query("UPDATE scan_sessions SET root_epoch=1 WHERE id=?")
            .bind(i64::try_from(first.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_assignment_masks_group_values_only_for_publication() {
        let f = fixture().await;
        let original = publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let entry = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let request =
            voom_core::ScanRequestId(u64::try_from(request_state(&f, entry).await.0).unwrap());
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        sqlx::query(
            "UPDATE scan_observations SET modified_at='bad-time'
            WHERE scan_session_id=? AND provider_relative_locator='a.mkv'",
        )
        .bind(i64::try_from(original.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        let error = f.cp.scan_request(request).await.unwrap_err();
        assert!(
            !error.to_string().contains("publication history"),
            "{error:?}"
        );
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_publication_times_do_not_echo_malformed_values() {
        for damage in [
            "UPDATE scan_sessions SET started_at='bad-time'",
            "UPDATE inventory_entries SET verified_at='bad-time'",
            "UPDATE scan_observations SET modified_at='bad-time'",
        ] {
            let f = fixture().await;
            whole_scan(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
            sqlx::query(damage)
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_historical_sessions_do_not_echo_malformed_timestamps() {
        for selected in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            let source = if selected {
                publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
                verify_keyed_group(&f).await
            } else {
                whole_scan(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
                cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].last_session_id
            };
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            sqlx::query("UPDATE scan_sessions SET started_at='bad-time' WHERE id=?")
                .bind(i64::try_from(source.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_authority_checks_the_direct_attempt_ticket() {
        let f = fixture().await;
        let original = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let selected = verify_keyed_group(&f).await;
        // The pin still agrees with its own lease, but the request now names another ticket.
        sqlx::query("UPDATE scan_request_attempts SET ticket_id=(
            SELECT l.ticket_id FROM leases l JOIN scan_sessions s ON s.scoped_lease_id=l.id WHERE s.id=?)
            WHERE session_id=?").bind(i64::try_from(original.0).unwrap()).bind(i64::try_from(selected.0).unwrap())
            .execute(f.cp.pool_for_test()).await.unwrap();
        reject_bad_proof(&f).await;
    }

    async fn redirect_lease(f: &Fixture, target: ScanSessionId, other: ScanSessionId) {
        let changed = sqlx::query(
            "UPDATE scan_sessions SET scoped_lease_id=(
                SELECT scoped_lease_id FROM scan_sessions WHERE id=?) WHERE id=?",
        )
        .bind(i64::try_from(other.0).unwrap())
        .bind(i64::try_from(target.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    }

    #[tokio::test]
    async fn inventory_direct_lease_checks_the_current_walk_before_queueing() {
        let f = fixture().await;
        let first = publish_inventory(&f, &["a", "b"], vec![]).await;
        let current = publish_inventory(&f, &["a", "b"], vec![]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert_eq!(page[0].membership_session_id, Some(current));
        select_entry(&f, page[1].id).await;
        redirect_lease(&f, current, first).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_selection_checks_members_before_queueing() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, entries[1].id).await;
        // b keeps admission busy. The request and event for a must never commit.
        sqlx::query(
            "UPDATE inventory_groups SET sidecars_json='[[]]' WHERE primary_locator='a.mkv'",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_selection_checks_assignments_even_without_a_batch() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let (id, lease) = select_group(&f).await;
        cp.fail_scan_session(fail_input(&f, id, "before-batch"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, entries[1].id).await;
        // A singleton decodes successfully but disagrees with the first assignment.
        sqlx::query("UPDATE inventory_groups SET sidecars_json='[]' WHERE primary_locator='a.mkv'")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    async fn retained_direct_walks(f: &Fixture) -> [ScanSessionId; 3] {
        // Every inventory starts on an idle root, without a request row.
        let original = publish_inventory(f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(f).await;
        let middle = publish_inventory(f, &["a"], vec![keyed_group()]).await;
        let current = publish_inventory(f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(f, page[1].id).await;
        [original, middle, current]
    }

    #[tokio::test]
    async fn inventory_direct_lease_checks_the_original_pin() {
        let f = fixture().await;
        let [original, _, current] = retained_direct_walks(&f).await;
        redirect_lease(&f, original, current).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_direct_lease_checks_the_middle_walk() {
        let f = fixture().await;
        let [_, middle, current] = retained_direct_walks(&f).await;
        redirect_lease(&f, middle, current).await;
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_authority_checks_the_ticket_of_a_middle_lease() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let (first, lease) = select_group(&f).await;
        // Queue the middle inventory to give it an independent request and attempt.
        let ScanRunOutcome::Queued(walk) = cp.request_inventory(f.root_id, 30).await.unwrap()
        else {
            panic!("inventory must wait for verification")
        };
        finish_keyed_verification(&f, first, lease, "a").await;
        cp.admit_waiting_scan(f.root_id, T0).await.unwrap();
        let admitted = cp.scan_request(walk.request_id).await.unwrap();
        let middle = admitted.scan_session_id.unwrap();
        let lease =
            acquire_scan_lease(&f, admitted.ticket_id.unwrap(), Duration::seconds(60)).await;
        cp.start_scoped_scan_session(start_input(&f, middle, "middle"), Some(lease.id))
            .await
            .unwrap();
        finish_inventory(&f, middle, lease, &["a"], vec![keyed_group()]).await;
        let last = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        assert!(
            cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        assert!(cp.scan_request(walk.request_id).await.is_ok());
        redirect_lease(&f, middle, last).await;
        assert!(matches!(
            cp.scan_request(walk.request_id).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_selection_checks_every_inherited_binding() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let middle = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        assert!(
            f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        // The publisher and the new group both check out independently.
        sqlx::query("UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=?")
            .bind(i64::try_from(middle.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_rejects_invalid_publisher_and_inherited_positions() {
        for publisher in [true, false] {
            let f = fixture().await;
            whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
            let middle = publish_inventory(&f, &["a"], vec![]).await;
            publish_inventory(&f, &["a"], vec![]).await;
            assert!(
                f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                    .verified_at
                    .is_some()
            );
            sqlx::query("UPDATE scan_observations SET ordinal=7 WHERE scan_session_id=?")
                .bind(if publisher {
                    1
                } else {
                    i64::try_from(middle.0).unwrap()
                })
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_checks_the_original_pin_after_an_omission() {
        let f = fixture().await;
        let rev = publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        publish_inventory(&f, &["b"], vec![]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].missing && page[0].verified_at.is_none());
        select_entry(&f, page[1].id).await;
        // Absence explains clearing, but cannot explain a missing source lease.
        sqlx::query("UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=?")
            .bind(i64::try_from(rev.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    async fn unread_full_walk(f: &Fixture) -> ScanSessionId {
        full_walk_except(f, "a.mkv").await
    }

    async fn full_walk_except(f: &Fixture, path: &str) -> ScanSessionId {
        let id = request(f).await.id;
        f.cp.start_scan_session(start_input(f, id, &format!("start-{id}")))
            .await
            .unwrap();
        let mut input = complete_input(f, id, &format!("unread-{id}"), None, 0);
        input
            .unread
            .push(ProviderRelativeLocator::new(path.into()).unwrap());
        f.cp.complete_scan_session(input).await.unwrap();
        id
    }

    // A legitimate advance clears verification. Its absence cannot excuse
    // an impossible sequence between the publisher and the new inventory.
    async fn cleared_after_advance(
        walks: usize,
        evidence: Option<&str>,
    ) -> (Fixture, ScanSessionId) {
        let f = fixture().await;
        sqlx::query("UPDATE library_roots SET root_epoch=2 WHERE id=?")
            .bind(i64::try_from(f.root_id.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        whole_scan(&f, vec![seen("a.mkv", 'a', evidence)]).await;
        apply_start_root_fence(&f, StartRootFence::EpochDrift).await;
        for _ in 1..walks {
            unread_full_walk(&f).await;
        }
        let gap = unread_full_walk(&f).await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(!entries[0].stale_root && entries[0].verified_at.is_none());
        select_entry(&f, entries[1].id).await;
        (f, gap)
    }

    #[tokio::test]
    async fn inventory_epoch_order_allows_clearing_and_waiting_on_an_advance() {
        let (f, _) = cleared_after_advance(1, Some("movie")).await;
        let id = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        f.cp.request_inventory_verification(id, 30).await.unwrap();
        let (_, status, attempts) = request_state(&f, id).await;
        assert_eq!((status.as_str(), attempts), ("waiting", 0));
    }

    #[tokio::test]
    async fn inventory_epoch_order_rejects_a_reversal_with_cleared_proof() {
        for evidence in [None, Some("movie")] {
            let (f, gap) = cleared_after_advance(1, evidence).await;
            sqlx::query("UPDATE scan_sessions SET root_epoch=1 WHERE id=?")
                .bind(i64::try_from(gap.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_epoch_order_keeps_the_last_epoch_across_walk_pages() {
        let (f, gap) = cleared_after_advance(33, Some("movie")).await;
        // Walk 33 still matches the publisher, but precedes walk 32 in epoch.
        sqlx::query("UPDATE scan_sessions SET root_epoch=2 WHERE id=?")
            .bind(i64::try_from(gap.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    async fn reject_unread_epoch_reversal(publisher_epoch: i64, unread_epoch: i64) {
        let f = fixture().await;
        let cp = &f.cp;
        sqlx::query("UPDATE library_roots SET root_epoch=? WHERE id=?")
            .bind(publisher_epoch)
            .bind(i64::try_from(f.root_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
        let gap = unread_full_walk(&f).await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(entries[0].verified_at.is_some());
        select_entry(&f, entries[1].id).await;
        // Both epochs must be individually valid for the current root.
        if unread_epoch > publisher_epoch {
            apply_start_root_fence(&f, StartRootFence::EpochDrift).await;
        }
        sqlx::query("UPDATE scan_sessions SET root_epoch=? WHERE id=?")
            .bind(unread_epoch)
            .bind(i64::try_from(gap.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_unread_epoch_cannot_precede_the_publisher() {
        reject_unread_epoch_reversal(2, 1).await;
    }

    #[tokio::test]
    async fn inventory_unread_epoch_cannot_follow_the_inheriting_inventory() {
        reject_unread_epoch_reversal(1, 2).await;
    }

    #[tokio::test]
    async fn inventory_unread_epoch_advance_allows_cleared_proof() {
        let f = fixture().await;
        whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
        apply_start_root_fence(&f, StartRootFence::EpochDrift).await;
        unread_full_walk(&f).await;
        publish_inventory(&f, &["a"], vec![]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 1).await.unwrap();
        assert!(!entries[0].stale_root && entries[0].verified_at.is_none());
        select_entry(&f, entries[0].id).await;
    }

    #[tokio::test]
    async fn inventory_unread_survivor_cannot_lose_selected_proof_before_queueing() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let gap = unread_full_walk(&f).await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].verified_at.is_some());
        select_entry(&f, page[1].id).await;
        // A readable omission would have retired this location or left
        // a hold on it. Neither happened, even after the second listing.
        let damaged = sqlx::query(
            "UPDATE inventory_entries SET verified_at=NULL, verified_session_id=NULL
             WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NULL
              AND EXISTS(SELECT 1 FROM file_locations l JOIN scan_sessions s ON s.id=?
               WHERE l.provider_relative_locator='a.mkv' AND l.epoch=0 AND l.retired_at IS NULL
                 AND l.id<=s.location_high_watermark_id)",
        )
        .bind(i64::try_from(gap.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(damaged.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_retirement_preserves_a_required_arrival_at_omission() {
        for history in ["late", "rename", "forced"] {
            let (f, file, _) = before_required_arrival("a.mkv").await;
            let cp = &f.cp;
            if history == "late" {
                publish_inventory(&f, &["b"], vec![]).await;
            }
            move_between_roots(&f, file, f.root_id).await;
            if history != "late" {
                publish_inventory(&f, &["b"], vec![]).await;
            }
            full_walk_except(&f, "other.mkv").await;
            publish_inventory(&f, &["b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            // A single inbound move dates the final address at the
            // exact omission start. A spare rename can defer it.
            if history == "rename" {
                sqlx::query("UPDATE file_locations SET epoch=epoch+1 WHERE id=?")
                    .bind(i64::try_from(file).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
            }
            sqlx::query("UPDATE inventory_entries SET withheld_location_id=NULL WHERE provider_relative_locator='a.mkv'")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            if history == "forced" {
                reject_bad_proof(&f).await;
            } else {
                assert!(cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].missing);
                assert!(matches!(
                    cp.request_inventory_verification(page[0].id, 30).await,
                    Err(voom_core::VoomError::Conflict(_))
                ));
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_route_counts_entry_and_return_once() {
        for competitor_first in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            let away = create_root(cp, f.node_id, "away").await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let held = seed_rooted_location(
                cp,
                f.root_id,
                if competitor_first { "c.mkv" } else { "a.mkv" },
            )
            .await;
            let higher = seed_rooted_location(
                cp,
                f.root_id,
                if competitor_first {
                    "a.mkv"
                } else {
                    "higher.mkv"
                },
            )
            .await;
            let (walk, lease) = start_reinventory(&f).await;
            retire_without_scan(&f, higher).await;
            if competitor_first {
                // The start names a competing occupant. Enter A after
                // it vacates but before the first missing lookup.
                rename_to_a(&f, held).await;
            }
            finish_inventory(&f, walk, lease, &["b"], vec![]).await;
            move_between_roots(&f, held, away).await;
            for _ in 0..2 {
                publish_inventory(&f, &["b"], vec![]).await;
            }
            // One absence explains both empty starts. A later exact
            // mark forces return to this root, possibly at another path.
            if !competitor_first {
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='c.mkv' WHERE id=?",
                )
                .bind(i64::try_from(held).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            }
            move_between_roots(&f, held, f.root_id).await;
            publish_inventory(&f, &["b"], vec![]).await;
            if !competitor_first {
                seed_rooted_location(cp, f.root_id, "a.mkv").await;
                full_walk_except(&f, "c.mkv").await;
                rename_to_a(&f, held).await;
                publish_inventory(&f, &["b"], vec![]).await;
            }
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            assert!(matches!(
                cp.request_inventory_verification(page[0].id, 30).await,
                Err(voom_core::VoomError::Conflict(_))
            ));
            let changed = sqlx::query("UPDATE file_locations SET epoch=2 WHERE id=? AND epoch=3")
                .bind(i64::try_from(held).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    async fn rename_to_a(f: &Fixture, file: u64) {
        sqlx::query(
            "UPDATE file_locations SET provider_relative_locator='a.mkv',epoch=epoch+1 WHERE id=?",
        )
        .bind(i64::try_from(file).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn inventory_projection_route_prices_entry_after_a_competing_retirement() {
        for moves in [3, 2] {
            let f = fixture().await;
            verify_then_omit(&f, "retirement").await;
            let held = seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
            let high = seed_rooted_location(&f.cp, f.root_id, "higher.mkv").await;
            relist_and_select_b(&f).await;
            // Allocation by the retiring start forces entry at relist.
            // The busy root's empty start then costs departure and return.
            retire_without_scan(&f, high).await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(i64::try_from(held).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE scope='full'")
                .bind(i64::try_from(high).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE scope='verify' AND status='running'")
                .execute(f.cp.pool_for_test()).await.unwrap();
            check_a_alone(&f, None, moves == 3).await;
        }
    }

    #[tokio::test]
    async fn inventory_gap_missing_keeps_only_the_first_omission_lookup() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let file = seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
        publish_inventory(&f, &["b"], vec![]).await;
        // A was present at the first omission. A later retirement does
        // not make the entry present again or repeat the missing lookup.
        assert_eq!(whole_scan(&f, vec![seen("other.mkv", 'b', None)]).await, 1);
        publish_inventory(&f, &["b"], vec![]).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(page[0].missing);
        select_entry(&f, page[1].id).await;
        let removed = sqlx::query(
            "UPDATE inventory_entries SET withheld_location_id=NULL
             WHERE provider_relative_locator='a.mkv' AND withheld_location_id=?",
        )
        .bind(i64::try_from(file).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(removed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_later_exact_start_dates_the_return_of_a_missing_hold() {
        for (retiring_walk, moves, valid) in [
            (true, 2, true),
            (false, 2, true),
            (true, 1, false),
            (false, 1, false),
        ] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let held = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            publish_inventory(&f, &["b"], vec![]).await;
            let other = seed_rooted_location(cp, f.root_id, "other.mkv").await;
            if retiring_walk {
                // Only the retirement places the other file. A higher
                // watermark prevents the start from naming it directly.
                seed_rooted_location(cp, f.root_id, "higher.mkv").await;
                unread_full_walk(&f).await;
            } else {
                // The exact start alone places the stationary file.
                publish_inventory(&f, &["b"], vec![]).await;
                retire_without_scan(&f, other).await;
            }
            publish_inventory(&f, &["b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            // The later starts name the held file. Its undated end can
            // no longer precede the competing occupant at A.
            retire_without_scan(&f, held).await;
            sqlx::query("UPDATE file_locations SET epoch=epoch+? WHERE id=?")
                .bind(moves)
                .bind(i64::try_from(held).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            sqlx::query("UPDATE file_locations SET provider_relative_locator='a.mkv' WHERE id=?")
                .bind(i64::try_from(other).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            if valid {
                assert!(cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].missing);
                assert!(matches!(
                    cp.request_inventory_verification(page[0].id, 30).await,
                    Err(voom_core::VoomError::Conflict(_))
                ));
            } else {
                reject_bad_proof(&f).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_missing_hold_needs_a_return_after_another_retirement() {
        for history in ["departure", "undated", "return", "one move"] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let file = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            seed_rooted_location(cp, f.root_id, "higher.mkv").await;
            publish_inventory(&f, &["b"], vec![]).await;
            let retired = seed_rooted_location(cp, f.root_id, "other.mkv").await;
            unread_full_walk(&f).await;
            match history {
                "undated" => retire_without_scan(&f, file).await,
                "departure" => {
                    let away = create_root(cp, f.node_id, "away").await;
                    move_between_roots(&f, file, away).await;
                }
                _ => {
                    sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                        .bind(if history == "return" { 2_i64 } else { 1 })
                        .bind(i64::try_from(file).unwrap())
                        .execute(cp.pool_for_test())
                        .await
                        .unwrap();
                }
            }
            publish_inventory(&f, &["b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            // The first omission already acquired A. To be live there
            // again after another file's retirement takes two moves.
            sqlx::query("UPDATE file_locations SET provider_relative_locator='a.mkv' WHERE id=?")
                .bind(i64::try_from(retired).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            if history == "one move" {
                reject_bad_proof(&f).await;
            } else {
                assert!(cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].missing);
                assert!(matches!(
                    cp.request_inventory_verification(page[0].id, 30).await,
                    Err(voom_core::VoomError::Conflict(_))
                ));
            }
        }
    }

    #[tokio::test]
    async fn inventory_gap_missing_after_retirement() {
        let f = relisted_after_retirement(true).await;
        // The later omission repeated the live lookup. It cannot have
        // acquired the file already retired before the last sighting.
        let changed = sqlx::query(
            "UPDATE inventory_entries SET withheld_location_id=(
                SELECT id FROM file_locations WHERE retired_by_scan_session_id IS NOT NULL)
             WHERE provider_relative_locator='a.mkv' AND missing=1 AND withheld_location_id IS NULL",
        )
        .execute(f.cp.pool_for_test()).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_route_prices_entry_after_a_readable_omission() {
        async fn inventory(f: &Fixture, sidecar: bool) {
            if sidecar {
                publish_inventory(f, &["a", "b"], vec![keyed_group()]).await;
                return;
            }
            let (id, lease) = start_reinventory(f).await;
            f.cp.accept_scan_observation_batch(batch_of(
                f,
                id,
                0,
                &format!("keyed-{id}"),
                vec![keyed("a.mkv", 'a', None), seen("b.mkv", 'b', None)],
            ))
            .await
            .unwrap();
            let done = complete_input(f, id, &format!("done-{id}"), Some(0), 2);
            f.cp.complete_scoped_scan_session(done, Some(0))
                .await
                .unwrap();
            f.cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        }

        for (moves, sidecar) in [(3, false), (2, false), (2, true)] {
            let f = fixture().await;
            let cp = &f.cp;
            inventory(&f, sidecar).await;
            if sidecar {
                verify_keyed_group(&f).await;
            } else {
                let (id, lease) = select_group(&f).await;
                cp.accept_scan_observation_batch(batch_of(
                    &f,
                    id,
                    0,
                    "one",
                    vec![keyed("a.mkv", 'a', Some("film"))],
                ))
                .await
                .unwrap();
                cp.complete_scan_session(complete_input(&f, id, "done", Some(0), 1))
                    .await
                    .unwrap();
                cp.release_lease(lease.id, json!({}), cp.clock().now())
                    .await
                    .unwrap();
            }
            seed_rooted_location(cp, f.root_id, "higher.mkv").await;
            unread_full_walk(&f).await;
            // A second copy can witness the relist but cannot be a
            // protecting primary for the same asset. A sidecar can.
            let alias = sqlx::query(
                "INSERT INTO file_locations(file_version_id,address_state,storage_root_id,
                 provider_relative_locator,observed_at)
                 SELECT file_version_id,address_state,storage_root_id,'alias.mkv',observed_at
                 FROM file_locations WHERE provider_relative_locator='a.mkv'",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap()
            .last_insert_rowid();
            inventory(&f, sidecar).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(page[0].verified_at.is_some());
            select_entry(&f, page[1].id).await;
            // Losing proof at this identical relist needs a readable gap.
            // A was already allocated and could only enter after the walk.
            let held: i64 = sqlx::query_scalar(
                "UPDATE file_locations SET epoch=? WHERE provider_relative_locator='a.mkv' RETURNING id",
            )
            .bind(moves)
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE inventory_entries SET withheld_location_id=?,verified_at=NULL,
                 verified_session_id=NULL WHERE provider_relative_locator='a.mkv'",
            )
            .bind(held)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            retire_without_scan(&f, u64::try_from(alias).unwrap()).await;
            if sidecar {
                sqlx::query("UPDATE file_locations SET retired_at=observed_at,epoch=epoch+1 WHERE provider_relative_locator='a.srt'")
                    .execute(cp.pool_for_test()).await.unwrap();
            }
            // An empty verification start needs a departure and return too.
            sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE scope='verify' AND status='running'")
                .execute(cp.pool_for_test()).await.unwrap();
            check_a_alone(&f, None, moves == 3 || sidecar).await;
        }
    }

    async fn verify_then_omit(f: &Fixture, gap: &str) {
        publish_inventory(f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(f).await;
        if gap == "inventory" {
            publish_inventory(f, &["b"], vec![]).await;
        } else {
            if gap == "arrival" {
                sqlx::query(
                    "UPDATE file_locations SET retired_at=observed_at, epoch=epoch+1
                     WHERE provider_relative_locator='a.mkv'",
                )
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            }
            whole_scan(f, vec![seen("other.mkv", 'b', None)]).await;
        }
    }

    async fn relist_and_select_b(f: &Fixture) {
        publish_inventory(f, &["a", "b"], vec![keyed_group()]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 8).await.unwrap();
        assert!(!entries[0].missing && entries[0].verified_at.is_none());
        let b = entries
            .iter()
            .find(|e| e.provider_relative_locator.as_str() == "b.mkv")
            .unwrap();
        select_entry(f, b.id).await;
    }

    #[tokio::test]
    async fn inventory_gap_relist_requires_the_witnessed_occupant() {
        for gap in ["inventory", "retirement", "arrival"] {
            let f = fixture().await;
            verify_then_omit(&f, gap).await;
            if gap != "inventory" {
                seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
            }
            relist_and_select_b(&f).await;
            let removed = sqlx::query(
                "UPDATE inventory_entries SET withheld_location_id=NULL
                 WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NOT NULL",
            )
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(removed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_gap_relist_keeps_an_earlier_viable_explanation() {
        let f = fixture().await;
        verify_then_omit(&f, "arrival").await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        // A replacement arriving after this first relist cannot disprove
        // the earlier omission, even if another unread walk sees its ID.
        seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
        unread_full_walk(&f).await;
        relist_and_select_b(&f).await;
        let id = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        f.cp.request_inventory_verification(id, 30).await.unwrap();
        let (_, status, attempts) = request_state(&f, id).await;
        assert_eq!((status.as_str(), attempts), ("waiting", 0));
    }

    #[tokio::test]
    async fn inventory_projection_retirement_needs_one_file_per_address() {
        let f = fixture().await;
        for path in ["a.mkv", "c.mkv", "higher.mkv"] {
            seed_rooted_location(&f.cp, f.root_id, path).await;
        }
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let scan = full_walk_except(&f, "higher.mkv").await;
        relist_and_select_b(&f).await;
        // The total, timestamps and higher start remain correct. Only
        // the number of retired files at this address changes.
        let changed = sqlx::query(
            "UPDATE file_locations SET provider_relative_locator='a.mkv'
             WHERE provider_relative_locator='c.mkv' AND retired_by_scan_session_id=?",
        )
        .bind(i64::try_from(scan.0).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_gap_retirement_cannot_share_a_survivors_address() {
        let f = fixture().await;
        verify_then_omit(&f, "retirement").await;
        let occupant = seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
        relist_and_select_b(&f).await;
        // Even with a matching hold, the replacement cannot have occupied
        // this same address before the other location's retirement.
        sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE scope='full'")
            .bind(i64::try_from(occupant).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_publisher_cannot_retire_its_observed_path() {
        let f = fixture().await;
        let retired = seed_rooted_location(&f.cp, f.root_id, "old.mkv").await;
        seed_rooted_location(&f.cp, f.root_id, "higher.mkv").await;
        assert_eq!(
            whole_scan(&f, vec![seen("a.mkv", 'a', Some("film"))]).await,
            2
        );
        relist_and_select_b(&f).await;
        // The changed group can explain losing proof. It cannot explain
        // the publisher retiring an observed path below its watermark.
        sqlx::query("UPDATE file_locations SET provider_relative_locator='a.mkv' WHERE id=?")
            .bind(i64::try_from(retired).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_successive_retirements_require_disjoint_occupancy() {
        for history in ["arrival", "rename", "overlap"] {
            let f = fixture().await;
            seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
            publish_inventory(&f, &["a"], vec![]).await;
            // Put the first retirement at the end of a 32-walk page.
            for _ in 0..30 {
                unread_full_walk(&f).await;
            }
            if history == "rename" {
                seed_rooted_location(&f.cp, f.root_id, "other.mkv").await;
            }
            let first = full_walk_except(&f, "other.mkv").await;
            if history == "rename" {
                // Already allocated, but free to move into the vacated address.
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='a.mkv',epoch=epoch+1
                     WHERE provider_relative_locator='other.mkv'",
                )
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            } else {
                seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
            }
            full_walk_except(&f, "other.mkv").await;
            let retired: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM file_locations WHERE provider_relative_locator='a.mkv'
                 AND retired_by_scan_session_id IS NOT NULL",
            )
            .fetch_one(f.cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(retired, 2);
            relist_and_select_b(&f).await;
            if history == "overlap" {
                // Only the first start changes. Both occupants are now
                // immobile and already allocated at that retirement.
                sqlx::query(
                    "UPDATE scan_sessions SET location_high_watermark_id=(
                       SELECT max(id) FROM file_locations) WHERE id=?",
                )
                .bind(i64::try_from(first.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            }
            check_a_alone(&f, None, history != "overlap").await;
        }
    }

    async fn retirement_with_other_sidecar() -> Fixture {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        whole_scan(
            &f,
            vec![with_sidecar(
                seen("other.mkv", 'b', Some("movie")),
                "other.srt",
                '5',
            )],
        )
        .await;
        relist_and_select_b(&f).await;
        f
    }

    #[tokio::test]
    async fn inventory_projection_checks_sidecars_before_matching_retirements() {
        for (change, valid) in [
            ("evidence_json", true),
            ("json_remove(evidence_json,'$.sidecars')", true),
            ("json_set(evidence_json,'$.sidecars',json('[]'))", true),
            (
                "json_set(evidence_json,'$.sidecars[0]',json_array('a.mkv','trailer',lower(hex(zeroblob(32))),1))",
                false,
            ),
            ("json_set(evidence_json,'$.sidecars',json('{}'))", false),
            ("json_set(evidence_json,'$.sidecars',NULL)", false),
            ("json_array(evidence_json)", false),
            ("json_set(evidence_json,'$.sidecars[0]',NULL)", false),
            (
                "json_remove(evidence_json,'$.sidecars[0].provider_relative_locator')",
                false,
            ),
            (
                "json_set(evidence_json,'$.sidecars[0].provider_relative_locator',NULL)",
                false,
            ),
            (
                "json_set(evidence_json,'$.sidecars[0].provider_relative_locator',42)",
                false,
            ),
        ] {
            let f = retirement_with_other_sidecar().await;
            // The only sidecar belongs to a different observation, outside
            // A's page. SQL NULL there prevents every retirement in the walk.
            let changed = sqlx::query(&format!(
                "UPDATE scan_observations SET evidence_json={change}
                 WHERE provider_relative_locator='other.mkv'"
            ))
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            check_a_alone(&f, None, valid).await;
        }
    }

    #[tokio::test]
    async fn inventory_gap_retirement_cannot_name_the_retiree_as_a_sidecar() {
        let f = retirement_with_other_sidecar().await;
        let named = sqlx::query(
            "UPDATE scan_observations SET evidence_json=json_set(
                evidence_json,'$.sidecars[0].provider_relative_locator','a.mkv')
             WHERE provider_relative_locator='other.mkv'",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(named.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_retirement_checks_an_arrival_before_the_previous_page_ended() {
        let (f, file, _) = before_required_arrival("c.mkv").await;
        for _ in 0..28 {
            unread_full_walk(&f).await;
        }
        move_between_roots(&f, file, f.root_id).await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
        full_walk_except(&f, "c.mkv").await;
        // At the end of the first page A became vacant. C still
        // needs a rename after the earlier exact start on this root.
        sqlx::query(
            "UPDATE file_locations SET provider_relative_locator='a.mkv',epoch=epoch+1 WHERE id=?",
        )
        .bind(i64::try_from(file).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        full_walk_except(&f, "other.mkv").await;
        relist_and_select_b(&f).await;
        f.cp.inventory_page(f.root_id, None, 1).await.unwrap();
        sqlx::query("UPDATE file_locations SET epoch=epoch-1 WHERE id=?")
            .bind(i64::try_from(file).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_next_retiree_must_belong_to_a_local_walk() {
        for after in ["inventory", "retirement", "publisher"] {
            let mut f = fixture().await;
            let original = f.root_id;
            let other = create_root(&f.cp, f.node_id, "other").await;
            let file = seed_rooted_location(&f.cp, other, "a.mkv").await;
            seed_rooted_location(&f.cp, other, "higher.mkv").await;
            if after == "retirement" {
                seed_rooted_location(&f.cp, original, "a.mkv").await;
            }
            publish_inventory(&f, &["a", "b"], vec![]).await;
            if after == "publisher" {
                whole_scan(&f, vec![seen("a.mkv", 'a', None)]).await;
            } else if after == "retirement" {
                assert_eq!(whole_scan(&f, vec![seen("other.mkv", 'b', None)]).await, 1);
            }
            f.root_id = other;
            full_walk_except(&f, "higher.mkv").await;
            f.root_id = original;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let page = f.cp.inventory_page(original, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            // No hold points to this file. A publisher or retirement
            // immediately before the foreign scan cannot hide it.
            let changed = sqlx::query(
                "UPDATE file_locations SET storage_root_id=?
                 WHERE id=? AND retired_by_scan_session_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM inventory_entries WHERE withheld_location_id=?)",
            )
            .bind(i64::try_from(original.0).unwrap())
            .bind(i64::try_from(file).unwrap())
            .bind(i64::try_from(file).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_requires_a_possible_retirement_before_queueing() {
        for damage in [
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE scope='full'",
            "UPDATE scan_sessions SET retired_location_count=0 WHERE scope='full'",
            "UPDATE file_locations SET retired_at='2001-01-01T00:00:00Z' WHERE retired_by_scan_session_id IS NOT NULL",
            "UPDATE file_locations SET epoch=0 WHERE retired_by_scan_session_id IS NOT NULL",
        ] {
            let f = relisted_after_retirement(false).await;
            let changed = sqlx::query(damage)
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
        // A real retirement explains the lost proof after a matching relist.
        let f = relisted_after_retirement(false).await;
        let id = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        f.cp.request_inventory_verification(id, 30).await.unwrap();
        let (_, status, attempts) = request_state(&f, id).await;
        assert_eq!((status.as_str(), attempts), ("waiting", 0));
    }

    #[tokio::test]
    async fn inventory_projection_distinguishes_retirement_from_a_full_unread_gap() {
        let f = fixture().await;
        whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
        unread_full_walk(&f).await;
        assert!(
            f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        assert_eq!(
            whole_scan(&f, vec![seen("b.mkv", 'b', Some("other"))]).await,
            1
        );
        assert!(f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].missing);
        sqlx::query(
            "UPDATE inventory_entries SET missing=0,
            verified_at=(SELECT accepted_at FROM scan_observation_batches WHERE scan_session_id=1),
            verified_session_id=1 WHERE provider_relative_locator='a.mkv'",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_gap_retiree_at_start() {
        let f = fixture().await;
        let cp = &f.cp;
        let a = seed_rooted_location(cp, f.root_id, "a.mkv").await;
        seed_rooted_location(cp, f.root_id, "higher.mkv").await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        // The higher ID dates A, but is no longer the live maximum.
        sqlx::query("UPDATE file_locations SET retired_at=observed_at, epoch=1 WHERE provider_relative_locator='higher.mkv'")
            .execute(cp.pool_for_test()).await.unwrap();
        let b = cp.inventory_page(f.root_id, None, 2).await.unwrap()[1].id;
        let (start, lease) = select_entry(&f, b).await;
        cp.fail_scan_session(fail_input(&f, start, "before-retirement"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        assert_eq!(whole_scan(&f, vec![seen("other.mkv", 'c', None)]).await, 1);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM scan_sessions WHERE location_high_watermark_id=?",
        )
        .bind(i64::try_from(a).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(count, 2);
        publish_inventory(&f, &["a", "b"], vec![]).await;
        cp.inventory_page(f.root_id, None, 3).await.unwrap();
        select_entry(&f, b).await;
        // Only A's later retirement proves that the intervening start
        // was not empty. The higher watermark has no dated retirement.
        sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE id=?")
            .bind(i64::try_from(start.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    async fn relisted_after_retirement(missing: bool) -> Fixture {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        // Leave the sidecar unread so only the primary retires.
        let gap = request(&f).await.id;
        f.cp.start_scan_session(start_input(&f, gap, "retire-primary"))
            .await
            .unwrap();
        let mut done = complete_input(&f, gap, "retired", None, 0);
        done.unread
            .push(ProviderRelativeLocator::new("a.srt".into()).unwrap());
        let outcome = f.cp.complete_scan_session(done).await.unwrap();
        assert_eq!(outcome.retired_location_count, 1);
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(!entries[0].missing && entries[0].verified_at.is_none());
        if missing {
            publish_inventory(&f, &["b"], vec![]).await;
            assert!(f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].missing);
        }
        select_entry(&f, entries[1].id).await;
        f
    }

    #[tokio::test]
    async fn inventory_gap_relist_cannot_acquire_a_retired_location() {
        let f = relisted_after_retirement(false).await;
        let damaged = sqlx::query(
            "UPDATE inventory_entries SET withheld_location_id=(
             SELECT id FROM file_locations WHERE retired_by_scan_session_id IS NOT NULL)
             WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NULL",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(damaged.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_verification_excludes_an_earlier_acquisition() {
        for (relist, changed_again) in [(false, false), (true, true), (true, false)] {
            let f = fixture().await;
            let cp = &f.cp;
            let group = inventory_group("a");
            publish_inventory(&f, &["a", "b"], vec![]).await;
            publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
            let b = cp.inventory_page(f.root_id, None, 2).await.unwrap()[1].id;
            let (id, lease) = select_entry(&f, b).await;
            cp.fail_scan_session(fail_input(&f, id, "before-arrival"))
                .await
                .unwrap();
            cp.release_lease(lease.id, json!({}), cp.clock().now())
                .await
                .unwrap();
            let late = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            let groups = if changed_again { vec![] } else { vec![group] };
            if relist {
                publish_inventory(&f, &["a", "b"], groups).await;
            }
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, b).await;
            if changed_again {
                // A second group change looks up the newly arrived file.
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            } else {
                // No new lookup. B's start still saw an empty root after
                // the only change, so the valid empty hold must survive.
                let changed = sqlx::query(
                    "UPDATE inventory_entries SET withheld_location_id=?
                     WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NULL",
                )
                .bind(i64::try_from(late).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
                assert_eq!(changed.rows_affected(), 1);
                reject_bad_proof(&f).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_gap_another_verification_can_witness_a_retired_primary() {
        for witnessed in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            seed_rooted_location(cp, f.root_id, "a.mkv").await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
            let b = cp.inventory_page(f.root_id, None, 2).await.unwrap()[1].id;
            if witnessed {
                let (id, lease) = select_entry(&f, b).await;
                cp.fail_scan_session(fail_input(&f, id, "other"))
                    .await
                    .unwrap();
                cp.release_lease(lease.id, json!({}), cp.clock().now())
                    .await
                    .unwrap();
            }
            sqlx::query(
                "UPDATE file_locations SET retired_at=observed_at, epoch=epoch+1
                 WHERE provider_relative_locator='a.mkv'",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, b).await;
            let changed = sqlx::query(
                "UPDATE inventory_entries SET withheld_location_id=NULL
                 WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NOT NULL",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            if witnessed {
                // B's start proves A remained live through the changed group.
                reject_bad_proof(&f).await;
            } else {
                // Without B's start the retirement could predate the lookup.
                cp.inventory_page(f.root_id, None, 2).await.unwrap();
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                let (_, state, _) = request_state(&f, page[0].id).await;
                assert_eq!(state, "waiting");
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_rename_still_requires_presence_at_a_later_start() {
        for moves in [2, 1] {
            let f = fixture().await;
            let cp = &f.cp;
            create_root(cp, f.node_id, "away").await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            // B starts with an empty root. Only a departure and a return
            // could explain a held file now live at C on the same root.
            select_entry(&f, page[1].id).await;
            let file = seed_rooted_location(cp, f.root_id, "c.mkv").await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(i64::try_from(file).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            sqlx::query("UPDATE inventory_entries SET withheld_location_id=? WHERE provider_relative_locator='a.mkv'")
                .bind(i64::try_from(file).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            if moves == 1 {
                reject_bad_proof(&f).await;
            } else {
                cp.inventory_page(f.root_id, None, 2).await.unwrap();
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            }
        }
    }

    fn other_with_sidecar() -> ScanObservation {
        with_sidecar(seen("other.mkv", 'b', Some("movie")), "other.srt", '5')
    }

    async fn reject_named_retirement(f: &Fixture, retired: &str) {
        // The destination had no inventory entry. Its named sidecar
        // still had to survive, even when the hold points elsewhere.
        let entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inventory_entries i JOIN file_locations l
             ON i.storage_root_id=l.storage_root_id AND i.provider_relative_locator=l.provider_relative_locator
             WHERE l.provider_relative_locator=? AND l.retired_at IS NOT NULL",
        ).bind(retired).fetch_one(f.cp.pool_for_test()).await.unwrap();
        assert_eq!(entries, 0);
        let named = sqlx::query(
            "UPDATE scan_observations SET evidence_json=json_set(
                evidence_json,'$.sidecars[0].provider_relative_locator',?)
             WHERE provider_relative_locator='other.mkv'",
        )
        .bind(retired)
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(named.rows_affected(), 1);
        reject_bad_proof(f).await;
    }

    #[tokio::test]
    async fn inventory_projection_destination_moved_hold_cannot_retire_a_named_sidecar() {
        let f = retired_on_another_root().await;
        reject_named_retirement(&f, "a.mkv").await;
    }

    #[tokio::test]
    async fn inventory_projection_destination_renamed_hold_cannot_retire_a_named_sidecar() {
        for damaged in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            seed_rooted_location(cp, f.root_id, "a.mkv").await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let group = inventory_group("a");
            publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='renamed.mkv',epoch=1
                         WHERE provider_relative_locator='a.mkv'",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            let walk = find(&f, vec![other_with_sidecar()]).await;
            let mut input = complete_input(&f, walk, "done-rename", Some(0), 1);
            // The original path was unread, so its hold survives this
            // walk even though the renamed location was retired.
            input
                .unread
                .push(ProviderRelativeLocator::new("a.mkv".into()).unwrap());
            assert_eq!(
                cp.complete_scan_session(input)
                    .await
                    .unwrap()
                    .retired_location_count,
                1
            );
            publish_inventory(&f, &["a", "b"], vec![group]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if damaged {
                reject_named_retirement(&f, "renamed.mkv").await;
            } else {
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            }
        }
    }

    // A higher mark leaves A free to move. Its destination's full scan
    // retires it before an unchanged relist on the original root.
    async fn retired_on_another_root() -> Fixture {
        let mut f = fixture().await;
        let original = f.root_id;
        let other = create_root(&f.cp, f.node_id, "destination").await;
        let file = seed_rooted_location(&f.cp, original, "a.mkv").await;
        seed_rooted_location(&f.cp, original, "higher.mkv").await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let groups = vec![inventory_group("a")];
        publish_inventory(&f, &["a", "b"], groups.clone()).await;
        move_between_roots(&f, file, other).await;
        // Both exact watermarks belong to unrelated locations.
        seed_rooted_location(&f.cp, other, "destination-mark.mkv").await;
        f.root_id = other;
        assert_eq!(whole_scan(&f, vec![other_with_sidecar()]).await, 2);
        f.root_id = original;
        publish_inventory(&f, &["a", "b"], groups).await;
        let stored: Option<i64> = sqlx::query_scalar("SELECT withheld_location_id FROM inventory_entries WHERE provider_relative_locator='a.mkv'")
            .fetch_one(f.cp.pool_for_test()).await.unwrap();
        assert_eq!(stored, Some(i64::try_from(file).unwrap()));
        let page = f.cp.inventory_page(original, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        f
    }

    #[tokio::test]
    async fn inventory_projection_destination_full_batch_carries_a_retired_hold() {
        for destination in ["renamed", "transferred", "concurrent"] {
            for damaged in [false, true] {
                let mut f = fixture().await;
                let original = f.root_id;
                let file = seed_rooted_location(&f.cp, original, "a.mkv").await;
                seed_rooted_location(&f.cp, original, "higher.mkv").await;
                publish_inventory(&f, &["a"], vec![]).await;
                publish_inventory(&f, &["a"], vec![inventory_group("a")]).await;
                if destination == "concurrent" {
                    find(&f, vec![seen("a.mkv", 'a', None)]).await;
                }
                if destination == "renamed" {
                    sqlx::query(
                        "UPDATE file_locations SET provider_relative_locator='away.mkv',
                                  epoch=epoch+1 WHERE id=?",
                    )
                    .bind(i64::try_from(file).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
                    unread_full_walk(&f).await;
                } else {
                    let other = create_root(&f.cp, f.node_id, "destination").await;
                    move_between_roots(&f, file, other).await;
                    seed_rooted_location(&f.cp, other, "mark.mkv").await;
                    f.root_id = other;
                    full_walk_except(&f, "mark.mkv").await;
                    f.root_id = original;
                }
                // A presence-only batch preserves the existing hold even
                // when the original file retired before this walk began.
                if destination != "concurrent" {
                    find(&f, vec![seen("a.mkv", 'a', None)]).await;
                }
                if damaged {
                    let changed = sqlx::query(
                        "UPDATE file_locations SET retired_at='2001-01-01T00:00:00Z'
                         WHERE retired_by_scan_session_id IS NOT NULL AND id=(
                            SELECT withheld_location_id FROM inventory_entries
                            WHERE provider_relative_locator='a.mkv')",
                    )
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
                    assert_eq!(changed.rows_affected(), 1);
                }
                check_a_alone(&f, None, !damaged).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_destination_held_retirement_belongs_to_the_destination() {
        let f = retired_on_another_root().await;
        let id = f.cp.inventory_page(f.root_id, None, 2).await.unwrap()[0].id;
        f.cp.request_inventory_verification(id, 30).await.unwrap();
        assert_eq!(request_state(&f, id).await.1, "waiting");

        for damage in [
            // The count and mark still agree, but both files could not
            // occupy one destination immediately before retirement.
            "UPDATE file_locations SET provider_relative_locator='a.mkv' WHERE provider_relative_locator='destination-mark.mkv'",
            "UPDATE file_locations SET provider_relative_locator='away.mkv', storage_root_id=(SELECT storage_root_id FROM inventory_entries WHERE provider_relative_locator='a.mkv') WHERE provider_relative_locator='a.mkv'",
            "UPDATE file_locations SET retired_at='2001-01-01T00:00:00Z' WHERE provider_relative_locator='a.mkv'",
            "UPDATE file_locations SET provider_relative_locator='other.mkv' WHERE provider_relative_locator='a.mkv'",
            "UPDATE scan_sessions SET retired_location_count=0 WHERE scope='full'",
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE scope='full'",
        ] {
            let f = retired_on_another_root().await;
            let changed = sqlx::query(damage)
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_destination_moved_retiree_needs_room_at_the_destination() {
        for overlap in [false, true] {
            let f = retired_on_another_root().await;
            let cp = &f.cp;
            let destination: i64 = sqlx::query_scalar(
                "SELECT storage_root_id FROM file_locations WHERE provider_relative_locator='a.mkv'",
            ).fetch_one(cp.pool_for_test()).await.unwrap();
            let root = StorageRootId(u64::try_from(destination).unwrap());
            let successor = seed_rooted_location(cp, root, "a.mkv").await;
            if overlap {
                // The successor never moved. If the retiring walk's start
                // already saw it, both files occupied the unlisted address.
                let changed = sqlx::query(
                    "UPDATE scan_sessions SET location_high_watermark_id=?
                     WHERE storage_root_id=? AND scope='full'",
                )
                .bind(i64::try_from(successor).unwrap())
                .bind(destination)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
                assert_eq!(changed.rows_affected(), 1);
            }
            check_a_alone(&f, None, !overlap).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_destination_moved_successor_cannot_hide_a_stationary_retiree() {
        for history in ["arrival", "overlap", "invalid"] {
            let mut f = retired_on_another_root().await;
            let original = f.root_id;
            let (destination, first): (i64, i64) = sqlx::query_as(
                "SELECT storage_root_id,retired_by_scan_session_id FROM file_locations
                 WHERE provider_relative_locator='a.mkv'",
            )
            .fetch_one(f.cp.pool_for_test())
            .await
            .unwrap();
            f.root_id = StorageRootId(u64::try_from(destination).unwrap());
            let moved = seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
            sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
                .bind(i64::try_from(moved).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            full_walk_except(&f, "other.mkv").await;
            seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
            let mark = seed_rooted_location(&f.cp, f.root_id, "highest.mkv").await;
            full_walk_except(&f, "highest.mkv").await;
            f.root_id = original;
            if history == "overlap" {
                // The first two occupants can move, the third cannot.
                sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE id=?")
                    .bind(i64::try_from(mark).unwrap())
                    .bind(first)
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
            } else if history == "invalid" {
                sqlx::query("UPDATE file_locations SET epoch=0 WHERE id=?")
                    .bind(i64::try_from(moved).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            check_a_alone(&f, None, history == "arrival").await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_destination_held_retirement_remembers_an_earlier_allocation() {
        for retired in [false, true] {
            for moved in [false, true] {
                let mut f = fixture().await;
                let original = f.root_id;
                let other = create_root(&f.cp, f.node_id, "destination").await;
                let held = seed_rooted_location(&f.cp, original, "a.mkv").await;
                seed_rooted_location(&f.cp, original, "higher.mkv").await;
                publish_inventory(&f, &["a", "b"], vec![]).await;
                publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
                let b = f.cp.inventory_page(original, None, 2).await.unwrap()[1].id;
                move_between_roots(&f, held, other).await;
                f.root_id = other;
                let successor = seed_rooted_location(&f.cp, other, "elsewhere.mkv").await;
                let high = seed_rooted_location(&f.cp, other, "undated.mkv").await;
                // This interrupted start still proves the successor was allocated.
                scan(&f, vec![seen("other.mkv", 'b', None)]).await;
                sqlx::query(
                    "UPDATE file_locations SET retired_at=observed_at,epoch=epoch+1 WHERE id=?",
                )
                .bind(i64::try_from(high).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
                let end = full_walk_except(&f, "elsewhere.mkv").await;
                // The successor can be on another root at the lower start in
                // the viable history. Its later move consumes one epoch.
                sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE id=?")
                    .bind(i64::try_from(held).unwrap())
                    .bind(i64::try_from(end.0).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='a.mkv',epoch=? WHERE id=?",
                )
                .bind(i64::from(moved)).bind(i64::try_from(successor).unwrap())
                .execute(f.cp.pool_for_test()).await.unwrap();
                if retired {
                    full_walk_except(&f, "other.mkv").await;
                }
                f.root_id = original;
                select_entry(&f, b).await;
                check_a_alone(&f, None, moved).await;
            }
        }
    }

    async fn move_between_roots(f: &Fixture, file: u64, root: StorageRootId) {
        sqlx::query("UPDATE file_locations SET storage_root_id=?,epoch=epoch+1 WHERE id=?")
            .bind(i64::try_from(root.0).unwrap())
            .bind(i64::try_from(file).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
    }

    async fn reject_incomplete_address(held: bool, damage: &'static str) {
        let f = fixture().await;
        let cp = &f.cp;
        let old = running_session(&f, 30).await.id;
        cp.complete_scan_session(complete_input(&f, old, "before-inventory", None, 0))
            .await
            .unwrap();
        // A higher location supplies every inventory and verification
        // watermark. Only the lookup itself can check A's address.
        let file = seed_rooted_location(cp, f.root_id, "a.mkv").await;
        seed_rooted_location(cp, f.root_id, "higher.mkv").await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        if held {
            publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
            // The new group held A before it moved. The original
            // path no longer has a live row to supply the same check.
            let away = create_root(cp, f.node_id, "away").await;
            move_between_roots(&f, file, away).await;
        }
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        let affected = with_check_constraints_disabled(cp.pool_for_test(), move |conn| {
            Box::pin(async move {
                sqlx::query(damage)
                    .bind(i64::try_from(file).unwrap())
                    .execute(conn)
                    .await
            })
        })
        .await
        .unwrap();
        assert_eq!(affected.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_validates_moved_held_addresses_below_the_watermark() {
        for damage in [
            "UPDATE file_locations SET legacy_kind='historical' WHERE id=?",
            "UPDATE file_locations SET legacy_locator='legacy' WHERE id=?",
        ] {
            reject_incomplete_address(true, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_validates_unheld_live_addresses_below_the_watermark() {
        // Equal size legitimately leaves A unheld. A malformed live row
        // must still be diagnosed before considering that exception.
        for damage in [
            "UPDATE file_locations SET legacy_kind='historical' WHERE id=?",
            "UPDATE file_locations SET legacy_locator='legacy',epoch=1 WHERE id=?",
            "UPDATE file_locations SET retired_by_scan_session_id=(
                SELECT min(id) FROM scan_sessions WHERE scope='full') WHERE id=?",
        ] {
            reject_incomplete_address(false, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_exact_start_dates_return_before_undated_retirement() {
        for (returns, moves) in [(false, 0), (true, 2), (true, 1), (true, 0)] {
            let f = fixture().await;
            let cp = &f.cp;
            let away = create_root(cp, f.node_id, "away").await;
            publish_inventory(&f, &["a", "b", "c"], vec![]).await;
            let (walk, lease) = start_reinventory(&f).await;
            let file = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            finish_inventory(
                &f,
                walk,
                lease,
                &["a", "b", "c"],
                vec![inventory_group("a")],
            )
            .await;
            let page = cp.inventory_page(f.root_id, None, 3).await.unwrap();
            if returns {
                move_between_roots(&f, file, away).await;
            }
            let (id, lease) = select_entry(&f, page[1].id).await;
            cp.fail_scan_session(fail_input(&f, id, "before-retirement"))
                .await
                .unwrap();
            cp.release_lease(lease.id, json!({}), cp.clock().now())
                .await
                .unwrap();
            if returns {
                move_between_roots(&f, file, f.root_id).await;
                select_entry(&f, page[2].id).await;
            }
            sqlx::query("UPDATE file_locations SET retired_at=observed_at,epoch=? WHERE id=?")
                .bind(moves + 1)
                .bind(i64::try_from(file).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            if !returns {
                // B witnessed the file. It may have retired before C's empty start.
                select_entry(&f, page[2].id).await;
            }
            // In the reverse order C's exact mark proves A returned
            // after B's empty start. Retirement costs its own increment.
            check_a_alone(&f, None, !returns || moves == 2).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_departure_closes_only_new_local_lookups() {
        for changed in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            let other = create_root(cp, f.node_id, "away").await;
            let file = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            seed_rooted_location(cp, f.root_id, "higher.mkv").await;
            let group = inventory_group("a");
            publish_inventory(&f, &["a", "b"], vec![]).await;
            if !changed {
                publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
            }
            move_between_roots(&f, file, other).await;
            sqlx::query(
                "UPDATE file_locations SET retired_at=observed_at,epoch=1
                         WHERE provider_relative_locator='higher.mkv'",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            publish_inventory(&f, &["a", "b"], vec![group]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if changed {
                let update = sqlx::query(
                    "UPDATE inventory_entries SET withheld_location_id=?
                    WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NULL",
                )
                .bind(i64::try_from(file).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
                assert_eq!(update.rows_affected(), 1);

                // A had already left by the empty start. Its sole move
                // cannot also pay for a visit during the group change.
                reject_bad_proof(&f).await;
            } else {
                // An unchanged relist may keep the earlier hold.
                cp.inventory_page(f.root_id, None, 2).await.unwrap();
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            }
        }
    }

    async fn retire_without_scan(f: &Fixture, file: u64) {
        let changed = sqlx::query(
            "UPDATE file_locations SET retired_at=observed_at,epoch=epoch+1 WHERE id=?",
        )
        .bind(i64::try_from(file).unwrap())
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    }

    enum AfterAcquisition {
        Stays,
        Retires,
        Leaves,
    }

    async fn reject_simultaneous_occupants(direct: bool, held_end: AfterAcquisition) {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let held = seed_rooted_location(cp, f.root_id, "a.mkv").await;
        let mark = seed_rooted_location(cp, f.root_id, "other.mkv").await;
        if direct {
            scan(&f, vec![seen("a.mkv", 'a', None)]).await;
            retire_without_scan(&f, mark).await;
        }
        publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
        if !direct {
            retire_without_scan(&f, mark).await;
        }
        match held_end {
            AfterAcquisition::Stays => (),
            AfterAcquisition::Retires => retire_without_scan(&f, held).await,
            AfterAcquisition::Leaves => {
                let away = create_root(cp, f.node_id, "away").await;
                move_between_roots(&f, held, away).await;
            }
        }
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        // The higher mark proved both files existed. Neither could
        // change paths before the group acquired the lower ID.
        let changed =
            sqlx::query("UPDATE file_locations SET provider_relative_locator='a.mkv' WHERE id=?")
                .bind(i64::try_from(mark).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_checks_occupancy_at_the_group_start() {
        reject_simultaneous_occupants(false, AfterAcquisition::Stays).await;
    }

    #[tokio::test]
    async fn inventory_projection_checks_occupancy_at_the_direct_start() {
        reject_simultaneous_occupants(true, AfterAcquisition::Stays).await;
    }

    #[tokio::test]
    async fn inventory_projection_checks_occupancy_before_an_undated_end() {
        reject_simultaneous_occupants(false, AfterAcquisition::Retires).await;
    }

    #[tokio::test]
    async fn inventory_projection_checks_occupancy_before_a_single_departure() {
        reject_simultaneous_occupants(false, AfterAcquisition::Leaves).await;
    }

    #[tokio::test]
    async fn inventory_projection_later_start_preserves_an_earlier_acquisition() {
        let f = fixture().await;
        let cp = &f.cp;
        let held = seed_rooted_location(cp, f.root_id, "a.mkv").await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let group = inventory_group("a");
        publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
        retire_without_scan(&f, held).await;
        let next = seed_rooted_location(cp, f.root_id, "a.mkv").await;
        // The higher ID only rules out a fresh acquisition of the older
        // file. The unchanged group still holds it from the previous walk.
        publish_inventory(&f, &["a", "b"], vec![group]).await;
        retire_without_scan(&f, next).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        check_a_alone(&f, None, true).await;
    }

    #[tokio::test]
    async fn inventory_projection_start_occupant_can_leave_before_lookup() {
        for rename in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            if rename {
                seed_rooted_location(cp, f.root_id, "c.mkv").await;
            }
            let original = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            let (walk, lease) = start_reinventory(&f).await;
            retire_without_scan(&f, original).await;
            // Either a spare rename or a new allocation can supply
            // the lookup after the exact start witnessed the original.
            if rename {
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='a.mkv',epoch=epoch+1
                     WHERE provider_relative_locator='c.mkv'",
                )
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            } else {
                seed_rooted_location(cp, f.root_id, "a.mkv").await;
            }
            finish_inventory(&f, walk, lease, &["a", "b"], vec![inventory_group("a")]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            check_a_alone(&f, None, true).await;
        }
    }

    async fn before_required_arrival(path: &str) -> (Fixture, u64, StorageRootId) {
        let f = fixture().await;
        let cp = &f.cp;
        let other = create_root(cp, f.node_id, "away").await;
        let file = seed_rooted_location(cp, other, path).await;
        seed_rooted_location(cp, f.root_id, "higher.mkv").await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        sqlx::query(
            "UPDATE file_locations SET retired_at=observed_at,epoch=1
                     WHERE provider_relative_locator='higher.mkv'",
        )
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        // The file already existed and the next start excludes it.
        publish_inventory(&f, &["a", "b"], vec![]).await;
        (f, file, other)
    }

    async fn reject_wrong_arrival_hold(other_hold: bool) {
        let (f, file, away) = before_required_arrival("a.mkv").await;
        let cp = &f.cp;
        move_between_roots(&f, file, f.root_id).await;
        // The exact start dates the only move before the group lookup.
        publish_inventory(&f, &["a", "b"], vec![inventory_group("a")]).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        let other = if other_hold {
            // The newer ID could have arrived during the lookup and
            // left before B started, except that A was already taken.
            let id = seed_rooted_location(cp, away, "c.mkv").await;
            let id = i64::try_from(id).unwrap();
            sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
                .bind(id)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            Some(id)
        } else {
            None
        };
        let update = sqlx::query(
            "UPDATE inventory_entries SET withheld_location_id=?
             WHERE provider_relative_locator='a.mkv' AND withheld_location_id=?",
        )
        .bind(other)
        .bind(i64::try_from(file).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(update.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_required_arrival_disallows_an_empty_hold() {
        reject_wrong_arrival_hold(false).await;
    }

    #[tokio::test]
    async fn inventory_projection_required_arrival_disallows_a_different_hold() {
        reject_wrong_arrival_hold(true).await;
    }

    #[tokio::test]
    async fn inventory_projection_required_arrival_allows_a_spare_rename_or_earlier_lookup() {
        for rename in [true, false] {
            let (f, file, _) =
                before_required_arrival(if rename { "c.mkv" } else { "a.mkv" }).await;
            let cp = &f.cp;
            let group = inventory_group("a");
            if !rename {
                // This empty lookup can survive an unchanged relist.
                publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
            }
            move_between_roots(&f, file, f.root_id).await;
            publish_inventory(&f, &["a", "b"], vec![group]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if rename {
                // Both exact starts saw C. The extra move brings it to A.
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='a.mkv',epoch=epoch+1 WHERE id=?",
                ).bind(i64::try_from(file).unwrap()).execute(cp.pool_for_test()).await.unwrap();
            }
            check_a_alone(&f, None, true).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_arrival_during_the_walk_can_precede_departure() {
        for (prior_allocation, returns, damage) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, true, true),
        ] {
            let f = fixture().await;
            let cp = &f.cp;
            let other = create_root(cp, f.node_id, "away").await;
            let prior = if prior_allocation {
                let file = seed_rooted_location(cp, other, "a.mkv").await;
                seed_rooted_location(cp, f.root_id, "higher.mkv").await;
                Some(file)
            } else {
                None
            };
            publish_inventory(&f, &["a", "b"], vec![]).await;
            sqlx::query(
                "UPDATE file_locations SET retired_at=observed_at,epoch=1
                         WHERE provider_relative_locator='higher.mkv'",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            // Each relist starts empty. A can be allocated during the
            // walk, or can visit here and return in two moves.
            let (walk, lease) = start_reinventory(&f).await;
            let file = if let Some(file) = prior {
                move_between_roots(&f, file, f.root_id).await;
                file
            } else {
                seed_rooted_location(cp, f.root_id, "a.mkv").await
            };
            finish_inventory(&f, walk, lease, &["a", "b"], vec![inventory_group("a")]).await;
            move_between_roots(&f, file, other).await;
            let stored: i64 = sqlx::query_scalar("SELECT withheld_location_id FROM inventory_entries WHERE provider_relative_locator='a.mkv'")
                .fetch_one(cp.pool_for_test()).await.unwrap();
            assert_eq!(stored, i64::try_from(file).unwrap());
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if returns {
                move_between_roots(&f, file, f.root_id).await;
            }
            if damage {
                // A had to enter for the changed group, leave by B's
                // empty start, and return. Only a first allocation
                // during the lookup can save the inbound move.
                cp.inventory_page(f.root_id, None, 2).await.unwrap();
                let changed =
                    sqlx::query("UPDATE file_locations SET epoch=2 WHERE id=? AND epoch=3")
                        .bind(i64::try_from(file).unwrap())
                        .execute(cp.pool_for_test())
                        .await
                        .unwrap();
                assert_eq!(changed.rows_affected(), 1);
                reject_bad_proof(&f).await;
            } else {
                check_a_alone(&f, None, true).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_lower_start_dates_an_unattributed_retirement() {
        for changed in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            let file = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let group = inventory_group("a");
            publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
            // The root had A at the first start and is now empty. Its
            // only epoch change was retirement, so A could not have moved.
            sqlx::query("UPDATE file_locations SET retired_at=observed_at, epoch=1 WHERE id=?")
                .bind(i64::try_from(file).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let groups = if changed { vec![] } else { vec![group] };
            publish_inventory(&f, &["a", "b"], groups).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if changed {
                // The changed group repeated the lookup after retirement.
                let damage = sqlx::query(
                    "UPDATE inventory_entries SET withheld_location_id=?
                     WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NULL",
                )
                .bind(i64::try_from(file).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
                assert_eq!(damage.rows_affected(), 1);
                reject_bad_proof(&f).await;
            } else {
                // An unchanged relist can retain the earlier acquisition.
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            }
        }
    }

    #[tokio::test]
    async fn inventory_gap_changed_group_requires_the_surviving_primary() {
        for selected in [true, false] {
            let f = fixture().await;
            let mut group = if selected {
                publish_inventory(&f, &["a"], vec![keyed_group()]).await;
                verify_keyed_group(&f).await;
                keyed_group()
            } else {
                seed_rooted_location(&f.cp, f.root_id, "a.mkv").await;
                publish_inventory(&f, &["a"], vec![]).await;
                inventory_group("a")
            };
            group.sidecars[0].provider_object_identity = "new-sidecar".to_owned();
            publish_inventory(&f, &["a"], vec![group.clone()]).await;
            // The third listing inherits the second completion's lookup.
            publish_inventory(&f, &["a", "b"], vec![group]).await;
            let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(entries[0].verified_at.is_none());
            select_entry(&f, entries[1].id).await;
            let changed = sqlx::query(
                "UPDATE inventory_entries SET withheld_location_id=NULL
                 WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NOT NULL",
            )
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_legacy_successor_size_controls_the_first_hold() {
        for size in [1, 2] {
            let f = fixture().await;
            let cp = &f.cp;
            let source = running_session(&f, 30).await.id;
            accept_legacy_batch(
                &f,
                batch_of(
                    &f,
                    source,
                    0,
                    "legacy",
                    vec![seen("a.mkv", 'a', Some("film"))],
                ),
            )
            .await;
            cp.complete_scan_session(complete_input(&f, source, "legacy-done", Some(0), 1))
                .await
                .unwrap();
            let gap = request(&f).await.id;
            cp.start_scan_session(start_input(&f, gap, "replacement-start"))
                .await
                .unwrap();
            cp.complete_scan_session(complete_input(&f, gap, "retired", None, 0))
                .await
                .unwrap();
            let replacement = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            sqlx::query(
                "UPDATE file_versions SET size_bytes=? WHERE id=(
                SELECT file_version_id FROM file_locations WHERE id=?)",
            )
            .bind(size)
            .bind(i64::try_from(replacement).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            // At the first listing the old file is gone. Only a matching
            // successor may remain unheld under the legacy upgrade rule.
            let changed = sqlx::query(
                "UPDATE inventory_entries SET withheld_location_id=NULL
                WHERE provider_relative_locator='a.mkv' AND withheld_location_id IS NOT NULL",
            )
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), u64::from(size != 1));
            check_a_alone(&f, None, size == 1).await;
        }
    }

    async fn earlier_verification() -> (Fixture, ScanSessionId) {
        let f = fixture().await;
        sqlx::query("UPDATE library_roots SET root_epoch=2 WHERE id=?")
            .bind(i64::try_from(f.root_id.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        publish_inventory(&f, &["a", "b"], vec![]).await;
        // A pre-pin verification of B did not observe A. Only the shared
        // start history can show that it yielded the root to the relist.
        let gap = running_session(&f, 30).await.id;
        f.cp.fail_scan_session(fail_input(&f, gap, "interrupted"))
            .await
            .unwrap();
        sqlx::query("UPDATE scan_sessions SET scope='verify',target_locator='b.mkv' WHERE id=?")
            .bind(i64::try_from(gap.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        publish_inventory(&f, &["a", "b"], vec![]).await;
        f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        (f, gap)
    }

    #[tokio::test]
    async fn inventory_projection_earlier_verification_must_end_even_at_expiry() {
        for deadline in ["1970-01-01T00:00:00Z", "1970-01-01T00:00:30Z"] {
            let (f, gap) = earlier_verification().await;
            assert_eq!(f.cp.clock().now(), T0);
            set_deadline(&f, gap, deadline).await;
            sqlx::query("UPDATE scan_sessions SET status='running',terminal_at=NULL,terminal_reason=NULL WHERE id=?")
              .bind(i64::try_from(gap.0).unwrap()).execute(f.cp.pool_for_test()).await.unwrap();
            reject_bad_proof(&f).await;
            assert!(f.cp.scan_session(gap).await.unwrap().terminal_at.is_none());
        }
    }

    #[tokio::test]
    async fn inventory_projection_earlier_verification_dates_even_a_cancelled_request() {
        for epoch in [1, 2] {
            let (f, gap) = earlier_verification().await;
            let cp = &f.cp;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            sqlx::query(
                "UPDATE scan_sessions SET status='cancelled',root_epoch=?,started_at=NULL,
                owner_incarnation_id=NULL,location_high_watermark_id=NULL WHERE id=?",
            )
            .bind(epoch)
            .bind(i64::try_from(gap.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            if epoch == 1 {
                reject_bad_proof(&f).await;
            } else {
                cp.inventory_page(f.root_id, None, 2).await.unwrap();
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_preceding_group_needs_its_own_accepted_primary() {
        for change in [
            "UPDATE scan_observations SET ordinal=7 WHERE scan_session_id=?",
            "UPDATE scan_observations SET modified_at='bad-time' WHERE scan_session_id=?",
            "UPDATE inventory_groups SET sidecars_json='[{}]' WHERE session_id=?",
            "",
        ] {
            let f = fixture().await;
            let cp = &f.cp;
            let baseline = publish_inventory(&f, &["a"], vec![]).await;
            whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, entries[1].id).await;
            if change.is_empty() {
                cp.inventory_page(f.root_id, None, 1).await.unwrap();
                cp.request_inventory_verification(entries[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, entries[0].id).await.1, "waiting");
            } else {
                let changed = sqlx::query(change)
                    .bind(i64::try_from(baseline.0).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
                assert_eq!(changed.rows_affected(), 1);
                reject_bad_proof(&f).await;
                assert!(matches!(
                    cp.inventory_page(f.root_id, None, 1).await,
                    Err(voom_core::VoomError::Database { .. })
                ));
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_cancelled_full_walk_cannot_accept_progress_before_start() {
        for progress in [true, false] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![]).await;
            let gap = if progress {
                find(&f, vec![seen("b.mkv", 'b', None)]).await
            } else {
                request(&f).await.id
            };
            cp.cancel_scan_session(gap, ScanTerminalReason::new("stop").unwrap())
                .await
                .unwrap();
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if progress {
                // Isolate A. Reading B as well would check its own full publisher.
                sqlx::query(
                    "UPDATE scan_sessions SET started_at=NULL,owner_incarnation_id=NULL,
                  location_high_watermark_id=NULL WHERE id=?",
                )
                .bind(i64::try_from(gap.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
                reject_bad_proof(&f).await;
                assert!(matches!(
                    cp.inventory_page(f.root_id, None, 1).await,
                    Err(voom_core::VoomError::Database { .. })
                ));
            } else {
                cp.inventory_page(f.root_id, None, 1).await.unwrap();
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
            }
        }
    }

    async fn check_a_alone(f: &Fixture, after: Option<voom_core::InventoryEntryId>, valid: bool) {
        let cp = &f.cp;
        let page = cp.inventory_page(f.root_id, after, 1).await;
        if valid {
            let page = page.unwrap();
            assert_eq!(page[0].provider_relative_locator.as_str(), "a.mkv");
            let id = page[0].id;
            cp.request_inventory_verification(id, 30).await.unwrap();
            assert_eq!(request_state(f, id).await.1, "waiting");
        } else {
            reject_bad_proof(f).await;
            assert!(matches!(page, Err(voom_core::VoomError::Database { .. })));
        }
    }

    #[tokio::test]
    async fn inventory_projection_omission_cannot_conceal_a_lost_verification_target() {
        for lost in [true, false] {
            let f = fixture().await;
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            let selected = verify_keyed_group(&f).await;
            publish_inventory(&f, &["b"], vec![]).await;
            publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
            let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(entries[0].verified_at.is_none());
            select_entry(&f, entries[1].id).await;
            if lost {
                let removed = sqlx::query("DELETE FROM scan_observations WHERE scan_session_id=?")
                    .bind(i64::try_from(selected.0).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
                assert_eq!(removed.rows_affected(), 1);
            }
            check_a_alone(&f, None, !lost).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_omission_requires_inventory_publication() {
        for marked in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![]).await;
            let gap = publish_inventory(&f, &["b"], vec![]).await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, entries[1].id).await;
            if !marked {
                unmark_batch(&f, gap, 0).await;
            }
            check_a_alone(&f, None, marked).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_full_omission_checks_indexing_even_when_interrupted() {
        for interrupted in [false, true] {
            for marked in [true, false] {
                let f = fixture().await;
                let cp = &f.cp;
                publish_inventory(&f, &["a"], vec![]).await;
                let gap = find(&f, vec![seen("b.mkv", 'b', None)]).await;
                if interrupted {
                    cp.fail_scan_session(fail_input(&f, gap, "interrupted"))
                        .await
                        .unwrap();
                } else {
                    cp.complete_scan_session(complete_input(&f, gap, "full", Some(0), 1))
                        .await
                        .unwrap();
                }
                publish_inventory(&f, &["a", "b"], vec![]).await;
                let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
                select_entry(&f, entries[1].id).await;
                // A's first inventory already dates this full walk. B would
                // reject the old format independently as its direct source.
                if !marked {
                    unmark_batch(&f, gap, 0).await;
                }
                check_a_alone(&f, None, marked).await;
            }
        }
    }

    async fn unmark_batch(f: &Fixture, id: ScanSessionId, sequence: i64) {
        drop_trigger(&f.cp, "scan_observation_batches_no_update").await;
        let changed = sqlx::query(
            "UPDATE scan_observation_batches SET published_at_acceptance=0
             WHERE scan_session_id=? AND sequence=?",
        )
        .bind(i64::try_from(id.0).unwrap())
        .bind(sequence)
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    }

    #[tokio::test]
    async fn inventory_projection_full_omission_dates_the_last_unmarked_batch() {
        for legacy_prefix_only in [true, false] {
            let f = fixture().await;
            let cp = &f.cp;
            let first = running_session(&f, 30).await.id;
            let batch = |walk, seq, name: &str| {
                batch_of(
                    &f,
                    walk,
                    seq,
                    name,
                    vec![seen(&format!("{name}.mkv"), 'a', None)],
                )
            };
            accept_legacy_batch(&f, batch(first, 0, "a")).await;
            cp.complete_scan_session(complete_input(&f, first, "old", Some(0), 1))
                .await
                .unwrap();
            let gap = request(&f).await.id;
            cp.start_scan_session(start_input(&f, gap, "gap"))
                .await
                .unwrap();
            accept_legacy_batch(&f, batch(gap, 0, "b")).await;
            cp.accept_scan_observation_batch(batch(gap, 1, "c"))
                .await
                .unwrap();
            cp.accept_scan_observation_batch(batch(gap, 2, "d"))
                .await
                .unwrap();
            cp.complete_scan_session(complete_input(&f, gap, "full", Some(2), 3))
                .await
                .unwrap();
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let entries = cp.inventory_page(f.root_id, None, 4).await.unwrap();
            // C dates the second batch. B can be legacy, D cannot. Skip
            // both indexed siblings so A sees this walk only as an omission.
            let after = Some(entries[1].id);
            select_entry(&f, entries[3].id).await;
            if !legacy_prefix_only {
                unmark_batch(&f, gap, 2).await;
            }
            check_a_alone(&f, after, legacy_prefix_only).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_full_omission_request_dates_the_whole_walk() {
        for marked in [true, false] {
            let f = fixture().await;
            let cp = &f.cp;
            let first = running_session(&f, 30).await.id;
            accept_legacy_batch(
                &f,
                batch_of(&f, first, 0, "a", vec![seen("a.mkv", 'a', None)]),
            )
            .await;
            cp.complete_scan_session(complete_input(&f, first, "old", Some(0), 1))
                .await
                .unwrap();

            // Isolate the 0067 link without the earlier scoped walk that
            // usually queues a full request and would date the index itself.
            let ScanRunOutcome::Requested(run) = cp.request_scan_run(f.root_id, 30).await.unwrap()
            else {
                unreachable!()
            };
            let gap = run.scan_session_id;
            let mut tx = voom_store::test_support::begin_test_immediate_tx(cp.pool_for_test())
                .await
                .unwrap();
            let (walk, _) = cp
                .scan_session_repo()
                .enqueue_in_tx(
                    &mut tx,
                    &voom_store::repo::scan::sessions::NewScanRequest {
                        root: f.root_id,
                        scope: voom_core::ScanScope::Full,
                        entry: None,
                        revision: None,
                        walk: None,
                        idle: 30,
                    },
                )
                .await
                .unwrap();
            SqliteScanSessionRepo::link_request_in_tx(&mut tx, &walk, gap, run.ticket_id)
                .await
                .unwrap();
            SqliteScanSessionRepo::set_request_status_in_tx(
                &mut tx,
                walk.request_id,
                voom_core::ScanRequestStatus::Admitted,
                None,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            let lease = acquire_scan_lease(&f, run.ticket_id, Duration::seconds(5)).await;
            cp.start_scan_session(start_input(&f, gap, "gap"))
                .await
                .unwrap();
            cp.accept_scan_observation_batch(batch_of(
                &f,
                gap,
                0,
                "b",
                vec![seen("b.mkv", 'b', None)],
            ))
            .await
            .unwrap();
            cp.complete_scan_session(complete_input(&f, gap, "full", Some(0), 1))
                .await
                .unwrap();
            cp.release_lease(lease.id, json!({}), T0).await.unwrap();
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let b = cp.inventory_page(f.root_id, None, 2).await.unwrap()[0].id;
            select_entry(&f, b).await;
            if !marked {
                unmark_batch(&f, gap, 0).await;
            }
            check_a_alone(&f, Some(b), marked).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_checks_other_verifications_even_with_one_row() {
        for change in [
            "UPDATE scan_observations SET provider_relative_locator='other.mkv' WHERE scan_session_id=?",
            "UPDATE scan_observations SET modified_at='bad-time' WHERE scan_session_id=?",
            "UPDATE scan_observations SET evidence_json=NULL WHERE scan_session_id=?",
            "UPDATE scan_observation_batches SET published_at_acceptance=0 WHERE scan_session_id=?",
            "",
        ] {
            let f = fixture().await;
            let cp = &f.cp;
            let mut group = inventory_group("b");
            group.primary.provider_object_identity =
                keyed("b.mkv", 'a', None).provider_object_identity;
            publish_inventory(&f, &["a", "b"], vec![group.clone()]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            let (selected, lease) = select_entry(&f, page[1].id).await;
            finish_keyed_verification(&f, selected, lease, "b").await;
            publish_inventory(&f, &["a", "b"], vec![group]).await;
            select_entry(&f, page[1].id).await;
            if !change.is_empty() {
                sqlx::query("DROP TRIGGER scan_observation_batches_no_update")
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
                let changed = sqlx::query(change)
                    .bind(i64::try_from(selected.0).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
                assert_eq!(changed.rows_affected(), 1);
            }
            check_a_alone(&f, None, change.is_empty()).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_missing_pair_must_agree_with_accepted_coverage() {
        for direct in [false, true] {
            for omitted in [true, false] {
                let f = fixture().await;
                let cp = &f.cp;
                publish_inventory(&f, &["a", "b"], vec![]).await;
                let names = if omitted { ["b"] } else { ["a"] };
                let middle = publish_inventory(&f, &names, vec![]).await;
                if direct {
                    // The comparison baseline can precede the direct source.
                    whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
                }
                publish_inventory(&f, &["a", "b"], vec![]).await;
                let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
                select_entry(&f, page[1].id).await;
                if omitted {
                    cp.request_inventory_verification(page[0].id, 30)
                        .await
                        .unwrap();
                    assert_eq!(request_state(&f, page[0].id).await.1, "waiting");
                } else {
                    // No group or sighting survives but the batch still counts A.
                    for sql in [
                        "DELETE FROM inventory_groups WHERE session_id=?",
                        "DELETE FROM scan_observations WHERE scan_session_id=?",
                    ] {
                        let removed = sqlx::query(sql)
                            .bind(i64::try_from(middle.0).unwrap())
                            .execute(cp.pool_for_test())
                            .await
                            .unwrap();
                        assert_eq!(removed.rows_affected(), 1);
                    }
                    reject_bad_proof(&f).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_keeps_other_paths_in_start_order() {
        for retired in [true, false] {
            let f = fixture().await;
            let cp = &f.cp;
            let lower = seed_rooted_location(cp, f.root_id, "a.mkv").await;
            let higher = seed_rooted_location(cp, f.root_id, "other.mkv").await;
            assert!(lower < higher);
            publish_inventory(&f, &["a", "b"], vec![]).await;
            if retired {
                // Only a retirement can release this unrelated upper location.
                sqlx::query(
                    "UPDATE file_locations SET retired_at=observed_at, epoch=epoch+1 WHERE id=?",
                )
                .bind(i64::try_from(higher).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            }
            let middle = publish_inventory(&f, &["a", "b"], vec![]).await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            select_entry(&f, page[1].id).await;
            if retired {
                cp.request_inventory_verification(page[0].id, 30)
                    .await
                    .unwrap();
                let (_, state, _) = request_state(&f, page[0].id).await;
                assert_eq!(state, "waiting");
            } else {
                // The lower mark still covers A. It cannot cover the
                // unrelated live file witnessed at the preceding start.
                sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE id=?")
                    .bind(i64::try_from(lower).unwrap())
                    .bind(i64::try_from(middle.0).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
                reject_bad_proof(&f).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_checks_interrupted_group_without_publishing_it() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        let (walk, lease) = start_reinventory(&f).await;
        f.cp.accept_scan_observation_batch(batch_of(
            &f,
            walk,
            0,
            "stage",
            vec![keyed("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        f.cp.stage_inventory_groups(start_input(&f, walk, "staged"), vec![keyed_group()])
            .await
            .unwrap();
        f.cp.fail_scan_session(fail_input(&f, walk, "interrupted"))
            .await
            .unwrap();
        f.cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(entries[0].verified_at.is_some());
        select_entry(&f, entries[1].id).await;
        sqlx::query("UPDATE inventory_groups SET sidecars_json='[]' WHERE session_id=?")
            .bind(i64::try_from(walk.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
        // Losing both rows hides the malformed group but cannot erase
        // acceptance of the primary before the inventory failed.
        for sql in [
            "DELETE FROM inventory_groups WHERE session_id=?",
            "DELETE FROM scan_observations WHERE scan_session_id=?",
        ] {
            let removed = sqlx::query(sql)
                .bind(i64::try_from(walk.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(removed.rows_affected(), 1);
        }
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_interrupted_full_cannot_lose_accepted_discovery() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![]).await;
        let walk = find(&f, vec![seen("a.mkv", 'a', None)]).await;
        f.cp.fail_scan_session(fail_input(&f, walk, "interrupted"))
            .await
            .unwrap();
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, entries[1].id).await;
        let removed = sqlx::query("DELETE FROM scan_observations WHERE scan_session_id=?")
            .bind(i64::try_from(walk.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(removed.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_interrupted_walk_does_not_make_unseen_paths_missing() {
        for full in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            verify_keyed_group(&f).await;
            let other = vec![seen("b.mkv", 'b', None)];
            let (walk, lease) = if full {
                (find(&f, other).await, None)
            } else {
                let (walk, lease) = start_reinventory(&f).await;
                cp.accept_scan_observation_batch(batch_of(&f, walk, 0, "other", other))
                    .await
                    .unwrap();
                (walk, Some(lease))
            };
            cp.fail_scan_session(fail_input(&f, walk, "interrupted"))
                .await
                .unwrap();
            if let Some(lease) = lease {
                cp.release_lease(lease.id, json!({}), T0).await.unwrap();
            }
            publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
            let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(entries[0].verified_at.is_some());
            select_entry(&f, entries[1].id).await;
            cp.request_inventory_verification(entries[0].id, 30)
                .await
                .unwrap();
            assert_eq!(request_state(&f, entries[0].id).await.1, "waiting");
        }
    }

    #[tokio::test]
    async fn inventory_projection_cannot_be_restored_across_an_omission() {
        let f = fixture().await;
        let cp = &f.cp;
        whole_scan(&f, vec![seen("a.mkv", 'a', Some("movie"))]).await;
        publish_inventory(&f, &["b"], vec![]).await;
        let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(entries[0].missing && !entries[1].missing);
        let report = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!(
            (
                report.total,
                report.verified,
                report.missing,
                report.pending,
                report.pending_bytes
            ),
            (2, 0, 1, 1, 3)
        );
        assert_eq!(
            cp.inventory_listing(f.root_id, None, 1, None, Some("missing"))
                .await
                .unwrap()[0]
                .entry
                .id,
            entries[0].id
        );
        publish_inventory(&f, &["a"], vec![]).await;
        assert!(
            cp.inventory_page(f.root_id, None, 2)
                .await
                .unwrap()
                .iter()
                .all(|entry| entry.verified_at.is_none())
        );
        sqlx::query("UPDATE inventory_entries SET verified_at=(SELECT accepted_at FROM scan_observation_batches WHERE scan_session_id=1),
            verified_session_id=1,withheld_location_id=NULL WHERE provider_relative_locator='a.mkv'").execute(cp.pool_for_test()).await.unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_requires_the_latest_sighting_on_the_root() {
        let f = fixture().await;
        let revision = publish_inventory(&f, &["a"], vec![]).await;
        whole_scan(&f, vec![seen("a.mkv", 'a', None)]).await;
        let report = f.cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!((report.ungrouped, report.pending_bytes), (1, 0));
        assert_eq!(
            f.cp.inventory_listing(f.root_id, None, 1, None, Some("ungrouped"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .membership_session_id
                .is_none()
        );
        // The old reference still resolves, but cannot restore eligibility
        // after a newer full sighting, even one that supplied no proof.
        sqlx::query("UPDATE inventory_entries SET last_session_id=?")
            .bind(i64::try_from(revision.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_respects_an_omission_without_a_later_sighting() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![]).await;
        publish_inventory(&f, &["b"], vec![]).await;
        sqlx::query(
            "UPDATE inventory_entries SET missing=0 WHERE provider_relative_locator='a.mkv'",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_requires_the_latest_group_and_lease() {
        for target in ["missing", "redirected", "unbound", "lost_group"] {
            let f = fixture().await;
            let old = publish_inventory(&f, &["a"], vec![]).await;
            let current = publish_inventory(&f, &["a"], vec![]).await;
            if target == "unbound" {
                sqlx::query("UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=?")
                    .bind(i64::try_from(current.0).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
            } else {
                sqlx::query("UPDATE inventory_entries SET membership_session_id=?")
                    .bind((target == "redirected").then_some(i64::try_from(old.0).unwrap()))
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            if target == "lost_group" {
                // A completed bound walk installs even singleton groups.
                sqlx::query("DELETE FROM inventory_groups WHERE session_id=?")
                    .bind(i64::try_from(current.0).unwrap())
                    .execute(f.cp.pool_for_test())
                    .await
                    .unwrap();
            }
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_does_not_accept_a_bare_timestamp() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        sqlx::query("UPDATE inventory_entries SET verified_at='1970-01-01T00:00:00Z' WHERE provider_relative_locator='a.mkv'")
            .execute(f.cp.pool_for_test()).await.unwrap();
        reject_bad_proof(&f).await;
    }

    async fn verify_keyed_group(f: &Fixture) -> ScanSessionId {
        let (id, lease) = select_group(f).await;
        finish_keyed_verification(f, id, lease, "a").await
    }

    async fn finish_keyed_verification(
        f: &Fixture,
        id: ScanSessionId,
        lease: Lease,
        name: &str,
    ) -> ScanSessionId {
        let cp = &f.cp;
        cp.accept_scan_observation_batch(batch_of(
            f,
            id,
            0,
            &format!("one-{id}"),
            vec![with_sidecar(
                keyed(&format!("{name}.mkv"), 'a', Some("film")),
                &format!("{name}.srt"),
                '5',
            )],
        ))
        .await
        .unwrap();
        cp.complete_scan_session(complete_input(f, id, &format!("done-{id}"), Some(0), 1))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn inventory_projection_checks_legacy_acceptance_before_queueing() {
        let f = fixture().await;
        let cp = &f.cp;
        let source = running_session(&f, 30).await.id;
        accept_legacy_batch(
            &f,
            batch_of(
                &f,
                source,
                0,
                "legacy",
                vec![seen("a.mkv", 'a', Some("film"))],
            ),
        )
        .await;
        cp.complete_scan_session(complete_input(&f, source, "legacy-done", Some(0), 1))
            .await
            .unwrap();
        let revision = publish_inventory(&f, &["a", "b"], vec![]).await;
        let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert_eq!(page[0].membership_session_id, Some(revision));
        assert!(page[0].verified_at.is_none());
        select_entry(&f, page[1].id).await;

        // An unmarked batch did not set verified_at, but acceptance
        // still recorded a timestamp, even before indexing.
        sqlx::query("DROP TRIGGER scan_observation_batches_no_update")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let damaged = sqlx::query(
            "UPDATE scan_observation_batches SET accepted_at='bad-time' WHERE scan_session_id=?",
        )
        .bind(i64::try_from(source.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(damaged.rows_affected(), 1);
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_rejects_evidence_before_waiting_for_an_inventory() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![]).await;
        start_reinventory(&f).await;
        let entries = f.cp.inventory_page(f.root_id, None, 1).await.unwrap();
        assert!(entries[0].membership_session_id.is_none());
        // No full or selected observation exists at this path. Even while
        // the next walk displaces the group, discovery cannot supply proof.
        sqlx::query("UPDATE scan_observations SET evidence_json=?")
            .bind(serde_json::to_string(&seen("a.mkv", 'a', Some("film")).evidence).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_rejects_grouping_on_a_direct_publisher() {
        for selected in [false, true] {
            let f = fixture().await;
            if selected {
                publish_inventory(&f, &["a"], vec![keyed_group()]).await;
                verify_keyed_group(&f).await;
            } else {
                whole_scan(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
            }
            let source = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].last_session_id;
            let groups = if selected {
                vec![keyed_group()]
            } else {
                vec![]
            };
            publish_inventory(&f, &["a", "b"], groups).await;
            let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(entries[0].verified_at.is_some());
            select_entry(&f, entries[1].id).await;
            // A newer valid assignment cannot authorize a publisher to stage groups.
            sqlx::query("INSERT INTO inventory_groups VALUES(?,'a.mkv','[]')")
                .bind(i64::try_from(source.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_direct_streams_must_have_been_publishable() {
        for (selected, cleared) in [(true, false), (true, true), (false, false), (false, true)] {
            let f = fixture().await;
            let cp = &f.cp;
            if selected {
                publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
                verify_keyed_group(&f).await;
            } else {
                let file = seen("a.mkv", 'a', Some("movie"));
                if cleared {
                    // The second full walk sees an unmoved, matching pre-start file.
                    whole_scan(&f, vec![file.clone()]).await;
                }
                whole_scan(&f, vec![file]).await;
            }
            let source = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].last_session_id;
            if cleared {
                let mut changed = keyed_group();
                changed.sidecars[0].provider_object_identity = "replacement".into();
                publish_inventory(&f, &["a", "b"], vec![changed]).await;
            } else if !selected {
                publish_inventory(&f, &["a", "b"], vec![]).await;
            }
            let page = cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert_eq!(page[0].verified_at.is_none(), cleared);
            select_entry(&f, page[1].id).await;

            // Match publication's stream ID normalization. Everything
            // else in the snapshot stays opaque, including an existing ID.
            for (snapshot, valid) in [
                (json!({"extra": 1}), true),
                (json!({"streams": "opaque"}), true),
                (json!({"streams": [{"id": null}, {"index": 0}]}), true),
                (json!({"streams": [{"kind": "video"}]}), false),
                (json!({"streams": [{"index": -1}]}), false),
                (json!({"streams": [0]}), false),
            ] {
                let changed = sqlx::query(
                    "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                     '$.probe_snapshot',json(?)) WHERE scan_session_id=?",
                )
                .bind(snapshot.to_string())
                .bind(i64::try_from(source.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
                assert_eq!(changed.rows_affected(), 1);
                if valid {
                    let entry = cp
                        .inventory_page(f.root_id, None, 1)
                        .await
                        .unwrap()
                        .remove(0);
                    assert_eq!(entry.verified_at.is_none(), cleared);
                } else {
                    reject_bad_proof(&f).await;
                }
            }
        }
    }

    async fn cleared_direct_proof(selected: bool) -> Fixture {
        let f = fixture().await;
        if selected {
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            verify_keyed_group(&f).await;
        } else {
            whole_scan(
                &f,
                vec![with_sidecar(
                    seen("a.mkv", 'a', Some("movie")),
                    "a.srt",
                    '5',
                )],
            )
            .await;
        }
        assert!(
            f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                .verified_at
                .is_some()
        );
        // Only the sidecar identity changes for selected proof. For full
        // proof the primary also changes, ending inheritance before comparison.
        let mut changed = keyed_group();
        changed.sidecars[0].provider_object_identity = "replacement".into();
        publish_inventory(&f, &["a", "b"], vec![changed]).await;
        let entries = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        assert!(entries[0].verified_at.is_none());
        select_entry(&f, entries[1].id).await;
        f
    }

    #[tokio::test]
    async fn inventory_cleared_direct_evidence_allows_a_new_request() {
        for selected in [true, false] {
            let f = cleared_direct_proof(selected).await;
            let id = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
            f.cp.request_inventory_verification(id, 30).await.unwrap();
            let (_, status, attempts) = request_state(&f, id).await;
            assert_eq!((status.as_str(), attempts), ("waiting", 0));
        }
    }

    #[tokio::test]
    async fn inventory_cleared_direct_evidence_still_requires_a_nonzero_source() {
        for source in [0_i64, -9374] {
            let f = fixture().await;
            publish_inventory(&f, &["a", "b"], vec![]).await;
            let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(page[0].verified_at.is_none());
            select_entry(&f, page[1].id).await;
            // The missing publisher pair cannot conceal a nonpositive full batch.
            // Copy the valid inventory facts to an earlier, unpinned full walk.
            sqlx::raw_sql(&format!(
                "INSERT INTO scan_sessions(id,storage_root_id,root_epoch,owner_node_id,owner_incarnation_id,
                    status,next_sequence,batch_count,observation_count,idle_timeout_seconds,
                    progress_deadline_at,requested_at,started_at,terminal_at,scope)
                 SELECT {source},storage_root_id,root_epoch,owner_node_id,owner_incarnation_id,status,
                    1,1,1,idle_timeout_seconds,progress_deadline_at,requested_at,started_at,terminal_at,'full'
                 FROM scan_sessions WHERE scope='inventory';
                 INSERT INTO scan_observation_batches(scan_session_id,sequence,request_hash,
                    observation_count,accepted_at,cumulative_observation_count,published_at_acceptance)
                 SELECT {source},0,request_hash,1,accepted_at,1,1 FROM scan_observation_batches;
                 INSERT INTO scan_observations(scan_session_id,batch_sequence,ordinal,
                    provider_relative_locator,provider_object_identity,size_bytes,
                    modified_at,stability_started_at,stability_confirmed_at)
                 SELECT {source},0,0,provider_relative_locator,provider_object_identity,size_bytes,
                    modified_at,stability_started_at,stability_confirmed_at
                 FROM scan_observations WHERE provider_relative_locator='a.mkv';",
            ))
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            reject_bad_proof(&f).await;
            // A backfilled publisher can contain the same signed SQLite key.
            sqlx::query(
                "UPDATE inventory_entries SET verified_session_id=?, verified_at='1970-01-01T00:00:00Z'
                 WHERE provider_relative_locator='a.mkv'",
            )
            .bind(source)
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_cleared_direct_evidence_requires_named_sidecars() {
        for selected in [true, false] {
            let f = cleared_direct_proof(selected).await;
            // Keep every decoded fact identical to the original sidecar.
            let changed = sqlx::query(
                "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                 '$.sidecars[0]',json_array('a.srt','external_subtitle',?,1))
                 WHERE evidence_json IS NOT NULL",
            )
            .bind("5".repeat(64))
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_cleared_direct_evidence_requires_valid_full_sidecar_metadata() {
        for (path, value) in [
            (
                "$.sidecars[0].provider_relative_locator",
                r#""../other.srt""#,
            ),
            ("$.sidecars[0].size_bytes", "9223372036854775808"),
        ] {
            let f = cleared_direct_proof(false).await;
            sqlx::query(
                "UPDATE scan_observations SET evidence_json=json_set(evidence_json,?,json(?))
                 WHERE evidence_json IS NOT NULL",
            )
            .bind(path)
            .bind(value)
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_retained_full_proof_requires_named_valid_sidecars() {
        for damage in [
            "UPDATE scan_observations SET evidence_json=json_array(
                json_extract(evidence_json,'$.content_hash'),1,
                json_extract(evidence_json,'$.modified_at'),NULL,
                json_extract(evidence_json,'$.sidecars'),json('{}'),NULL)",
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0]',json_array('a.srt','external_subtitle',lower(hex(zeroblob(32))),1))",
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0].provider_relative_locator','../other.srt')",
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0].size_bytes',json('9223372036854775808'))",
        ] {
            let f=fixture().await;
            whole_scan(&f,vec![with_sidecar(seen("a.mkv",'a',Some("movie")),"a.srt",'5')]).await;
            assert!(f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].verified_at.is_some());
            sqlx::query(damage).execute(f.cp.pool_for_test()).await.unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_checks_selected_file_identity_and_publisher_pair() {
        for inherited in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            let id = verify_keyed_group(&f).await;
            if inherited {
                publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            }
            assert!(
                cp.inventory_page(f.root_id, None, 1).await.unwrap()[0]
                    .verified_at
                    .is_some()
            );
            // The current assignment can still be checked against the group.
            if !inherited {
                for inode in [3, 2] {
                    sqlx::query("UPDATE scan_observations SET evidence_json=json_set(evidence_json,'$.file_key.ino',?) WHERE scan_session_id=?")
                    .bind(inode).bind(i64::try_from(id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
                    if inode == 3 {
                        reject_bad_proof(&f).await;
                    }
                }
            }
            sqlx::query("UPDATE inventory_entries SET verified_at=NULL")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
            // Pre-upgrade loss gives the migration no timestamp to backfill.
            sqlx::query("UPDATE inventory_entries SET verified_session_id=NULL")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_projection_separates_full_publication_from_reuse() {
        for (size, time, expected) in [
            (1, "1970-01-01T01:00:00+01:00", 1),
            (2, "1970-01-01T00:00:00Z", 0),
            (1, "1970-01-01T00:00:00.001Z", 0),
        ] {
            let f = fixture().await;
            let cp = &f.cp;
            let mut file = seen("a.mkv", 'a', Some("movie"));
            let proof = file.evidence.as_mut().unwrap();
            proof.size_bytes = size;
            proof.modified_at = time.into();
            whole_scan(&f, vec![file]).await;
            for n in [1, expected] {
                assert_eq!(
                    cp.inventory_coverage(f.root_id).await.unwrap().verified,
                    u64::try_from(n).unwrap()
                );
                assert_eq!(
                    cp.inventory_listing(f.root_id, None, 32, None, Some("verified"))
                        .await
                        .unwrap()
                        .len(),
                    n
                );
                assert_eq!(
                    cp.inventory_page(f.root_id, None, 32)
                        .await
                        .unwrap()
                        .iter()
                        .filter(|e| e.verified_at.is_some())
                        .count(),
                    n
                );
                publish_inventory(&f, &["a"], vec![]).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_current_selection_pairs_publisher_and_verification() {
        for omit in [false, true] {
            let f = fixture().await;
            let publisher = || async {
                sqlx::query_as::<_, (bool, Option<i64>)>(
                    "SELECT verified_at IS NOT NULL, verified_session_id FROM inventory_entries
                     WHERE provider_relative_locator='a.mkv'",
                )
                .fetch_one(f.cp.pool_for_test())
                .await
                .unwrap()
            };
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            assert_eq!(publisher().await, (false, None));
            let selected = verify_keyed_group(&f).await;
            let pair = (true, Some(i64::try_from(selected.0).unwrap()));
            assert_eq!(publisher().await, pair);
            // An unchanged inventory may carry proof, but cannot become its publisher.
            publish_inventory(&f, &["a"], vec![keyed_group()]).await;
            assert_eq!(publisher().await, pair);
            if omit {
                publish_inventory(&f, &["b"], vec![]).await;
            } else {
                let mut changed = keyed_group();
                changed.sidecars[0].provider_object_identity = "replacement".into();
                publish_inventory(&f, &["a"], vec![changed]).await;
            }
            assert_eq!(publisher().await, (false, None));
        }
    }

    #[tokio::test]
    async fn inventory_current_sighting_requires_a_started_full_source() {
        let f = fixture().await;
        find(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
        // Even matching counters cannot make an unstarted walk a witness.
        sqlx::query(
            "UPDATE scan_sessions SET status='requested', owner_incarnation_id=NULL,
             started_at=NULL, location_high_watermark_id=NULL",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_current_sighting_requires_progress_even_during_a_full_walk() {
        let f = fixture().await;
        find(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
        sqlx::query("UPDATE scan_sessions SET next_sequence=0,batch_count=0,observation_count=0")
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_current_sighting_cannot_come_from_a_completion_only_batch() {
        let f = fixture().await;
        find(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
        sqlx::query("DROP TRIGGER scan_observation_batches_no_update")
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance=0")
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_current_sighting_checks_the_ordinal_before_inventory_completion() {
        let f = fixture().await;
        let (walk, _) = start_reinventory(&f).await;
        f.cp.accept_scan_observation_batch(batch_of(
            &f,
            walk,
            0,
            "seen",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        sqlx::query("UPDATE scan_observations SET ordinal=7")
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_current_sighting_allows_a_different_unstarted_waiting_walk() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![]).await;
        let walk = f.cp.request_scan_session(f.root_id, 30).await.unwrap();
        let id = f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Queued(wait) =
            f.cp.request_inventory_verification(id, 30).await.unwrap()
        else {
            panic!("waiting for the requested full walk")
        };
        assert_eq!(wait.waiting_for_session_id, Some(walk.id));
    }

    #[tokio::test]
    async fn inventory_current_sighting_respects_attributed_full_retirement() {
        let f = fixture().await;
        whole_scan(&f, vec![seen("a.mkv", 'a', Some("film"))]).await;
        assert_eq!(
            whole_scan(&f, vec![seen("b.mkv", 'b', Some("other"))]).await,
            1
        );
        assert!(f.cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].missing);
        sqlx::query(
            "UPDATE inventory_entries SET missing=0 WHERE provider_relative_locator='a.mkv'",
        )
        .execute(f.cp.pool_for_test())
        .await
        .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_current_sighting_checks_selected_position_key_and_publisher() {
        for damage in [
            "UPDATE scan_observations SET ordinal=7 WHERE scan_session_id=?",
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,'$.file_key.ino',3)
             WHERE scan_session_id=?",
            "UPDATE inventory_entries SET verified_at=NULL,verified_session_id=NULL
             WHERE last_session_id=?",
        ] {
            let f = fixture().await;
            publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
            let selected = verify_keyed_group(&f).await;
            let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
            assert!(page[0].verified_at.is_some());
            select_entry(&f, page[1].id).await;
            let change = sqlx::query(damage)
                .bind(i64::try_from(selected.0).unwrap())
                .execute(f.cp.pool_for_test())
                .await
                .unwrap();
            assert_eq!(change.rows_affected(), 1);
            reject_bad_proof(&f).await;
        }
    }

    #[tokio::test]
    async fn inventory_current_selection_compares_the_verified_primary_before_queueing() {
        let f = fixture().await;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        let selected = verify_keyed_group(&f).await;
        let page = f.cp.inventory_page(f.root_id, None, 2).await.unwrap();
        select_entry(&f, page[1].id).await;
        // The saved group, assignment and ticket still agree with one another.
        sqlx::query("UPDATE scan_observations SET size_bytes=2 WHERE scan_session_id=?")
            .bind(i64::try_from(selected.0).unwrap())
            .execute(f.cp.pool_for_test())
            .await
            .unwrap();
        reject_bad_proof(&f).await;
    }

    #[tokio::test]
    async fn inventory_projection_counts_wide_costs_and_filters_before_pagination() {
        let f = fixture().await;
        let cp = &f.cp;
        let (id, lease) = start_reinventory(&f).await;
        let mut large = seen("x%.mkv", 'a', None);
        large.size_bytes = u64::try_from(i64::MAX).unwrap();
        cp.accept_scan_observation_batch(batch_of(
            &f,
            id,
            0,
            "sizes",
            vec![large, seen("y.mkv", 'b', None)],
        ))
        .await
        .unwrap();
        cp.complete_scoped_scan_session(complete_input(&f, id, "sizes-done", Some(0), 2), Some(0))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        let report = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!(report.pending_bytes, 27_670_116_110_564_327_424);
        let data = serde_json::to_value(report).unwrap();
        assert_eq!(data["pending_bytes"], "27670116110564327424");
        assert_eq!(data["measured_network_bytes"], json!(null));
        let first = cp
            .inventory_listing(f.root_id, None, 1, Some("%"), Some("pending"))
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        let second = cp
            .inventory_listing(f.root_id, Some(first[0].entry.id), 1, None, Some("pending"))
            .await
            .unwrap();
        assert_eq!(second[0].entry.provider_relative_locator.as_str(), "y.mkv");
        assert!(
            cp.inventory_listing(f.root_id, None, 1, None, Some("typo"))
                .await
                .is_err()
        );
        cp.remote_recover(T0).await.unwrap();
        assert_eq!(session_count(cp).await, 1);
        // A bounded listing can stop without decoding a later corrupt entry.
        sqlx::query("UPDATE inventory_entries SET verified_at='bad-time' WHERE provider_relative_locator='y.mkv'").execute(cp.pool_for_test()).await.unwrap();
        assert_eq!(
            cp.inventory_listing(f.root_id, None, 1, None, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            cp.inventory_listing(f.root_id, None, 2, None, Some("verified"))
                .await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(matches!(
            cp.inventory_coverage(f.root_id).await,
            Err(voom_core::VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn inventory_projection_preserves_age_across_cancelled_refresh() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b"], vec![keyed_group()]).await;
        verify_keyed_group(&f).await;
        f.clock.advance(Duration::seconds(5));
        cp.remote_recover(cp.clock().now()).await.unwrap();
        assert_eq!(
            session_count(cp).await,
            2,
            "already verified group was not selected"
        );
        let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        cp.request_inventory_verification(entries[1].id, 30)
            .await
            .unwrap();
        let ScanRunOutcome::Queued(request) = cp
            .request_inventory_verification(entries[0].id, 30)
            .await
            .unwrap()
        else {
            panic!("second request must wait for the active group")
        };
        let queued = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!((queued.waiting, queued.active), (1, 1));
        let pending = cp
            .inventory_listing(f.root_id, None, 1, None, Some("pending"))
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].entry.id, entries[1].id,
            "the verified refresh must not consume the pending page limit"
        );
        let waiting = cp
            .inventory_listing(f.root_id, None, 1, None, Some("waiting"))
            .await
            .unwrap();
        assert_eq!(waiting[0].entry.id, entries[0].id);
        assert_eq!(
            waiting[0].request.as_ref().unwrap().request_id,
            request.request_id
        );
        assert_eq!(
            (queued.pending, queued.pending_bytes),
            (1, 4),
            "a refresh reserves bytes without discarding proof"
        );
        cp.cancel_scan_request(request.request_id).await.unwrap();
        let report = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!(
            (report.verified, report.oldest_verification_age_seconds),
            (1, Some(5))
        );
        assert_eq!(report.pending_bytes, 0);
        for state in ["verified", "cancelled"] {
            assert_eq!(
                cp.inventory_listing(f.root_id, None, 1, None, Some(state))
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    async fn request_state(f: &Fixture, entry: voom_core::InventoryEntryId) -> (i64, String, i64) {
        sqlx::query_as(
            "SELECT r.id,r.status,count(a.session_id) FROM scan_requests r
            LEFT JOIN scan_request_attempts a ON r.id=a.request_id WHERE r.entry_id=?
            GROUP BY r.id ORDER BY r.id DESC LIMIT 1",
        )
        .bind(i64::try_from(entry.0).unwrap())
        .fetch_one(f.cp.pool_for_test())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn verification_queue_waits_for_the_running_inventory_and_replays_once() {
        let f = fixture().await;
        let cp = &f.cp;
        let (walk, lease) = start_reinventory(&f).await;
        cp.accept_scan_observation_batch(batch_of(
            &f,
            walk,
            0,
            "seen",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (first, second) = tokio::join!(
            cp.request_inventory_verification(entry, 30),
            cp.request_inventory_verification(entry, 31)
        );
        assert!(
            first.is_ok() && second.is_ok(),
            "busy root must retain verification intent"
        );
        let (id, status, count) = request_state(&f, entry).await;
        assert_eq!((status.as_str(), count), ("waiting", 0));
        assert_eq!(session_count(cp).await, 1);
        let done = complete_input(&f, walk, "done", Some(0), 1);
        cp.complete_scoped_scan_session(done.clone(), Some(0))
            .await
            .unwrap();
        cp.complete_scoped_scan_session(done, Some(0))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        let restarted = crate::ControlPlane::open_with_pool_and_rng(
            voom_store::connect(&format!("sqlite://{}", f.database.path().display()))
                .await
                .unwrap()
                .into(),
            f.clock.clone(),
            Arc::new(Mutex::new(FrozenRng::new(418))),
        )
        .await
        .unwrap();
        install_abort_trigger(cp, "scan_request_attempts", "reject_attempt").await;
        assert!(restarted.remote_recover(T0).await.is_err());
        assert_eq!(session_count(cp).await, 1);
        assert_eq!(request_state(&f, entry).await, (id, "waiting".into(), 0));
        drop_trigger(cp, "reject_attempt").await;
        restarted.remote_recover(T0).await.unwrap();
        restarted.remote_recover(T0).await.unwrap();
        assert_eq!(request_state(&f, entry).await, (id, "admitted".into(), 1));
        let ScanRunOutcome::Requested(admitted) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected coalesced admission")
        };
        assert_eq!(admitted.membership_session_id, Some(walk));
        assert_eq!(session_count(cp).await, 2);
        cp.cancel_scan_session(
            admitted.scan_session_id,
            ScanTerminalReason::new("stop").unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(request_state(&f, entry).await, (id, "cancelled".into(), 1));
        let state: String = sqlx::query_scalar("SELECT state FROM tickets WHERE id=?")
            .bind(i64::try_from(admitted.ticket_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(state, "failed", "a cancelled attempt must no longer route");
    }

    #[tokio::test]
    async fn verification_queue_blocks_on_a_failed_walk_and_does_not_change_revision() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (walk, lease) = start_reinventory(&f).await;
        assert!(cp.request_inventory_verification(entry, 30).await.is_ok());
        cp.fail_scan_session(fail_input(&f, walk, "lost-walk"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        publish_inventory(&f, &["a"], vec![]).await;
        cp.remote_recover(T0).await.unwrap();
        let (_, status, count) = request_state(&f, entry).await;
        assert_eq!((status.as_str(), count), ("blocked", 0));
    }

    #[tokio::test]
    async fn verification_history_ticket_repair_reuses_start_key() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Requested(run) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected immediate admission");
        };
        let lease = acquire_scan_lease(&f, run.ticket_id, Duration::seconds(60)).await;
        let key = start_input(&f, run.scan_session_id, "repaired-start");
        let start = || cp.start_scoped_scan_session(key.clone(), Some(lease.id));
        for workflow in ["wrong", "scan-run"] {
            sqlx::query(
                "UPDATE tickets SET payload=json_set(payload, '$.workflow_id', ?) WHERE id=?",
            )
            .bind(workflow)
            .bind(i64::try_from(run.ticket_id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            if workflow == "wrong" {
                let error = start().await.unwrap_err();
                assert!(
                    matches!(error, voom_core::VoomError::Database { .. }),
                    "{error}"
                );
                assert_eq!(replay_rows_for_key(cp, "repaired-start").await, 0);
            }
        }
        let started = start().await.unwrap();
        assert_eq!(started.membership, Some(keyed_group()));
        assert_eq!(start().await.unwrap(), started);
    }

    #[tokio::test]
    async fn verification_history_owner_rejection_stays_terminal() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (session, lease) = select_entry(&f, entry).await;
        let mut input = fail_input(&f, session, "rejected");
        let reason = format!("routing ticket {} failed", lease.ticket_id);
        input.reason = ScanTerminalReason::new(reason.clone()).unwrap();
        let failed = cp.fail_scan_session(input.clone()).await.unwrap();
        for settled in [false, true] {
            if settled {
                cp.fail_lease(
                    lease.id,
                    reason.clone(),
                    voom_core::FailureClass::WorkerTimeout,
                    T0,
                )
                .await
                .unwrap();
                cp.remote_recover(T0).await.unwrap();
            }
            assert_eq!(cp.fail_scan_session(input.clone()).await.unwrap(), failed);
            let state = request_state(&f, entry).await;
            assert_eq!((state.1.as_str(), state.2), ("failed", 1));
            let (stored, routing): (String, i64) = sqlx::query_as(
                "SELECT r.reason,a.failed_by_routing FROM scan_requests r
                 JOIN scan_request_attempts a ON a.request_id=r.id WHERE r.id=?",
            )
            .bind(state.0)
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
            let request = cp
                .scan_request(voom_core::ScanRequestId(u64::try_from(state.0).unwrap()))
                .await
                .unwrap();
            assert_eq!(request.status, voom_core::ScanRequestStatus::Failed);
            assert_eq!(stored, reason);
            assert_eq!(routing, 0);
        }
    }

    #[tokio::test]
    async fn verification_queue_waits_during_full_even_after_the_film_batch() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let full = running_session(&f, 30).await;
        assert!(cp.request_inventory_verification(entry, 30).await.is_ok());
        let first = request_state(&f, entry).await;
        cp.accept_scan_observation_batch(batch_of(
            &f,
            full.id,
            0,
            "full-batch",
            vec![
                seen("a.mkv", 'a', Some("film")),
                seen("b.mkv", 'b', Some("other")),
            ],
        ))
        .await
        .unwrap();
        let other = cp.inventory_page(f.root_id, None, 2).await.unwrap()[1].id;
        for target in [entry, other] {
            assert!(cp.request_inventory_verification(target, 30).await.is_ok());
        }
        assert_eq!(request_state(&f, entry).await, first);
        cp.complete_scan_session(complete_input(&f, full.id, "full-done", Some(0), 2))
            .await
            .unwrap();
        for target in [entry, other] {
            cp.remote_recover(T0).await.unwrap();
            let (_, status, count) = request_state(&f, target).await;
            assert_eq!((status.as_str(), count), ("superseded", 0));
        }
    }

    #[tokio::test]
    async fn verification_queue_new_inventory_cannot_absorb_a_revisionless_selection() {
        let f = fixture().await;
        let cp = &f.cp;
        let full = running_session(&f, 30).await;
        cp.accept_scan_observation_batch(batch_of(
            &f,
            full.id,
            0,
            "first-sighting",
            vec![seen("a.mkv", 'a', Some("film"))],
        ))
        .await
        .unwrap();
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Queued(old) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("waiting for the first full walk")
        };
        assert_eq!(old.expected_inventory_id, None);
        cp.complete_scan_session(complete_input(&f, full.id, "done", Some(0), 1))
            .await
            .unwrap();

        // The next walk can finish before recovery sees the old selection.
        let revision = publish_inventory(&f, &["a"], vec![]).await;
        let ScanRunOutcome::Queued(new) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("waiting for the earlier selection")
        };
        assert_ne!(new.request_id, old.request_id);
        cp.remote_recover(T0).await.unwrap();
        let ended = cp.scan_request(old.request_id).await.unwrap();
        assert_eq!(ended.status, voom_core::ScanRequestStatus::Superseded);
        assert_eq!(ended.waiting_for_session_id, Some(full.id));
        cp.remote_recover(T0).await.unwrap();
        let admitted = cp.scan_request(new.request_id).await.unwrap();
        assert_eq!(admitted.membership_session_id, Some(revision));
    }

    #[tokio::test]
    async fn verification_queue_gives_traversals_the_next_slot() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b"], vec![]).await;
        let entries = cp.inventory_page(f.root_id, None, 2).await.unwrap();
        let (scan, lease) = select_entry(&f, entries[0].id).await;
        assert!(
            cp.request_inventory_verification(entries[1].id, 30)
                .await
                .is_ok()
        );
        assert!(cp.request_inventory(f.root_id, 30).await.is_ok());
        assert!(cp.request_scan_run(f.root_id, 30).await.is_err());
        cp.fail_scan_session(fail_input(&f, scan, "done-a"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        // The active slot is free but the waiting traversal owns it.
        // Even an unscheduled manual session must wait for that walk.
        assert!(matches!(
            cp.request_scan_session(f.root_id, 30).await,
            Err(voom_core::VoomError::Conflict(_))
        ));
        cp.remote_recover(T0).await.unwrap();
        let scope: String =
            sqlx::query_scalar("SELECT scope FROM scan_sessions WHERE status='requested'")
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
        assert_eq!(scope, "inventory");
        assert_eq!(request_state(&f, entries[1].id).await.2, 0);
    }

    #[tokio::test]
    async fn verification_queue_walk_gets_its_full_idle_interval_at_admission() {
        for (delay, cutoff) in [(2, 0), (0, 2)] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![]).await;
            let (active, _) = select_group(&f).await;
            let ScanRunOutcome::Queued(walk) = cp.request_scan_run(f.root_id, 1).await.unwrap()
            else {
                panic!("walk must wait for verification")
            };
            cp.cancel_scan_session(active, ScanTerminalReason::new("stop").unwrap())
                .await
                .unwrap();

            // Acquiring the writer can take longer than the idle timeout.
            // An earlier clock reading must not predate the pass cutoff either.
            let writer = cp
                .pool_for_test()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .unwrap();
            let admission = cp.admit_waiting_scan(f.root_id, T0 + Duration::seconds(cutoff));
            tokio::pin!(admission);
            tokio::select! {
                biased;
                result = &mut admission => panic!("admission escaped writer: {result:?}"),
                () = tokio::task::yield_now() => {}
            }
            f.clock.advance(Duration::seconds(delay));
            writer.commit().await.unwrap();
            admission.await.unwrap();
            let request = cp.scan_request(walk.request_id).await.unwrap();
            assert_eq!(request.attempts, 1);
            assert!(request.ticket_id.is_some());
            let session = cp
                .scan_session(request.scan_session_id.unwrap())
                .await
                .unwrap();
            assert_eq!(session.requested_at, T0 + Duration::seconds(2));
            assert_eq!(session.progress_deadline_at, T0 + Duration::seconds(3));
            f.clock.advance(Duration::seconds(cutoff));
            acquire_scan_lease(&f, request.ticket_id.unwrap(), Duration::seconds(5)).await;
            cp.start_scan_session(start_input(&f, session.id, "start-after-admission"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn verification_queue_cancel_both_selectors_respect_staleness_and_stop_retries() {
        for (by_request, expired) in [(true, true), (false, true), (true, false), (false, false)] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![]).await;
            let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
            let ScanRunOutcome::Requested(run) =
                cp.request_inventory_verification(entry, 10).await.unwrap()
            else {
                panic!("expected immediate admission")
            };
            let id = run.request_id.unwrap();
            if expired {
                f.clock.advance(Duration::seconds(10));
            } else {
                sqlx::query("UPDATE library_roots SET root_epoch = root_epoch + 1 WHERE id = ?")
                    .bind(i64::try_from(f.root_id.0).unwrap())
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
            }
            let error = if by_request {
                cp.cancel_scan_request(id).await.unwrap_err()
            } else {
                cp.cancel_scan_session(
                    run.scan_session_id,
                    ScanTerminalReason::new("stop").unwrap(),
                )
                .await
                .unwrap_err()
            };
            assert_eq!(error.error_code(), ErrorCode::Conflict);
            let stale = cp.scan_session(run.scan_session_id).await.unwrap();
            assert_eq!(stale.status, ScanSessionStatus::Stale);
            let reason = stale.terminal_reason.unwrap();
            assert!(
                reason
                    .as_str()
                    .contains(if expired { "deadline" } else { "fence" })
            );
            assert_eq!(event_count(cp, EventKind::ScanSessionStale).await, 1);
            assert_eq!(event_count(cp, EventKind::ScanSessionCancelled).await, 0);
            cp.remote_recover(cp.clock().now()).await.unwrap();
            let stopped = cp.scan_request(id).await.unwrap();
            assert_eq!(stopped.status, voom_core::ScanRequestStatus::Cancelled);
            assert_eq!(stopped.attempts, 1);
        }
    }

    #[tokio::test]
    async fn verification_queue_lost_lease_retries_once_and_never_accepts_late_evidence() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (first, _) = select_entry(&f, entry).await;
        f.clock.advance(Duration::seconds(6));
        cp.remote_recover(cp.clock().now()).await.unwrap();
        assert_eq!(request_state(&f, entry).await.2, 2);
        let items = cp
            .inventory_listing(f.root_id, None, 1, None, Some("admitted"))
            .await
            .unwrap();
        let request = items[0].request.as_ref().unwrap();
        assert_eq!(request.attempts, 2);
        let interrupted = cp
            .scan_session(first)
            .await
            .unwrap()
            .terminal_reason
            .unwrap();
        assert_eq!(request.retry_reason.as_deref(), Some(interrupted.as_str()));
        assert!(request.reason.is_none());

        assert!(
            cp.accept_scan_observation_batch(batch_of(
                &f,
                first,
                0,
                "late",
                vec![seen("a.mkv", 'a', Some("late"))]
            ))
            .await
            .is_err()
        );
        f.clock.advance(Duration::seconds(31));
        cp.remote_recover(cp.clock().now()).await.unwrap();
        cp.remote_recover(cp.clock().now()).await.unwrap();
        let (_, status, count) = request_state(&f, entry).await;
        assert_eq!((status.as_str(), count), ("failed", 2));
        assert!(published(cp).await.is_empty());
        let ready: i64 =
            sqlx::query_scalar("SELECT count(*) FROM tickets WHERE state IN ('leased','ready')")
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
        assert_eq!(ready, 0);
    }

    #[tokio::test]
    async fn verification_queue_never_retries_published_evidence_or_corrupt_counters() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (session, _) = select_entry(&f, entry).await;
        let batch = batch_of(
            &f,
            session,
            0,
            "published",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("film")),
                "a.srt",
                '5',
            )],
        );
        let result = cp
            .accept_scan_observation_batch(batch.clone())
            .await
            .unwrap();
        assert_eq!(
            cp.accept_scan_observation_batch(batch).await.unwrap(),
            result
        );
        let before = published(cp).await;
        let counters = |n: i64| {
            sqlx::query("UPDATE scan_sessions SET next_sequence=?, batch_count=?, observation_count=? WHERE scope='verify'").bind(n).bind(n).bind(n).execute(cp.pool_for_test())
        };
        counters(0).await.unwrap();
        f.clock.advance(Duration::seconds(6));
        assert!(matches!(
            cp.remote_recover(cp.clock().now()).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        counters(1).await.unwrap();
        cp.remote_recover(cp.clock().now()).await.unwrap();
        let (old, status, count) = request_state(&f, entry).await;
        assert_eq!((status.as_str(), count), ("failed", 1));
        let report = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!(
            (report.verified, report.failed, report.pending_bytes),
            (1, 1, 0)
        );
        let failed = cp
            .inventory_listing(f.root_id, None, 1, None, Some("failed"))
            .await
            .unwrap();
        assert!(failed[0].verification_age_seconds.is_some());
        assert_eq!(published(cp).await, before);
        cp.request_inventory_verification(entry, 30).await.unwrap();
        assert_ne!(request_state(&f, entry).await.0, old);
    }

    // Leave both incoming links intact. All changes are confined to a
    // disposable connection to the generated fixture.
    async fn move_request(f: &Fixture, from: i64, to: i64) {
        let mut conn = f.cp.pool_for_test().acquire().await.unwrap();
        conn.close_on_drop();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        let changed = sqlx::query("UPDATE scan_requests SET id=? WHERE id=?")
            .bind(to)
            .bind(from)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
    }

    async fn retry_after_repair(f: &Fixture, session: ScanSessionId, file: ScanObservation) {
        let cp = &f.cp;
        let id: i64 = sqlx::query_scalar("SELECT request_id FROM scan_sessions WHERE id=?")
            .bind(i64::try_from(session.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        let batch = batch_of(f, session, 0, "repair-parent", vec![file]);
        let before = replay_count(cp).await;
        move_request(f, id, id + 100).await;
        assert!(matches!(
            cp.scan_request(voom_core::ScanRequestId(999)).await,
            Err(voom_core::VoomError::NotFound(_))
        ));
        let result = cp.accept_scan_observation_batch(batch.clone()).await;
        assert!(
            matches!(result, Err(voom_core::VoomError::Database { .. })),
            "{result:?}"
        );
        assert_eq!(replay_count(cp).await, before);
        assert_eq!(observation_count(cp, session).await, 0);
        move_request(f, id + 100, id).await;
        let ok = cp
            .accept_scan_observation_batch(batch.clone())
            .await
            .unwrap();
        assert_eq!(cp.accept_scan_observation_batch(batch).await.unwrap(), ok);
        assert_eq!(observation_count(cp, session).await, 1);
    }

    #[tokio::test]
    async fn verification_history_broken_parent_does_not_cache_a_rejection() {
        let f = fixture().await;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let (session, _) = select_group(&f).await;
        retry_after_repair(
            &f,
            session,
            with_sidecar(keyed("a.mkv", 'a', Some("film")), "a.srt", '5'),
        )
        .await;
    }

    async fn queued_walk(
        f: &Fixture,
        inventory: bool,
    ) -> voom_store::repo::scan::sessions::ScanRequest {
        let cp = &f.cp;
        publish_inventory(f, &["a"], vec![]).await;
        let (active, _) = select_group(f).await;
        let submitted = if inventory {
            cp.request_inventory(f.root_id, 30).await
        } else {
            cp.request_scan_run(f.root_id, 30).await
        };
        let ScanRunOutcome::Queued(walk) = submitted.unwrap() else {
            panic!("walk must wait")
        };
        cp.cancel_scan_session(active, ScanTerminalReason::new("stop").unwrap())
            .await
            .unwrap();
        cp.remote_recover(T0).await.unwrap();
        cp.scan_request(walk.request_id).await.unwrap()
    }

    #[tokio::test]
    async fn verification_history_inventory_binding_repair_preserves_replay_keys() {
        let f = fixture().await;
        let cp = &f.cp;
        let walk = queued_walk(&f, true).await;
        let session = walk.scan_session_id.unwrap();
        let lease = acquire_scan_lease(&f, walk.ticket_id.unwrap(), Duration::seconds(5)).await;
        let bind = |id: Option<i64>| async move {
            sqlx::query("UPDATE scan_sessions SET scoped_lease_id=? WHERE id=?")
                .bind(id)
                .bind(i64::try_from(session.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        };
        let stored = Some(i64::try_from(lease.id.0).unwrap());
        let start = || {
            cp.start_scoped_scan_session(start_input(&f, session, "repair-walk"), Some(lease.id))
        };
        bind(stored).await;
        let result = start().await;
        assert!(
            matches!(result, Err(voom_core::VoomError::Database { .. })),
            "{result:?}"
        );
        assert_eq!(replay_rows_for_key(cp, "repair-walk").await, 0);
        bind(None).await;
        start().await.unwrap();

        let batch = batch_of(
            &f,
            session,
            0,
            "repair-walk-batch",
            vec![seen("b.mkv", 'b', None)],
        );
        bind(None).await;
        let result = cp.accept_scan_observation_batch(batch.clone()).await;
        assert!(
            matches!(result, Err(voom_core::VoomError::Database { .. })),
            "{result:?}"
        );
        assert_eq!(replay_rows_for_key(cp, "repair-walk-batch").await, 0);
        bind(stored).await;
        cp.accept_scan_observation_batch(batch).await.unwrap();
        assert_eq!(observation_count(cp, session).await, 1);
    }

    #[tokio::test]
    async fn verification_history_queued_traversals_require_a_parent_before_publication() {
        for inventory in [false, true] {
            let f = fixture().await;
            let cp = &f.cp;
            let admitted = queued_walk(&f, inventory).await;
            let session = admitted.scan_session_id.unwrap();
            let start = start_input(&f, session, "start-walk");
            let lease =
                acquire_scan_lease(&f, admitted.ticket_id.unwrap(), Duration::seconds(5)).await;
            if inventory {
                cp.start_scoped_scan_session(start, Some(lease.id))
                    .await
                    .unwrap();
            } else {
                cp.start_scan_session(start).await.unwrap();
            }
            retry_after_repair(
                &f,
                session,
                seen("b.mkv", 'b', (!inventory).then_some("film")),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn verification_history_missing_inventory_revision_cannot_absorb_or_discard_intent() {
        let f = fixture().await;
        let cp = &f.cp;
        let (walk, lease) = start_reinventory(&f).await;
        cp.accept_scan_observation_batch(batch_of(
            &f,
            walk,
            0,
            "seen",
            vec![seen("a.mkv", 'a', None)],
        ))
        .await
        .unwrap();
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Queued(queued) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected waiting selection")
        };
        sqlx::query("UPDATE scan_requests SET revision_id=NULL")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let id = queued.request_id;
        let events = event_count(cp, EventKind::ScanRequestChanged).await;
        assert!(matches!(
            cp.scan_request(id).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(matches!(
            cp.request_inventory_verification(entry, 30).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        cp.complete_scoped_scan_session(complete_input(&f, walk, "done", Some(0), 1), Some(0))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), T0).await.unwrap();
        assert!(matches!(
            cp.remote_recover(T0).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(event_count(cp, EventKind::ScanRequestChanged).await, events);
        sqlx::query("UPDATE scan_requests SET revision_id=walk_id")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(
            cp.scan_request(id).await.unwrap().status,
            voom_core::ScanRequestStatus::Waiting
        );
        cp.remote_recover(T0).await.unwrap();
        assert_eq!(
            cp.scan_request(id).await.unwrap().membership_session_id,
            Some(walk)
        );
    }

    #[tokio::test]
    async fn verification_history_success_requires_published_evidence() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (session, _) = select_entry(&f, entry).await;
        let id = voom_core::ScanRequestId(u64::try_from(request_state(&f, entry).await.0).unwrap());
        sqlx::query(
            "UPDATE scan_sessions SET status='succeeded',terminal_at=started_at WHERE id=?",
        )
        .bind(i64::try_from(session.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        sqlx::query("UPDATE scan_requests SET status='succeeded'")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        for result in [cp.scan_request(id).await, cp.cancel_scan_request(id).await] {
            assert!(
                matches!(result, Err(voom_core::VoomError::Database { .. })),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn verification_history_later_walk_only_gates_the_retry() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (first, _) = select_entry(&f, entry).await;
        let id = voom_core::ScanRequestId(u64::try_from(request_state(&f, entry).await.0).unwrap());
        let ScanRunOutcome::Queued(walk) = cp.request_scan_run(f.root_id, 30).await.unwrap() else {
            panic!("expected queued walk")
        };
        f.clock.advance(Duration::seconds(6));
        cp.remote_recover(cp.clock().now()).await.unwrap();
        let admitted = cp.scan_request(walk.request_id).await.unwrap();
        let scan = admitted.scan_session_id.unwrap();
        acquire_scan_lease(&f, admitted.ticket_id.unwrap(), Duration::seconds(5)).await;
        cp.start_scan_session(start_input(&f, scan, "retry-walk"))
            .await
            .unwrap();
        let retry = cp.scan_request(id).await.unwrap();
        assert_eq!(retry.status, voom_core::ScanRequestStatus::Retry);
        let items = cp
            .inventory_listing(f.root_id, None, 1, None, Some("retry"))
            .await
            .unwrap();
        let request = items[0].request.as_ref().unwrap();
        assert!(request.retry_reason.is_some());
        assert_eq!(request.retry_reason, retry.retry_reason);

        assert_eq!(retry.waiting_for_session_id, Some(scan));
        cp.fail_scan_session(fail_input(&f, scan, "failed-walk"))
            .await
            .unwrap();
        cp.remote_recover(cp.clock().now()).await.unwrap();
        let blocked = cp.scan_request(id).await.unwrap();
        assert_eq!(blocked.status, voom_core::ScanRequestStatus::Blocked);
        let report = cp.inventory_coverage(f.root_id).await.unwrap();
        assert_eq!((report.blocked, report.pending_bytes), (1, 3));
        let items = cp
            .inventory_listing(f.root_id, None, 1, None, Some("blocked"))
            .await
            .unwrap();
        assert_eq!(items[0].request.as_ref().unwrap().reason, blocked.reason);
        assert_eq!(
            (blocked.attempts, blocked.scan_session_id),
            (1, Some(first))
        );
    }

    #[tokio::test]
    async fn verification_queue_missing_attempt_cannot_publish_or_close_as_legacy() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let (session, _) = select_group(&f).await;
        sqlx::query("DELETE FROM scan_request_attempts")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let batch = batch_of(
            &f,
            session,
            0,
            "missing-attempt",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("film")),
                "a.srt",
                '5',
            )],
        );
        assert!(matches!(
            cp.accept_scan_observation_batch(batch).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(published(cp).await.is_empty());
        assert!(matches!(
            cp.cancel_scan_session(session, ScanTerminalReason::new("stop").unwrap())
                .await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(
            cp.scan_session(session).await.unwrap().status,
            ScanSessionStatus::Running
        );
    }

    #[tokio::test]
    async fn verification_queue_status_rejects_contradictory_history_before_cancelling() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let ScanRunOutcome::Requested(run) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected admission")
        };
        let id = run.request_id.unwrap();
        let before = event_count(cp, EventKind::ScanRequestChanged).await;
        cp.request_inventory_verification(entry, 30).await.unwrap();
        assert_eq!(before, event_count(cp, EventKind::ScanRequestChanged).await);
        sqlx::query("UPDATE scan_requests SET status='succeeded'")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(matches!(
            cp.inventory_coverage(f.root_id).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(matches!(
            cp.inventory_listing(f.root_id, None, 1, None, Some("verified"))
                .await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(matches!(
            cp.scan_request(id).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(matches!(
            cp.cancel_scan_request(id).await,
            Err(voom_core::VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn verification_queue_cannot_cancel_ambiguous_routing() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let (session, lease) = select_group(&f).await;
        let ticket = i64::try_from(lease.ticket_id.0).unwrap();
        let before = event_count(cp, EventKind::ScanRequestChanged).await;
        let cancel = || cp.cancel_scan_session(session, ScanTerminalReason::new("stop").unwrap());

        // A locally stopped attempt must never strand a still-dispatchable lease.
        for state in ["failed", "ready"] {
            sqlx::query("UPDATE tickets SET state=? WHERE id=?")
                .bind(state)
                .bind(ticket)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let result = cancel().await;
            assert!(
                matches!(result, Err(voom_core::VoomError::Database { .. })),
                "{result:?}"
            );
        }
        sqlx::query("UPDATE tickets SET state='leased' WHERE id=?")
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("INSERT INTO leases(ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, ttl_seconds)
             SELECT ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, ttl_seconds FROM leases WHERE ticket_id=?")
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let result = cancel().await;
        assert!(
            matches!(result, Err(voom_core::VoomError::Database { .. })),
            "{result:?}"
        );
        let held: i64 =
            sqlx::query_scalar("SELECT count(*) FROM leases WHERE state='held' AND ticket_id=?")
                .bind(ticket)
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
        assert_eq!(held, 2);
        assert_eq!(before, event_count(cp, EventKind::ScanRequestChanged).await);
        assert_eq!(
            cp.scan_session(session).await.unwrap().status,
            ScanSessionStatus::Running
        );
        sqlx::query("DELETE FROM leases WHERE ticket_id=? AND id!=?")
            .bind(ticket)
            .bind(i64::try_from(lease.id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        cancel().await.unwrap();
    }

    #[tokio::test]
    async fn verification_queue_rejects_consumed_ready_attempts_before_cancel_or_expiry() {
        for (cancel, attempts) in [(true, 1), (false, u32::MAX)] {
            let f = fixture().await;
            let cp = &f.cp;
            publish_inventory(&f, &["a"], vec![]).await;
            let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
            let ScanRunOutcome::Requested(run) =
                cp.request_inventory_verification(entry, 10).await.unwrap()
            else {
                panic!("expected immediate admission")
            };
            let before = event_count(cp, EventKind::ScanRequestChanged).await;
            sqlx::query("UPDATE tickets SET attempt=? WHERE id=?")
                .bind(attempts)
                .bind(i64::try_from(run.ticket_id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let error = if cancel {
                cp.cancel_scan_request(run.request_id.unwrap())
                    .await
                    .unwrap_err()
            } else {
                f.clock.advance(Duration::seconds(10));
                cp.remote_recover(cp.clock().now()).await.unwrap_err()
            };
            assert!(
                matches!(error, voom_core::VoomError::Database { .. }),
                "{error}"
            );
            assert_eq!(before, event_count(cp, EventKind::ScanRequestChanged).await);
            assert_eq!(
                cp.scan_session(run.scan_session_id).await.unwrap().status,
                ScanSessionStatus::Requested
            );
        }
    }

    #[tokio::test]
    async fn verification_queue_stop_does_not_wait_for_dispatch_eligibility() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![]).await;
        let (active, _) = select_group(&f).await;
        let ScanRunOutcome::Queued(walk) = cp.request_scan_run(f.root_id, 30).await.unwrap() else {
            panic!("walk must wait")
        };
        cp.cancel_scan_session(active, ScanTerminalReason::new("stop").unwrap())
            .await
            .unwrap();
        // Recovery uses its cutoff even when the local clock has moved back.
        let cutoff = T0 + Duration::seconds(2);
        cp.admit_waiting_scan(f.root_id, cutoff).await.unwrap();
        let admitted = cp.scan_request(walk.request_id).await.unwrap();
        let ticket = admitted.ticket_id.unwrap();
        let stopped = cp.cancel_scan_request(walk.request_id).await.unwrap();
        assert_eq!(stopped.status, voom_core::ScanRequestStatus::Cancelled);
        f.clock.advance(Duration::seconds(2));
        cp.remote_recover(cutoff).await.unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM tickets WHERE id=?")
            .bind(i64::try_from(ticket.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(state, "failed");
    }

    #[tokio::test]
    async fn verification_history_queued_full_start_requires_dispatch_and_current_lease() {
        let f = fixture().await;
        let cp = &f.cp;
        let walk = queued_walk(&f, false).await;
        let session = walk.scan_session_id.unwrap();
        let before = start_input(&f, session, "before-dispatch");
        let rejected = cp.start_scan_session(before.clone()).await.unwrap_err();
        assert_eq!(rejected.error_code(), ErrorCode::Conflict);
        acquire_scan_lease(&f, walk.ticket_id.unwrap(), Duration::seconds(5)).await;
        // Dispatch cannot retroactively authorize an earlier rejected start.
        assert_eq!(
            cp.start_scan_session(before).await.unwrap_err().to_string(),
            rejected.to_string()
        );
        f.clock.advance(Duration::seconds(5));
        let expired = start_input(&f, session, "after-expiry");
        assert_eq!(
            cp.start_scan_session(expired)
                .await
                .unwrap_err()
                .error_code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            cp.scan_session(session).await.unwrap().status,
            ScanSessionStatus::Requested
        );
    }

    #[tokio::test]
    async fn verification_history_queued_full_cannot_publish_after_losing_the_owner_lease() {
        for loss in ["expired", "failed", "incarnation", "owner"] {
            let f = fixture().await;
            let cp = &f.cp;
            let walk = queued_walk(&f, false).await;
            let session = walk.scan_session_id.unwrap();
            let live = seed_rooted_location(cp, f.root_id, "movie.mkv").await;
            let lease = acquire_scan_lease(&f, walk.ticket_id.unwrap(), Duration::seconds(5)).await;
            let start = start_input(&f, session, "leased-full");
            let original = cp.start_scan_session(start.clone()).await.unwrap();
            match loss {
                "expired" => f.clock.advance(Duration::seconds(5)),
                "failed" => {
                    cp.fail_lease(
                        lease.id,
                        "lost route".into(),
                        voom_core::FailureClass::WorkerTimeout,
                        cp.clock().now(),
                    )
                    .await
                    .unwrap();
                }
                "incarnation" => {
                    sqlx::query("UPDATE workers SET node_incarnation_id=NULL WHERE id=?")
                        .bind(i64::try_from(lease.worker_id.0).unwrap())
                        .execute(cp.pool_for_test())
                        .await
                        .unwrap();
                }
                _ => {
                    let other = seed_other_scan_incarnation(cp).await;
                    sqlx::query("UPDATE workers SET node_incarnation_id=?, node_id=(SELECT node_id FROM node_incarnations WHERE incarnation_id=?) WHERE id=?")
                        .bind(&other).bind(&other).bind(i64::try_from(lease.worker_id.0).unwrap())
                        .execute(cp.pool_for_test()).await.unwrap();
                }
            }
            // Before the next recovery pass the session is still running.
            // Exact replay is historical, but no fresh report can publish.
            assert_eq!(cp.start_scan_session(start).await.unwrap(), original);
            let complete = complete_input(&f, session, "late-empty", None, 0);
            let result = cp.complete_scan_session(complete).await;
            assert!(
                matches!(result, Err(voom_core::VoomError::Conflict(_))),
                "{loss}: {result:?}"
            );
            let batch = batch_of(
                &f,
                session,
                0,
                "late-batch",
                vec![seen("other.mkv", 'b', Some("film"))],
            );
            let result = cp.accept_scan_observation_batch(batch).await;
            assert!(
                matches!(result, Err(voom_core::VoomError::Conflict(_))),
                "{loss}: {result:?}"
            );
            let result = cp
                .fail_scan_session(fail_input(&f, session, "late-failure"))
                .await;
            assert!(
                matches!(result, Err(voom_core::VoomError::Conflict(_))),
                "{loss}: {result:?}"
            );
            let after = cp.scan_request(walk.request_id).await.unwrap();
            assert_eq!(after.status, voom_core::ScanRequestStatus::Running);
            assert_eq!(after.observation_count, 0);
            assert!(location_retirement(cp, live).await.0.is_none());
        }
    }

    #[tokio::test]
    async fn verification_history_queued_full_requires_canonical_filters_before_retirement() {
        let f = fixture().await;
        let cp = &f.cp;
        let walk = queued_walk(&f, false).await;
        let session = walk.scan_session_id.unwrap();
        let live = seed_rooted_location(cp, f.root_id, "movie.mkv").await;
        acquire_scan_lease(&f, walk.ticket_id.unwrap(), Duration::seconds(5)).await;
        let ticket = i64::try_from(walk.ticket_id.unwrap().0).unwrap();
        let filters = |json: &'static str| async move {
            sqlx::query("UPDATE tickets SET payload=json_set(payload,'$.rendered_payload.extension_allowlist',json(?)) WHERE id=?")
                .bind(json)
                .bind(ticket)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        };
        let start = || cp.start_scan_session(start_input(&f, session, "full-start"));
        // Malformed storage must roll back the owner key for repair.
        filters("null").await;
        let error = start().await.unwrap_err();
        assert!(
            matches!(error, voom_core::VoomError::Database { .. }),
            "{error}"
        );
        assert_eq!(replay_rows_for_key(cp, "full-start").await, 0);
        filters(r#"["mp4"]"#).await;
        let error = cp
            .start_scan_session(start_input(&f, session, "wrong-filter"))
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::Conflict);
        filters("[]").await;
        let started = start().await.unwrap();
        let successes = event_count(cp, EventKind::ScanSessionSucceeded).await;
        // A well-formed but stale filter is a replayable conflict. It cannot
        // turn a live file omitted by the walk into confirmed absence.
        filters(r#"["mp4"]"#).await;
        assert_eq!(start().await.unwrap(), started);
        let batch = batch_of(
            &f,
            session,
            0,
            "full-batch",
            vec![seen("other.mp4", 'b', Some("film"))],
        );
        assert_eq!(
            cp.accept_scan_observation_batch(batch)
                .await
                .unwrap_err()
                .error_code(),
            ErrorCode::Conflict
        );
        assert_eq!(observation_count(cp, session).await, 0);
        let complete =
            || cp.complete_scan_session(complete_input(&f, session, "full-done", None, 0));
        assert_eq!(
            complete().await.unwrap_err().error_code(),
            ErrorCode::Conflict
        );
        filters("[]").await;
        assert_eq!(
            complete().await.unwrap_err().error_code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            cp.scan_request(walk.request_id).await.unwrap().status,
            voom_core::ScanRequestStatus::Running
        );
        assert_eq!(
            event_count(cp, EventKind::ScanSessionSucceeded).await,
            successes
        );
        assert!(location_retirement(cp, live).await.0.is_none());
    }

    #[tokio::test]
    async fn verification_queue_cancel_after_batch_fences_the_lease_and_retains_proof() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a"], vec![keyed_group()]).await;
        let entry = cp.inventory_page(f.root_id, None, 1).await.unwrap()[0].id;
        let (session, lease) = select_entry(&f, entry).await;
        let id = voom_core::ScanRequestId(u64::try_from(request_state(&f, entry).await.0).unwrap());
        cp.accept_scan_observation_batch(batch_of(
            &f,
            session,
            0,
            "accepted",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("film")),
                "a.srt",
                '5',
            )],
        ))
        .await
        .unwrap();
        let ScanRunOutcome::Requested(duplicate) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("expected the running attempt")
        };
        assert_eq!(duplicate.request_id, Some(id));
        assert_eq!(duplicate.scan_session_id, session);
        assert_eq!(duplicate.ticket_id, lease.ticket_id);
        assert_eq!(duplicate.status, voom_core::ScanRequestStatus::Running);
        let before = published(cp).await;
        assert!(!before.is_empty());
        let result = cp.cancel_scan_request(id).await.unwrap();
        assert_eq!(result.observation_count, 1);
        assert_eq!(result.status, voom_core::ScanRequestStatus::Cancelled);
        let events = event_count(cp, EventKind::ScanRequestChanged).await;
        cp.cancel_scan_request(id).await.unwrap();
        assert_eq!(events, event_count(cp, EventKind::ScanRequestChanged).await);
        assert!(cp.release_lease(lease.id, json!({}), T0).await.is_err());
        assert!(
            cp.complete_scan_session(complete_input(&f, session, "late-complete", Some(0), 1))
                .await
                .is_err()
        );
        cp.remote_recover(T0).await.unwrap();
        assert_eq!(published(cp).await, before);
        assert_eq!(request_state(&f, entry).await.2, 1);

        // Cancellation before admission is valid, but a lost attempt must
        // never hide the published observation on status or repeat cancel.
        sqlx::query("DELETE FROM scan_request_attempts WHERE request_id=?")
            .bind(i64::try_from(id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        for result in [cp.scan_request(id).await, cp.cancel_scan_request(id).await] {
            assert!(
                matches!(result, Err(voom_core::VoomError::Database { .. })),
                "{result:?}"
            );
        }
        assert_eq!(published(cp).await, before);
        assert_eq!(event_count(cp, EventKind::ScanRequestChanged).await, events);
    }

    #[tokio::test]
    async fn verification_queue_walk_cannot_erase_a_corrupt_dependency_behind_the_head() {
        let f = fixture().await;
        let cp = &f.cp;
        publish_inventory(&f, &["a", "b", "c"], vec![]).await;
        let other = create_root(cp, f.node_id, "other-walk").await;
        let wrong = cp.request_scan_session(other, 30).await.unwrap().id;
        cp.start_scan_session(start_input(&f, wrong, "other-start"))
            .await
            .unwrap();
        cp.complete_scan_session(complete_input(&f, wrong, "other-done", None, 0))
            .await
            .unwrap();
        let entries = cp.inventory_page(f.root_id, None, 3).await.unwrap();
        let (active, _) = select_entry(&f, entries[0].id).await;
        for item in &entries[1..] {
            assert!(cp.request_inventory_verification(item.id, 30).await.is_ok());
        }
        cp.cancel_scan_session(active, ScanTerminalReason::new("release").unwrap())
            .await
            .unwrap();
        let id = request_state(&f, entries[2].id).await.0;
        let dependency = || {
            sqlx::query_scalar::<_, i64>("SELECT walk_id FROM scan_requests WHERE id=?")
                .bind(id)
                .fetch_one(cp.pool_for_test())
        };
        let wrong = i64::try_from(wrong.0).unwrap();
        sqlx::query("UPDATE scan_requests SET walk_id=? WHERE id=?")
            .bind(wrong)
            .bind(id)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let before = session_count(cp).await;
        let tickets = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tickets")
                .fetch_one(cp.pool_for_test())
        };
        let prior = tickets().await.unwrap();
        assert!(matches!(
            cp.request_scan_run(f.root_id, 30).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(dependency().await.unwrap(), wrong);
        assert_eq!(session_count(cp).await, before);
        assert_eq!(tickets().await.unwrap(), prior);
        sqlx::query("UPDATE scan_requests SET walk_id=NULL WHERE id=?")
            .bind(id)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let ScanRunOutcome::Requested(walk) = cp.request_scan_run(f.root_id, 30).await.unwrap()
        else {
            panic!("a repaired queue should allow traversal");
        };
        assert_eq!(
            dependency().await.unwrap(),
            i64::try_from(walk.scan_session_id.0).unwrap()
        );
    }

    async fn select_group(fixture: &Fixture) -> (ScanSessionId, Lease) {
        let cp = &fixture.cp;
        let entry = cp
            .inventory_page(fixture.root_id, None, 1)
            .await
            .unwrap()
            .remove(0);
        select_entry(fixture, entry.id).await
    }

    async fn select_entry(
        fixture: &Fixture,
        entry: voom_core::InventoryEntryId,
    ) -> (ScanSessionId, Lease) {
        let cp = &fixture.cp;
        let ScanRunOutcome::Requested(run) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            unreachable!()
        };
        let id = run.scan_session_id;
        let lease = acquire_scan_lease(fixture, run.ticket_id, Duration::seconds(5)).await;
        let start = start_input(fixture, id, &format!("verify-{id}"));
        let result = cp
            .start_scoped_scan_session(start.clone(), Some(lease.id))
            .await
            .unwrap();
        assert_eq!(
            result,
            cp.start_scoped_scan_session(start, Some(lease.id))
                .await
                .unwrap()
        );
        (id, lease)
    }

    #[tokio::test]
    async fn verification_selection_rejects_a_link_to_another_primary() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let revision = publish_inventory(&fixture, &["a", "b"], vec![keyed_group()]).await;
        let entries = cp.inventory_page(fixture.root_id, None, 2).await.unwrap();
        let (other, lease) = select_entry(&fixture, entries[1].id).await;
        cp.fail_scan_session(fail_input(&fixture, other, "stop-other"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        let (id, lease) = select_group(&fixture).await;
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "film",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("film")),
                "a.srt",
                '5',
            )],
        ))
        .await
        .unwrap();

        // Either movie satisfies the foreign key. Only a.mkv matches the session.
        let start = start_input(&fixture, id, &format!("verify-{id}"));
        for path in ["b.mkv", "a.mkv"] {
            sqlx::query("UPDATE verification_membership SET primary_locator=? WHERE session_id=?")
                .bind(path)
                .bind(i64::try_from(id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let listed = cp.inventory_page(fixture.root_id, None, 2).await;
            let replay = cp
                .start_scoped_scan_session(start.clone(), Some(lease.id))
                .await;
            if path == "b.mkv" {
                assert!(matches!(listed, Err(voom_core::VoomError::Database { .. })));
                assert!(matches!(replay, Err(voom_core::VoomError::Database { .. })));
            } else {
                assert_eq!(listed.unwrap()[0].membership_session_id, Some(revision));
                assert!(replay.unwrap().membership.is_some());
            }
        }
    }

    #[tokio::test]
    async fn verification_selection_survives_failure_before_the_first_batch() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let revision = publish_inventory(&fixture, &["a", "b"], vec![keyed_group()]).await;
        let entries = cp.inventory_page(fixture.root_id, None, 2).await.unwrap();
        let (id, lease) = select_group(&fixture).await;
        cp.fail_scan_session(fail_input(&fixture, id, "before-batch"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        assert_eq!(
            cp.inventory_page(fixture.root_id, None, 1).await.unwrap()[0].last_session_id,
            revision
        );

        // The failed attempt still records the original assignment for a.mkv.
        sqlx::query("UPDATE inventory_groups SET sidecars_json='[]' WHERE primary_locator='a.mkv'")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let before = lifecycle_snapshot(&fixture, id).await;
        let sessions = session_count(cp).await;
        assert!(matches!(
            cp.request_inventory_verification(entries[0].id, 30).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(session_count(cp).await, sessions);
        assert_lifecycle_unchanged(&fixture, id, &before).await;

        // Another primary has its own assignment even under the same inventory.
        let (other, lease) = select_entry(&fixture, entries[1].id).await;
        cp.fail_scan_session(fail_input(&fixture, other, "other"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        sqlx::query("UPDATE inventory_groups SET sidecars_json=? WHERE primary_locator='a.mkv'")
            .bind(serde_json::to_string(&keyed_group().sidecars).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let (retry, lease) = select_group(&fixture).await;
        cp.fail_scan_session(fail_input(&fixture, retry, "retry"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();

        let next = publish_inventory(&fixture, &["a", "b"], vec![]).await;
        assert_ne!(revision, next);
        select_group(&fixture).await;
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM verification_groups), count(*) FROM verification_membership"
        ).fetch_one(cp.pool_for_test()).await.unwrap();
        assert_eq!(counts, (3, 4));
    }

    #[tokio::test]
    async fn verification_selection_rolls_back_with_its_first_ticket() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let id = publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let entry = cp
            .inventory_page(fixture.root_id, None, 1)
            .await
            .unwrap()
            .remove(0);
        let before = lifecycle_snapshot(&fixture, id).await;
        let sessions = session_count(cp).await;
        sqlx::query(
            "CREATE TRIGGER stop_attempt BEFORE INSERT ON verification_membership
            BEGIN SELECT RAISE(ABORT, 'stop after group insert'); END",
        )
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        assert!(matches!(
            cp.request_inventory_verification(entry.id, 30).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(session_count(cp).await, sessions);
        assert_lifecycle_unchanged(&fixture, id, &before).await;
        let groups: i64 = sqlx::query_scalar("SELECT count(*) FROM verification_groups")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(groups, 0);
    }

    #[tokio::test]
    async fn repeat_verification_respects_the_indexed_pin_until_reinventory() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let first = publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let (id, lease) = select_group(&fixture).await;
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "first-film",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("film")),
                "a.srt",
                '5',
            )],
        ))
        .await
        .unwrap();
        cp.complete_scan_session(complete_input(&fixture, id, "first-done", Some(0), 1))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();

        let entry = cp
            .inventory_page(fixture.root_id, None, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(entry.last_session_id, id);
        assert_eq!(entry.membership_session_id, Some(first));
        let before = lifecycle_snapshot(&fixture, id).await;
        let sessions = session_count(cp).await;
        // Empty is a valid group, but disagrees with this revision's prior verification.
        sqlx::query("UPDATE inventory_groups SET sidecars_json='[]'")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(matches!(
            cp.request_inventory_verification(entry.id, 30).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert_eq!(session_count(cp).await, sessions);
        assert_lifecycle_unchanged(&fixture, id, &before).await;

        sqlx::query("UPDATE inventory_groups SET sidecars_json=?")
            .bind(serde_json::to_string(&keyed_group().sidecars).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let (repeat, lease) = select_group(&fixture).await;
        cp.fail_scan_session(fail_input(&fixture, repeat, "stop-repeat"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();

        let next = publish_inventory(&fixture, &["a"], vec![]).await;
        let ScanRunOutcome::Requested(run) = cp
            .request_inventory_verification(entry.id, 30)
            .await
            .unwrap()
        else {
            panic!("expected a new verification")
        };
        assert_eq!(run.membership_session_id, Some(next));
    }

    #[tokio::test]
    async fn verification_binding_cannot_authorize_root_reconciliation() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let other = seed_rooted_location(cp, fixture.root_id, "other.mkv").await;
        publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let (id, _) = select_group(&fixture).await;
        cp.accept_scan_observation_batch(batch_of(
            &fixture,
            id,
            0,
            "one",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("film")),
                "a.srt",
                '5',
            )],
        ))
        .await
        .unwrap();
        let before = reconciliation_pointer(cp, fixture.root_id).await;
        let done = complete_input(&fixture, id, "one-done", Some(0), 1);
        for scope in ["full", "inventory"] {
            sqlx::query("UPDATE scan_sessions SET scope=?,target_locator=NULL WHERE id=?")
                .bind(scope)
                .bind(i64::try_from(id.0).unwrap())
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            let result = cp.complete_scan_session(done.clone()).await;
            assert!(location_retirement(cp, other).await.0.is_none());
            assert_eq!(reconciliation_pointer(cp, fixture.root_id).await, before);
            assert!(matches!(result, Err(voom_core::VoomError::Database { .. })));
            assert_eq!(replay_rows_for_key(cp, "one-done").await, 0);
        }
    }

    #[tokio::test]
    async fn verification_binding_checks_historical_start_membership() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let (id, lease) = select_group(&fixture).await;
        let start = start_input(&fixture, id, &format!("verify-{id}"));
        let original = cp
            .start_scoped_scan_session(start.clone(), Some(lease.id))
            .await
            .unwrap();
        cp.fail_scan_session(fail_input(&fixture, id, "end"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        publish_inventory(&fixture, &["a"], vec![]).await;
        fixture.clock.advance(Duration::seconds(6));
        let retry = || cp.start_scoped_scan_session(start.clone(), Some(lease.id));
        assert_eq!(retry().await.unwrap(), original);
        let mut changed = original.clone();
        changed.membership.as_mut().unwrap().sidecars[0].provider_relative_locator =
            ProviderRelativeLocator::new("B/a.srt".to_owned()).unwrap();
        changed.membership.as_ref().unwrap().validate().unwrap();
        let mut stripped = original.clone();
        stripped.membership = None;
        for saved in [changed, stripped, original.clone()] {
            let data = serde_json::to_value(&saved).unwrap();
            let stored = serde_json::to_string(&RemoteMutationReplay::Ok { data }).unwrap();
            sqlx::query(
                "UPDATE remote_idempotency_keys SET response_json=? WHERE idempotency_key LIKE ?",
            )
            .bind(&stored)
            .bind(format!("%:verify-{id}"))
            .execute(cp.pool_for_test())
            .await
            .unwrap();
            if saved == original {
                assert_eq!(retry().await.unwrap(), original);
            } else {
                assert!(matches!(
                    retry().await,
                    Err(voom_core::VoomError::Database { .. })
                ));
                let after: String = sqlx::query_scalar(
                    "SELECT response_json FROM remote_idempotency_keys WHERE idempotency_key LIKE ?",
                ).bind(format!("%:verify-{id}")).fetch_one(cp.pool_for_test()).await.unwrap();
                assert_eq!(after, stored);
            }
        }
    }

    #[tokio::test]
    async fn legacy_verification_cannot_restore_membership_after_a_full_sighting() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let revision = publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let movie = || keyed("a.mkv", 'a', Some("film"));
        whole_scan(&fixture, vec![movie()]).await;
        // Protocol 23 could then verify with a tree walk, leaving a published
        // batch but no verification_membership row after upgrade.
        scan(&fixture, vec![movie()]).await;
        sqlx::query(
            "UPDATE scan_sessions SET scope='verify', target_locator='a.mkv'
             WHERE id=(SELECT last_session_id FROM inventory_entries)",
        )
        .execute(cp.pool_for_test())
        .await
        .unwrap();
        let entry = cp
            .inventory_page(fixture.root_id, None, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(membership(cp).await, [Some(revision)]);
        assert_eq!(entry.membership_session_id, None);
        assert!(matches!(
            cp.request_inventory_verification(entry.id, 30).await,
            Err(voom_core::VoomError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn wrong_scope_membership_is_corruption_even_when_selection_is_stale() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        whole_scan(&fixture, vec![keyed("a.mkv", 'a', Some("film"))]).await;
        let entry = cp
            .inventory_page(fixture.root_id, None, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(entry.membership_session_id, None);
        sqlx::query("UPDATE inventory_entries SET membership_session_id=last_session_id")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(matches!(
            cp.request_inventory_verification(entry.id, 30).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        assert!(matches!(
            cp.inventory_page(fixture.root_id, None, 1).await,
            Err(voom_core::VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn interrupted_reinventory_cannot_leave_an_older_group_selectable() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let revision = publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let (walk, lease) = start_reinventory(&fixture).await;
        cp.fail_scan_session(fail_input(&fixture, walk, "interrupted"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        let entry = cp
            .inventory_page(fixture.root_id, None, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(membership(cp).await, [Some(revision)]);
        assert_eq!(entry.membership_session_id, None);
        assert!(matches!(
            cp.request_inventory_verification(entry.id, 30).await,
            Err(voom_core::VoomError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn verification_requires_current_members_and_original_lease() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let revision = publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let (id, _lease) = select_group(&fixture).await;
        let observation = || with_sidecar(keyed("a.mkv", 'a', Some("right")), "a.srt", '5');
        let submit = |key: &str, o| batch_of(&fixture, id, 0, key, vec![o]);
        let mut unkeyed = observation();
        unkeyed.evidence.as_mut().unwrap().file_key = None;
        for (key, wrong) in [
            ("unkeyed", unkeyed),
            ("omitted", keyed("a.mkv", 'a', Some("missing"))),
            ("extra", with_sidecar(observation(), "extra.srt", '6')),
            (
                "different",
                with_sidecar(keyed("a.mkv", 'a', Some("wrong")), "other.srt", '6'),
            ),
        ] {
            assert!(matches!(
                cp.accept_scan_observation_batch(submit(key, wrong)).await,
                Err(voom_core::VoomError::Conflict(_))
            ));
        }
        let input = submit("fresh", observation());
        let restore = serde_json::to_string(&keyed_group().sidecars).unwrap();
        for change in ["provider_object_identity", "modified_at"] {
            sqlx::query("UPDATE inventory_groups SET sidecars_json=json_set(sidecars_json,?,?)")
                .bind(format!("$[0].{change}"))
                .bind("2026-12-28T00:00:00Z")
                .execute(cp.pool_for_test())
                .await
                .unwrap();
            assert!(matches!(
                cp.accept_scan_observation_batch(input.clone()).await,
                Err(voom_core::VoomError::Database { .. })
            ));
            sqlx::query("UPDATE inventory_groups SET sidecars_json=?")
                .bind(&restore)
                .execute(cp.pool_for_test())
                .await
                .unwrap();
        }
        let ticket: i64 = sqlx::query_scalar("SELECT ticket_id FROM verification_membership")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("UPDATE verification_membership SET ticket_id=(SELECT min(id) FROM tickets)")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert!(matches!(
            cp.accept_scan_observation_batch(input.clone()).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        sqlx::query("UPDATE verification_membership SET ticket_id=?")
            .bind(ticket)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        sqlx::query("UPDATE inventory_entries SET membership_session_id=NULL")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        // A lost reference is catalog damage. It must not record a
        // durable rejection for an otherwise valid submission.
        assert!(matches!(
            cp.accept_scan_observation_batch(input.clone()).await,
            Err(voom_core::VoomError::Database { .. })
        ));
        // A retained group excluded by missing status is a domain conflict.
        // The same submission must replay it even after eligibility returns.
        sqlx::query("UPDATE inventory_entries SET membership_session_id=?,missing=1")
            .bind(i64::try_from(revision.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let refused = cp
            .accept_scan_observation_batch(input.clone())
            .await
            .unwrap_err();
        assert!(matches!(refused, voom_core::VoomError::Conflict(_)));
        sqlx::query("UPDATE inventory_entries SET missing=0")
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(
            cp.accept_scan_observation_batch(input)
                .await
                .unwrap_err()
                .to_string(),
            refused.to_string()
        );
        fixture.clock.advance(Duration::seconds(6));
        assert!(matches!(
            cp.accept_scan_observation_batch(submit("expired", observation()))
                .await,
            Err(voom_core::VoomError::Conflict(_))
        ));
        assert!(published(cp).await.is_empty());
        assert!(marks(cp, id).await.is_empty());
    }

    #[tokio::test]
    async fn verification_rejects_a_late_batch_but_keeps_its_revision() {
        let fixture = fixture().await;
        let cp = &fixture.cp;
        let first = publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
        let (id, lease) = select_group(&fixture).await;
        let late = batch_of(
            &fixture,
            id,
            0,
            "late",
            vec![with_sidecar(
                keyed("a.mkv", 'a', Some("late")),
                "a.srt",
                '5',
            )],
        );
        cp.fail_scan_session(fail_input(&fixture, id, "failed"))
            .await
            .unwrap();
        cp.release_lease(lease.id, json!({}), cp.clock().now())
            .await
            .unwrap();
        let next = publish_inventory(&fixture, &["a"], vec![]).await;
        assert_eq!(membership(cp).await, [Some(next)]);
        assert!(matches!(
            cp.accept_scan_observation_batch(late).await,
            Err(voom_core::VoomError::Conflict(_))
        ));
        let pin: (i64, i64) = sqlx::query_as(
            "SELECT inventory_session_id,lease_id FROM verification_membership WHERE session_id=?",
        )
        .bind(i64::try_from(id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(
            pin,
            (
                i64::try_from(first.0).unwrap(),
                i64::try_from(lease.id.0).unwrap()
            )
        );
        assert!(published(cp).await.is_empty());
    }

    #[tokio::test]
    async fn verification_does_not_mark_a_partially_published_bundle_verified() {
        for protected in [1, 2] {
            let fixture = fixture().await;
            let cp = &fixture.cp;
            let file =
                |main, sidecar| with_sidecar(keyed("a.mkv", main, Some("film")), "a.srt", sidecar);
            scan(&fixture, vec![file('a', '5')]).await;
            let before = files(cp).await;
            seed_completion_artifact_intent(&fixture, protected, "pending").await;
            publish_inventory(&fixture, &["a"], vec![keyed_group()]).await;
            let (id, _lease) = select_group(&fixture).await;
            let input = batch_of(
                &fixture,
                id,
                0,
                "replacement",
                vec![file(if protected == 1 { 'b' } else { 'a' }, '6')],
            );
            for _ in 0..2 {
                assert!(matches!(
                    cp.accept_scan_observation_batch(input.clone()).await,
                    Err(voom_core::VoomError::Conflict(_))
                ));
                assert_eq!(files(cp).await, before);
                assert!(marks(cp, id).await.is_empty());
                sqlx::query("DELETE FROM artifact_commit_intents")
                    .execute(cp.pool_for_test())
                    .await
                    .unwrap();
            }
        }
    }

    async fn verify_single_sighting(
        fixture: &Fixture,
        entry: voom_core::InventoryEntryId,
        old: u64,
        inventory: ScanSessionId,
    ) {
        let cp = &fixture.cp;
        let crate::scan::ScanRunOutcome::Requested(request) =
            cp.request_inventory_verification(entry, 30).await.unwrap()
        else {
            panic!("blocked")
        };
        let id = request.scan_session_id;
        assert!(
            cp.start_scan_session(start_input(fixture, id, "no-lease"))
                .await
                .is_err()
        );
        let lease = acquire_scan_lease(fixture, request.ticket_id, Duration::seconds(60)).await;
        cp.start_scoped_scan_session(start_input(fixture, id, "verify-start"), Some(lease.id))
            .await
            .unwrap();
        assert!(
            cp.accept_scan_observation_batch(batch_of(
                fixture,
                id,
                0,
                "wrong-file",
                vec![seen("other.mkv", 'b', Some("wrong"))]
            ))
            .await
            .is_err()
        );
        cp.accept_scan_observation_batch(batch_of(
            fixture,
            id,
            0,
            "right-file",
            vec![keyed("new.mkv", 'a', Some("right"))],
        ))
        .await
        .unwrap();
        cp.complete_scan_session(complete_input(fixture, id, "verify-done", Some(0), 1))
            .await
            .unwrap();
        assert!(location_retirement(cp, old).await.0.is_none());
        assert!(reconciliation_pointer(cp, fixture.root_id).await.is_none());
        let after = cp.inventory_page(fixture.root_id, None, 10).await.unwrap();
        assert_eq!(entry, after[0].id);
        assert!(after[0].verified_at.is_some());
        assert_eq!(membership(cp).await, [Some(inventory)]);
        assert_eq!(published(cp).await.len(), 1);
    }

    #[tokio::test]
    async fn batch_publication_presence_without_identity() {
        let fixture = fixture().await;
        let known = seed_rooted_location(&fixture.cp, fixture.root_id, "known.mkv").await;
        let session = running_session(&fixture, 30).await.id;

        let outcome = fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                0,
                "presence",
                vec![seen("known.mkv", 'a', None), seen("never.mkv", 'b', None)],
            ))
            .await
            .unwrap();

        assert_eq!(outcome.accepted_observation_count, 2);
        assert_eq!(marks(&fixture.cp, session).await, [1]);
        let completed = fixture
            .cp
            .complete_scan_session(complete_input(&fixture, session, "done", Some(0), 2))
            .await
            .unwrap();
        assert_eq!(completed.retired_location_count, 0);
        assert!(published(&fixture.cp).await.is_empty());
        assert!(location_retirement(&fixture.cp, known).await.0.is_none());
        assert_eq!(live_locators(&fixture.cp).await, ["known.mkv"]);
    }

    #[tokio::test]
    async fn mixed_batch_publication_completes_only_unmarked() {
        let fixture = fixture().await;
        let present = seed_rooted_location(&fixture.cp, fixture.root_id, "present.mkv").await;
        let absent = seed_rooted_location(&fixture.cp, fixture.root_id, "absent.mkv").await;
        let session = running_session(&fixture, 30).await.id;
        accept_legacy_batch(
            &fixture,
            batch_of(
                &fixture,
                session,
                0,
                "old-0",
                vec![
                    seen("a.mkv", 'a', Some("a0")),
                    seen("present.mkv", 'p', None),
                    seen("b.mkv", 'b', Some("b0")),
                ],
            ),
        )
        .await;
        fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                1,
                "new-1",
                vec![seen("c.mkv", 'c', Some("c1"))],
            ))
            .await
            .unwrap();
        accept_legacy_batch(
            &fixture,
            batch_of(
                &fixture,
                session,
                2,
                "old-2",
                vec![seen("d.mkv", 'd', Some("d2"))],
            ),
        )
        .await;
        assert_eq!(marks(&fixture.cp, session).await, [0, 1, 0]);
        assert_eq!(published(&fixture.cp).await, ["c1"]);
        let early = refresh_history(&fixture.cp).await;

        let input = complete_input(&fixture, session, "done", Some(2), 5);
        let outcome = fixture
            .cp
            .complete_scan_session(input.clone())
            .await
            .unwrap();
        assert_eq!(
            fixture.cp.complete_scan_session(input).await.unwrap(),
            outcome
        );

        assert_eq!(published(&fixture.cp).await, ["c1", "a0", "b0", "d2"]);
        assert_eq!(refresh_history(&fixture.cp).await[0], early[0]);
        assert_eq!(
            event_count(&fixture.cp, EventKind::MediaSnapshotRecorded).await,
            4
        );
        assert_eq!(outcome.retired_location_count, 1);
        assert_eq!(
            location_retirement(&fixture.cp, absent).await.2,
            Some(session)
        );
        assert!(location_retirement(&fixture.cp, present).await.0.is_none());
        assert_eq!(marks(&fixture.cp, session).await, [0, 1, 0]);
    }

    #[tokio::test]
    async fn batch_publication_validates_marked_rows_before_watermark() {
        for corrupt in [
            // Well-formed JSON whose digest is structurally invalid.
            "json_set(evidence_json, '$.content_hash', 'blake3:short')",
            "'{}'",
        ] {
            let fixture = fixture().await;
            let absent = seed_rooted_location(&fixture.cp, fixture.root_id, "absent.mkv").await;
            let session = running_session(&fixture, 30).await.id;
            accept_legacy_batch(
                &fixture,
                batch_of(
                    &fixture,
                    session,
                    0,
                    "old",
                    vec![seen("a.mkv", 'a', Some("a0"))],
                ),
            )
            .await;
            fixture
                .cp
                .accept_scan_observation_batch(batch_of(
                    &fixture,
                    session,
                    1,
                    "new",
                    vec![seen("b.mkv", 'b', Some("b1"))],
                ))
                .await
                .unwrap();
            let pool = fixture.cp.pool_for_test();
            let good: String = sqlx::query_scalar(
                "SELECT evidence_json FROM scan_observations WHERE batch_sequence = 1",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            sqlx::query(&format!(
                "UPDATE scan_observations SET evidence_json = {corrupt} WHERE batch_sequence = 1"
            ))
            .execute(pool)
            .await
            .unwrap();
            let wrong = complete_input(&fixture, session, "wrong-count", Some(1), 9);

            let error = fixture
                .cp
                .complete_scan_session(wrong.clone())
                .await
                .unwrap_err();

            assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{corrupt}");
            assert!(
                error
                    .to_string()
                    .contains("scan_observations.evidence_json"),
                "unexpected: {error}"
            );
            assert_eq!(replay_rows_for_key(&fixture.cp, "wrong-count").await, 0);
            assert_eq!(published(&fixture.cp).await, ["b1"]);
            assert!(location_retirement(&fixture.cp, absent).await.0.is_none());
            assert_eq!(
                reconciliation_pointer(&fixture.cp, fixture.root_id).await,
                None
            );

            sqlx::query("UPDATE scan_observations SET evidence_json = ? WHERE batch_sequence = 1")
                .bind(good)
                .execute(pool)
                .await
                .unwrap();
            let error = fixture.cp.complete_scan_session(wrong).await.unwrap_err();
            assert_eq!(error.error_code(), ErrorCode::Conflict);
            assert_eq!(published(&fixture.cp).await, ["b1"]);
            fixture
                .cp
                .complete_scan_session(complete_input(&fixture, session, "right", Some(1), 2))
                .await
                .unwrap();
            assert_eq!(published(&fixture.cp).await, ["b1", "a0"]);
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Ending {
        Failed,
        Cancelled,
        Expired,
        Fenced,
    }

    #[tokio::test]
    async fn batch_publication_survives_terminal_transition() {
        for ending in [
            Ending::Failed,
            Ending::Cancelled,
            Ending::Expired,
            Ending::Fenced,
        ] {
            let fixture = fixture().await;
            let earlier = refresh_completion(&fixture, 0).await;
            let pointer = i64::try_from(earlier.scan_session_id.0).unwrap();
            fixture.cp.complete_scan_session(earlier).await.unwrap();
            let requested = fixture
                .cp
                .request_scan_session(fixture.root_id, 10)
                .await
                .unwrap()
                .id;
            fixture
                .cp
                .start_scan_session(start_input(&fixture, requested, "start-partial"))
                .await
                .unwrap();
            let accepted = batch_of(
                &fixture,
                requested,
                0,
                "partial",
                vec![seen("a.mkv", 'a', Some("a0"))],
            );
            let outcome = fixture
                .cp
                .accept_scan_observation_batch(accepted.clone())
                .await
                .unwrap();
            let history = refresh_history(&fixture.cp).await;
            assert_eq!(history.len(), 2, "{ending:?}");

            end_scan(&fixture, requested, ending).await;
            let late = fixture
                .cp
                .accept_scan_observation_batch(batch_of(
                    &fixture,
                    requested,
                    1,
                    "late",
                    vec![seen("late.mkv", 'c', Some("late"))],
                ))
                .await
                .unwrap_err();
            assert_eq!(late.error_code(), ErrorCode::Conflict, "{ending:?}");
            assert_eq!(
                fixture
                    .cp
                    .accept_scan_observation_batch(accepted)
                    .await
                    .unwrap(),
                outcome,
                "{ending:?}"
            );

            // A restarted control plane reads the same facts from the file.
            let url = format!("sqlite://{}", fixture.database.path().display());
            let reopened = voom_store::connect(&url).await.unwrap();
            let after: Vec<(i64, i64, String)> = sqlx::query_as(
                "SELECT id, file_version_id, payload FROM media_snapshots ORDER BY id ASC",
            )
            .fetch_all(&reopened)
            .await
            .unwrap();
            assert_eq!(after, history, "{ending:?}");
            assert_eq!(
                live_locators(&fixture.cp).await,
                ["a.mkv", "legacy.mp4"],
                "{ending:?}"
            );
            assert_eq!(
                reconciliation_pointer(&fixture.cp, fixture.root_id).await,
                Some(pointer),
                "{ending:?}"
            );
        }
    }

    async fn end_scan(fixture: &Fixture, session: ScanSessionId, ending: Ending) {
        match ending {
            Ending::Failed => {
                fixture
                    .cp
                    .fail_scan_session(fail_input(fixture, session, "partial-failed"))
                    .await
                    .unwrap();
            }
            Ending::Cancelled => {
                fixture
                    .cp
                    .cancel_scan_session(session, ScanTerminalReason::new("stopped").unwrap())
                    .await
                    .unwrap();
            }
            Ending::Expired => fixture.clock.advance(Duration::seconds(10)),
            Ending::Fenced => {
                sqlx::query("UPDATE library_roots SET root_epoch = root_epoch + 1 WHERE id = ?")
                    .bind(i64::try_from(fixture.root_id.0).unwrap())
                    .execute(fixture.cp.pool_for_test())
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn commit_lock_keeps_accepted_facts_and_retries_legacy_ones() {
        let fixture = fixture().await;
        let locked = seed_rooted_location(&fixture.cp, fixture.root_id, "locked.mkv").await;
        let session = running_session(&fixture, 30).await.id;
        accept_legacy_batch(
            &fixture,
            batch_of(
                &fixture,
                session,
                0,
                "old",
                vec![seen("a.mkv", 'a', Some("a0"))],
            ),
        )
        .await;
        fixture
            .cp
            .accept_scan_observation_batch(batch_of(
                &fixture,
                session,
                1,
                "new",
                vec![seen("b.mkv", 'b', Some("b1"))],
            ))
            .await
            .unwrap();
        let intent = seed_completion_artifact_intent(&fixture, locked, "pending").await;
        let input = complete_input(&fixture, session, "locked", Some(1), 2);

        let error = fixture
            .cp
            .complete_scan_session(input.clone())
            .await
            .unwrap_err();

        assert_eq!(error.error_code(), ErrorCode::Conflict);
        assert_eq!(published(&fixture.cp).await, ["b1"]);
        assert_eq!(replay_rows_for_key(&fixture.cp, "locked").await, 0);

        sqlx::query("DELETE FROM artifact_commit_intents WHERE id = ?")
            .bind(intent)
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
        let outcome = fixture.cp.complete_scan_session(input).await.unwrap();
        assert_eq!(outcome.retired_location_count, 1);
        assert_eq!(published(&fixture.cp).await, ["b1", "a0"]);
    }
}

#[tokio::test]
async fn inventory_cannot_bypass_the_ticket_by_starting_without_a_lease() {
    let fixture = fixture().await;
    let cp = &fixture.cp;
    let ScanRunOutcome::Requested(run) = cp.request_inventory(fixture.root_id, 30).await.unwrap()
    else {
        unreachable!()
    };
    let request = start_input(&fixture, run.scan_session_id, "unbound");
    let error = cp.start_scan_session(request.clone()).await.unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert_eq!(
        cp.start_scan_session(request)
            .await
            .unwrap_err()
            .to_string(),
        error.to_string()
    );
    assert_eq!(
        cp.scan_session(run.scan_session_id).await.unwrap().status,
        ScanSessionStatus::Requested
    );
}

#[tokio::test]
async fn malformed_inventory_ticket_precedes_expiry_and_does_not_cache_a_rejection() {
    let fixture = fixture().await;
    let cp = &fixture.cp;
    let ScanRunOutcome::Requested(run) = cp.request_inventory(fixture.root_id, 30).await.unwrap()
    else {
        unreachable!()
    };
    let lease = acquire_scan_lease(&fixture, run.ticket_id, Duration::seconds(10)).await;
    fixture.clock.advance(Duration::seconds(10));
    sqlx::query("UPDATE tickets SET payload=json_remove(payload,'$.rendered_payload.scan_session_id') WHERE id=?")
        .bind(i64::try_from(run.ticket_id.0).unwrap()).execute(cp.pool_for_test()).await.unwrap();
    let request = start_input(&fixture, run.scan_session_id, "malformed-ticket");
    let err = cp
        .start_scoped_scan_session(request, Some(lease.id))
        .await
        .unwrap_err();
    assert!(
        matches!(err, voom_core::VoomError::Database { .. }),
        "{err}"
    );
    assert_eq!(replay_rows_for_key(cp, "malformed-ticket").await, 0);
}
