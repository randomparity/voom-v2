#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixture and invariant failures abort each test"
)]
//! ADR 0192. Use real admission links before injecting corrupt history.
use std::sync::Arc;

use voom_control_plane::{ControlPlane, scan::ScanRunOutcome};
use voom_core::{
    InventoryEntryId, ScanRequestId, ScanRequestStatus as Status, ScanSessionId, StorageRootId,
    TicketId, VoomError, clock_test_support::FrozenClock,
};
use voom_store::{
    repo::scan::sessions::{ScanRequest, SqliteScanSessionRepo},
    test_support::{T0, begin_test_tx, fresh_initialized_pool_at, seed_test_storage_root},
};
use voom_test_support::TempDatabase;

struct Fixture {
    cp: ControlPlane,
    repo: SqliteScanSessionRepo,
    pool: sqlx::SqlitePool,
    root: StorageRootId,
    _db: TempDatabase,
}

impl Fixture {
    async fn new() -> Self {
        let db = TempDatabase::new().unwrap();
        let pool = fresh_initialized_pool_at(db.path()).await.unwrap();
        let root = seed_test_storage_root(&pool).await.unwrap();
        let cp = ControlPlane::open_with_pool(pool.clone().into(), Arc::new(FrozenClock::new(T0)))
            .await
            .unwrap();
        let repo = SqliteScanSessionRepo::new(pool.clone().into());
        Self {
            cp,
            repo,
            pool,
            root,
            _db: db,
        }
    }

    async fn seed(&self, sql: &str) {
        sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
    }

    async fn read(&self) -> Result<ScanRequest, VoomError> {
        let mut tx = begin_test_tx(&self.pool).await.unwrap();
        self.repo.request_in_tx(&mut tx, ScanRequestId(1)).await
    }

    async fn linked(&self, session: u64) -> Result<Option<ScanRequest>, VoomError> {
        let mut tx = begin_test_tx(&self.pool).await.unwrap();
        self.repo
            .request_for_session_in_tx(&mut tx, ScanSessionId(session))
            .await
    }

    async fn corrupt(&self, session: u64) {
        let result = self.read().await;
        assert!(
            matches!(result, Err(VoomError::Database { .. })),
            "{result:?}"
        );
        let result = self.linked(session).await;
        assert!(
            matches!(result, Err(VoomError::Database { .. })),
            "{result:?}"
        );
    }

    async fn repaired_success(&self, session: u64, observations: u64) {
        for history in [
            self.read().await.unwrap(),
            self.linked(session).await.unwrap().unwrap(),
        ] {
            assert_eq!(
                (history.request_id, history.status),
                (ScanRequestId(1), Status::Succeeded)
            );
            assert_eq!(history.scan_session_id, Some(ScanSessionId(session)));
            assert_eq!(history.observation_count, observations);
        }
    }

    // The inventory has a single accepted sighting with an empty sidecar set.
    async fn inventory() -> Self {
        let f = Self::new().await;
        let ScanRunOutcome::Requested(run) = f.cp.request_inventory(f.root, 30).await.unwrap()
        else {
            panic!("active root")
        };
        assert_eq!(
            (run.scan_session_id, run.ticket_id),
            (ScanSessionId(1), TicketId(1))
        );
        f.seed(
            "INSERT INTO node_incarnations(incarnation_id,node_id,status,started_at,last_seen_at)
             VALUES('abababababababababababababababab',9000001,'active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
             UPDATE nodes SET active_incarnation_id=(SELECT incarnation_id FROM node_incarnations) WHERE id=9000001;
             INSERT INTO workers(name,kind,status,registered_at,last_seen_at,node_id,node_incarnation_id)
             SELECT 'owner','local','active',started_at,last_seen_at,node_id,incarnation_id FROM node_incarnations;
             INSERT INTO leases(ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds,release_reason,released_at)
             SELECT 1,1,'released',requested_at,progress_deadline_at,requested_at,30,'released',requested_at FROM scan_sessions;
             UPDATE tickets SET state='succeeded',attempt=1;
             UPDATE scan_sessions SET status='succeeded',scoped_lease_id=1,
             owner_incarnation_id='abababababababababababababababab',started_at=requested_at,
             terminal_at=requested_at,next_sequence=1,batch_count=1,observation_count=1;
             INSERT INTO scan_observation_batches(scan_session_id,sequence,request_hash,observation_count,
               accepted_at,cumulative_observation_count,published_at_acceptance)
             SELECT 1,0,hex(zeroblob(32)),1,requested_at,1,1 FROM scan_sessions;
             INSERT INTO scan_observations(scan_session_id,batch_sequence,ordinal,provider_relative_locator,
               provider_object_identity,size_bytes,modified_at,stability_started_at,stability_confirmed_at)
             SELECT 1,0,0,'film.mkv','dev=7;ino=11',4,requested_at,requested_at,requested_at FROM scan_sessions;
             INSERT INTO inventory_groups VALUES(1,'film.mkv','[]');
             INSERT INTO inventory_entries(storage_root_id,provider_relative_locator,last_session_id,membership_session_id)
             SELECT storage_root_id,'film.mkv',1,1 FROM scan_sessions;",
        ).await;
        f
    }

    async fn selection(&self) {
        self.seed("INSERT INTO scan_requests(storage_root_id,scope,entry_id,revision_id,idle_timeout_seconds,status)
             SELECT storage_root_id,'verify',id,1,30,'waiting' FROM inventory_entries;").await;
    }

    async fn admitted() -> Self {
        let f = Self::inventory().await;
        let ScanRunOutcome::Requested(run) =
            f.cp.request_inventory_verification(InventoryEntryId(1), 30)
                .await
                .unwrap()
        else {
            panic!("completed inventory")
        };
        assert_eq!(
            (run.scan_session_id, run.ticket_id),
            (ScanSessionId(2), TicketId(2))
        );
        let request = f.read().await.unwrap();
        assert_eq!(request.status, Status::Admitted);
        assert_eq!(request.ticket_id, Some(run.ticket_id));
        f
    }

    async fn start(&self) {
        self.seed(
            "INSERT INTO leases(ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds)
             SELECT 2,1,'held',requested_at,progress_deadline_at,requested_at,30 FROM scan_sessions WHERE id=2;
             UPDATE tickets SET state='leased',attempt=1 WHERE id=2;
             UPDATE scan_sessions SET status='running',started_at=requested_at,
             owner_incarnation_id='abababababababababababababababab' WHERE id=2;
             UPDATE verification_membership SET lease_id=2 WHERE session_id=2;",
        ).await;
        assert_eq!(self.read().await.unwrap().status, Status::Running);
    }
}

#[tokio::test]
async fn both_readers_check_canonical_routing_and_recover_after_repair() {
    let f = Fixture::admitted().await;
    let original: String = sqlx::query_scalar("SELECT payload FROM tickets WHERE id=2")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    for path in [
        "$.workflow_id",
        "$.operation",
        "$.node_id",
        "$.branch_id",
        "$.plan_id",
        "$.rendered_payload.scan_session_id",
        "$.rendered_payload.source_storage_root_id",
        "$.rendered_payload.scope",
        "$.rendered_payload.operation",
    ] {
        sqlx::query("UPDATE tickets SET payload=json_set(?,?,'wrong') WHERE id=2")
            .bind(&original)
            .bind(path)
            .execute(&f.pool)
            .await
            .unwrap();
        f.corrupt(2).await;
    }
    sqlx::query("UPDATE tickets SET payload=? WHERE id=2")
        .bind(original)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.read().await.unwrap().ticket_id, Some(TicketId(2)));
    assert_eq!(
        f.linked(2).await.unwrap().unwrap().request_id,
        ScanRequestId(1)
    );
    f.seed("UPDATE tickets SET max_attempts=2 WHERE id=2").await;
    f.corrupt(2).await;
    f.seed(
        "UPDATE tickets SET max_attempts=1 WHERE id=2;
            UPDATE scan_sessions SET root_epoch=2 WHERE id=2",
    )
    .await;
    f.corrupt(2).await;
}

#[tokio::test]
async fn started_inventory_binding_must_point_to_its_own_ticket() {
    let f = Fixture::inventory().await;
    assert!(f.linked(1).await.unwrap().is_none());
    assert!(matches!(f.read().await, Err(VoomError::NotFound(_))));
    f.seed("INSERT INTO scan_requests(storage_root_id,scope,idle_timeout_seconds,status)
            SELECT storage_root_id,'inventory',30,'succeeded' FROM scan_sessions;
            UPDATE scan_sessions SET request_id=1;
            INSERT INTO scan_request_attempts(request_id,attempt,session_id,ticket_id) VALUES(1,1,1,1);").await;
    assert_eq!(f.read().await.unwrap().status, Status::Succeeded);
    f.cp.request_scan_run(f.root, 30).await.unwrap();
    f.seed("UPDATE leases SET ticket_id=2").await;
    f.corrupt(1).await;
    f.seed("UPDATE leases SET ticket_id=1").await;
    assert_eq!(
        f.linked(1).await.unwrap().unwrap().ticket_id,
        Some(TicketId(1))
    );
    f.seed("UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1")
        .await;
    f.corrupt(1).await;
}

#[tokio::test]
async fn owner_failure_is_terminal_even_when_settlement_and_text_look_like_routing_loss() {
    let f = Fixture::admitted().await;
    f.start().await;
    f.seed(
        "UPDATE scan_sessions SET status='failed',terminal_at=started_at,
            terminal_reason='routing ticket 2 failed' WHERE id=2;
            UPDATE scan_requests SET status='failed',reason='routing ticket 2 failed';",
    )
    .await;
    for settled in [false, true] {
        if settled {
            f.seed(
                "UPDATE tickets SET state='failed' WHERE id=2;
                    UPDATE leases SET state='released',release_reason='failed_terminal',
                    released_at=acquired_at WHERE id=2;",
            )
            .await;
        }
        assert_eq!(f.read().await.unwrap().status, Status::Failed);
        f.seed("UPDATE scan_requests SET status='retry'").await;
        f.corrupt(2).await;
        f.seed("UPDATE scan_requests SET status='failed'").await;
    }
    // A new selection is valid. Relinking it to the rejection must fail.
    let ScanRunOutcome::Requested(next) =
        f.cp.request_inventory_verification(InventoryEntryId(1), 30)
            .await
            .unwrap()
    else {
        panic!("expected fresh selection")
    };
    assert_eq!(
        (next.scan_session_id, next.ticket_id),
        (ScanSessionId(3), TicketId(3))
    );
    f.seed(
        "UPDATE scan_sessions SET request_id=1 WHERE id=3;
            UPDATE scan_request_attempts SET request_id=1,attempt=2 WHERE session_id=3;
            DELETE FROM scan_requests WHERE id=2;
            UPDATE scan_requests SET status='admitted',reason=NULL;",
    )
    .await;
    f.corrupt(3).await;
}

#[tokio::test]
async fn only_proven_interruption_can_precede_another_attempt() {
    for stale in [false, true] {
        let f = Fixture::admitted().await;
        f.seed(
            "UPDATE scan_sessions SET status='failed',terminal_at=requested_at,
                terminal_reason='routing ticket 2 failed' WHERE id=2;
                UPDATE scan_request_attempts SET failed_by_routing=1;
                UPDATE scan_requests SET status='retry',reason='routing ticket 2 failed';",
        )
        .await;
        f.corrupt(2).await; // ticket still ready
        f.seed("UPDATE tickets SET state='failed' WHERE id=2").await;
        if stale {
            f.seed(
                "UPDATE scan_sessions SET status='stale',terminal_reason='expired' WHERE id=2;
                    UPDATE scan_request_attempts SET failed_by_routing=0;
                    UPDATE scan_requests SET reason='expired';",
            )
            .await;
        }
        assert_eq!(f.read().await.unwrap().status, Status::Retry);
        f.cp.remote_recover(T0).await.unwrap();
        assert_eq!(f.read().await.unwrap().ticket_id, Some(TicketId(3)));
        let request = f.linked(2).await.unwrap().unwrap();
        assert_eq!(
            (request.attempts, request.scan_session_id),
            (2, Some(ScanSessionId(3)))
        );
        f.seed(
            "UPDATE scan_sessions SET status='failed',terminal_reason='changed sidecar' WHERE id=2",
        )
        .await;
        f.corrupt(3).await;
    }
}

#[tokio::test]
async fn empty_verified_success_is_corrupt_but_an_empty_traversal_can_succeed() {
    let f = Fixture::admitted().await;
    f.start().await;
    f.seed(
        "UPDATE scan_sessions SET status='succeeded',terminal_at=started_at WHERE id=2;
            UPDATE scan_requests SET status='succeeded';",
    )
    .await;
    f.corrupt(2).await;
    let f = Fixture::new().await;
    f.cp.request_scan_run(f.root, 30).await.unwrap();
    f.seed("INSERT INTO node_incarnations(incarnation_id,node_id,status,started_at,last_seen_at)
            VALUES('abababababababababababababababab',9000001,'active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
            INSERT INTO scan_requests(storage_root_id,scope,idle_timeout_seconds,status)
            SELECT storage_root_id,'full',30,'succeeded' FROM scan_sessions;
            UPDATE scan_sessions SET request_id=1,status='succeeded',started_at=requested_at,
            owner_incarnation_id='abababababababababababababababab',terminal_at=requested_at;
            UPDATE tickets SET state='succeeded';
            INSERT INTO scan_request_attempts(request_id,attempt,session_id,ticket_id) VALUES(1,1,1,1);").await;
    assert_eq!(f.read().await.unwrap().status, Status::Succeeded);
    f.seed("UPDATE scan_sessions SET next_sequence=1,batch_count=1,observation_count=1")
        .await;
    f.corrupt(1).await;
    f.seed("UPDATE scan_sessions SET next_sequence=0,batch_count=0,observation_count=0")
        .await;
    f.repaired_success(1, 0).await;
    f.seed("UPDATE scan_sessions SET retired_location_count=1")
        .await;
    f.corrupt(1).await;
    f.seed("UPDATE scan_sessions SET retired_location_count=0")
        .await;
    f.repaired_success(1, 0).await;
}

#[tokio::test]
async fn linked_inventory_keeps_accepted_progress_across_interruption() {
    let f = Fixture::inventory().await;
    f.seed("INSERT INTO scan_requests(storage_root_id,scope,idle_timeout_seconds,status)
            SELECT storage_root_id,'inventory',30,'admitted' FROM scan_sessions;
            UPDATE scan_sessions SET request_id=1,status='running',terminal_at=NULL;
            UPDATE tickets SET state='leased';
            UPDATE leases SET state='held',release_reason=NULL,released_at=NULL;
            INSERT INTO scan_request_attempts(request_id,attempt,session_id,ticket_id) VALUES(1,1,1,1);").await;
    for state in [Status::Running, Status::Failed] {
        if state == Status::Failed {
            f.seed("UPDATE scan_sessions SET status='failed',terminal_at=started_at,terminal_reason='interrupted';
                    UPDATE scan_requests SET status='failed',reason='interrupted'").await;
        }
        assert_eq!(f.read().await.unwrap().status, state);
        f.seed("UPDATE scan_sessions SET next_sequence=0,batch_count=0,observation_count=0")
            .await;
        f.corrupt(1).await;
        f.seed("UPDATE scan_sessions SET next_sequence=1,batch_count=1,observation_count=1")
            .await;
        assert_eq!(f.read().await.unwrap().observation_count, 1);
        assert_eq!(f.linked(1).await.unwrap().unwrap().status, state);
    }
}

#[tokio::test]
async fn revisionless_keys_require_a_full_walk_and_only_outstanding_keys_are_unique() {
    let f = Fixture::inventory().await;
    f.selection().await;
    let duplicate = "INSERT INTO scan_requests(storage_root_id,scope,entry_id,revision_id,idle_timeout_seconds,status)
                     SELECT storage_root_id,scope,entry_id,revision_id,30,'waiting' FROM scan_requests";
    assert!(
        sqlx::query(duplicate)
            .execute(&f.pool)
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .is_unique_violation()
    );
    f.seed("UPDATE scan_requests SET walk_id=1,revision_id=NULL")
        .await;
    assert!(matches!(f.read().await, Err(VoomError::Database { .. })));
    f.seed("UPDATE scan_requests SET revision_id=1,walk_id=NULL")
        .await;
    f.cp.request_scan_run(f.root, 30).await.unwrap();
    f.seed("UPDATE scan_requests SET walk_id=2,revision_id=NULL")
        .await;
    assert_eq!(f.read().await.unwrap().status, Status::Waiting);
    f.seed("UPDATE scan_requests SET revision_id=1,status='cancelled',reason='stop'")
        .await;
    f.seed(duplicate).await;
    assert_eq!(f.read().await.unwrap().status, Status::Cancelled);
}

#[tokio::test]
async fn a_right_sized_digest_must_still_bind_the_historical_group() {
    let f = Fixture::admitted().await;
    let digest: Vec<u8> = sqlx::query_scalar("SELECT digest FROM verification_groups")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let mut damaged = digest.clone();
    damaged[0] ^= 1;
    sqlx::query("UPDATE verification_groups SET digest=?")
        .bind(damaged)
        .execute(&f.pool)
        .await
        .unwrap();
    f.corrupt(2).await;
    sqlx::query("UPDATE verification_groups SET digest=?")
        .bind(digest)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.read().await.unwrap().membership_session_id,
        Some(ScanSessionId(1))
    );
    assert_eq!(f.linked(2).await.unwrap().unwrap().status, Status::Admitted);
}

#[tokio::test]
async fn a_pin_requires_a_valid_historical_sighting_and_group() {
    let f = Fixture::admitted().await;
    for (damage, repair) in [
        (
            "UPDATE scan_sessions SET next_sequence=0,batch_count=0,observation_count=0 WHERE id=1",
            "UPDATE scan_sessions SET next_sequence=1,batch_count=1,observation_count=1 WHERE id=1",
        ),
        (
            "UPDATE inventory_groups SET sidecars_json='[{}]'",
            "UPDATE inventory_groups SET sidecars_json='[]'",
        ),
    ] {
        f.seed(damage).await;
        f.corrupt(2).await;
        f.seed(repair).await;
        assert_eq!(
            f.read().await.unwrap().membership_session_id,
            Some(ScanSessionId(1))
        );
        assert_eq!(f.linked(2).await.unwrap().unwrap().status, Status::Admitted);
    }
}

#[tokio::test]
async fn later_inventory_omission_preserves_history_but_dangling_links_are_errors() {
    let f = Fixture::admitted().await;
    f.seed("UPDATE scan_sessions SET status='cancelled',terminal_at=requested_at,terminal_reason='stop' WHERE id=2;
            UPDATE scan_requests SET status='cancelled',reason='stop';
            UPDATE tickets SET state='failed' WHERE id=2;").await;
    f.cp.request_inventory(f.root, 30).await.unwrap();
    f.seed("UPDATE inventory_entries SET missing=1,membership_session_id=NULL;
            UPDATE scan_sessions SET status='succeeded',started_at=requested_at,terminal_at=requested_at,
            owner_incarnation_id='abababababababababababababababab' WHERE id=3;").await;
    assert_eq!(
        f.read().await.unwrap().membership_session_id,
        Some(ScanSessionId(1))
    );
    assert_eq!(
        f.linked(2).await.unwrap().unwrap().status,
        Status::Cancelled
    );
    let mut conn = f.pool.acquire().await.unwrap();
    conn.close_on_drop();
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE inventory_entries SET id=9")
        .execute(&mut *conn)
        .await
        .unwrap();
    f.corrupt(2).await;
    sqlx::query("UPDATE inventory_entries SET id=1")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE scan_requests SET id=9")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(matches!(f.linked(2).await, Err(VoomError::Database { .. })));
    sqlx::query("UPDATE scan_requests SET id=1")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE scan_sessions SET id=9 WHERE id=2")
        .execute(&mut *conn)
        .await
        .unwrap();
    f.corrupt(2).await;
    sqlx::query("UPDATE scan_sessions SET id=2 WHERE id=9")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    assert_eq!(f.read().await.unwrap().attempts, 1);
    f.seed("DELETE FROM scan_request_attempts").await;
    f.corrupt(2).await;
}

async fn accepted_primary() -> Fixture {
    let f = Fixture::admitted().await;
    f.start().await;
    f.seed("UPDATE scan_sessions SET next_sequence=1,batch_count=1,observation_count=1,
            status='succeeded',terminal_at=requested_at WHERE id=2;
            UPDATE scan_requests SET status='succeeded';
            INSERT INTO scan_observation_batches(scan_session_id,sequence,request_hash,observation_count,
               accepted_at,cumulative_observation_count,published_at_acceptance)
            SELECT 2,0,hex(zeroblob(32)),1,requested_at,1,1 FROM scan_sessions WHERE id=2;").await;
    f.corrupt(2).await;
    let evidence = voom_core::ScanObservationEvidence {
        content_hash: format!("blake3:{}", "a".repeat(64)),
        size_bytes: 4,
        modified_at: "1970-01-01T00:00:00Z".into(),
        file_key: Some(voom_core::FileKeyFacts {
            dev: 7,
            ino: 11,
            nlink: 1,
        }),
        sidecars: vec![],
        probe_snapshot: serde_json::json!({}),
        hash_source: None,
    };
    sqlx::query(
        "INSERT INTO scan_observations SELECT 2,batch_sequence,ordinal,provider_relative_locator,
         provider_object_identity,size_bytes,modified_at,stability_started_at,stability_confirmed_at,?
         FROM scan_observations WHERE scan_session_id=1",
    ).bind(serde_json::to_string(&evidence).unwrap()).execute(&f.pool).await.unwrap();
    let success = f.read().await.unwrap();
    assert_eq!(
        (success.status, success.observation_count),
        (Status::Succeeded, 1)
    );
    f
}

#[tokio::test]
async fn success_releases_the_selection_key_without_erasing_the_pinned_history() {
    let f = accepted_primary().await;
    f.selection().await;
    let mut tx = begin_test_tx(&f.pool).await.unwrap();
    let next = f
        .repo
        .request_in_tx(&mut tx, ScanRequestId(2))
        .await
        .unwrap();
    let prior = f
        .repo
        .request_for_session_in_tx(&mut tx, ScanSessionId(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (prior.request_id, prior.status),
        (ScanRequestId(1), Status::Succeeded)
    );
    assert_eq!(
        (next.request_id, next.status),
        (ScanRequestId(2), Status::Waiting)
    );
    assert_eq!(next.entry_id, prior.entry_id);
    assert_eq!(next.expected_inventory_id, prior.expected_inventory_id);
}

#[tokio::test]
async fn published_evidence_must_match_the_original_primary_after_admission() {
    let f = accepted_primary().await;
    for damage in [
        "json_set(evidence_json,'$.size_bytes',5)",
        "json_remove(evidence_json,'$.file_key')",
        "json_set(evidence_json,'$.file_key.ino',12)",
    ] {
        f.seed(&format!(
            "UPDATE scan_observations SET evidence_json={damage} WHERE scan_session_id=2"
        ))
        .await;
        f.corrupt(2).await;
        f.seed("UPDATE scan_observations SET evidence_json=json_set(evidence_json,
            '$.size_bytes',4,'$.file_key',json_object('dev',7,'ino',11,'nlink',1)) WHERE scan_session_id=2").await;
        f.repaired_success(2, 1).await;
    }
}

#[tokio::test]
async fn an_accepted_primary_cannot_be_retried_or_hidden() {
    let f = accepted_primary().await;
    f.seed("UPDATE scan_sessions SET status='stale',terminal_reason='expired' WHERE id=2;
            UPDATE scan_requests SET status='retry',reason='expired';
            UPDATE tickets SET state='failed' WHERE id=2;
            UPDATE leases SET state='expired',release_reason='issuer_lost',released_at=expires_at WHERE id=2;").await;
    f.corrupt(2).await;
    f.seed("UPDATE scan_requests SET status='failed'").await;
    assert_eq!(f.read().await.unwrap().observation_count, 1);
}
