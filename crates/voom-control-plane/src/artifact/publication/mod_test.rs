use super::*;
use sha2::{Digest, Sha256};

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use voom_core::{AudioExtractOperationId, AudioSynthesisOperationId};
use voom_store::StorePool;
use voom_store::repo::media::audio_extract_operations::SqliteAudioExtractOperationRepo;
use voom_store::repo::media::audio_synthesis_operations::SqliteAudioSynthesisOperationRepo;

use voom_core::ids::ArtifactCommitIntentId;

use crate::artifact::commit::intent::{
    CommitOutcomeEvidence, OutcomeUnknownEvidence, RemoteCommitApplyingInput,
    RemoteCommitAuthorizeInput, RemoteCommitOutcomeInput,
};

use crate::workflow::plan::binding::media_dispatch::ticket_output_dir;

#[test]
fn stored_compatibility_corruption_is_database_error() {
    let payload = json!({"media_dispatch": {"operation": "transcode_audio", "settings": {
        "compatibility": {"source_channels": -1}
    }}});
    let error = stored_compatibility_settings(&payload).unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(
        stored_compatibility_settings(&json!({"media_dispatch": {"operation": "remux"}}))
            .unwrap()
            .is_none()
    );
}

#[test]
fn required_reprobe_rejects_unusable_media_facts() {
    for snapshot in [
        json!({"streams": [{"index": 0, "kind": "video", "codec_name": "hevc"}]}),
        json!({"container": {"format_name": "matroska"}, "streams": [{"index": 0, "codec_name": "hevc"}]}),
        json!({"container": {"format_name": "matroska"}, "streams": [{"index": 0, "kind": "video"}]}),
        json!({"container": {"format_name": "matroska"}, "streams": [{"index": 0, "kind": "audio"}]}),
    ] {
        assert!(
            normalized_snapshot(snapshot).is_err(),
            "a required reprobe must be usable by the next phase"
        );
    }
}

#[test]
fn required_reprobe_preserves_metadata_and_assigns_stable_stream_ids() {
    let normalized = normalized_snapshot(json!({
        "container": {"format_name": "matroska"},
        "streams": [{"index": 2, "kind": "audio", "codec_name": "aac", "channels": 2}],
        "provider_extension": {"value": true},
    }))
    .unwrap();
    assert_eq!(normalized["streams"][0]["id"], "stream-2");
    assert_eq!(normalized["streams"][0]["channels"], 2);
    assert_eq!(normalized["provider_extension"]["value"], true);
    assert!(normalized_snapshot(json!({
        "container": {"format_name": "matroska"},
        "streams": [{"index": 1, "kind": "audio", "codec_name": "aac"}, {"index": 1, "kind": "audio", "codec_name": "aac"}],
    })).is_err());
}

#[test]
fn mutation_result_rejects_a_changed_worker_source() {
    let raw = json!({
        "status": "remuxed", "provider": "test", "provider_version": "1",
        "input_pre": {"size_bytes": 1, "content_hash": "before"},
        "input_post": {"size_bytes": 1, "content_hash": "after"},
        "output": {"size_bytes": 2, "content_hash": "output"},
        "output_container": "mkv", "kept_snapshot_stream_ids": ["stream-0"], "default_snapshot_stream_ids": [],
    });
    assert!(
        validate_worker_result(OperationKind::Remux, &raw).is_err(),
        "the worker and owner source facts must describe an unchanged input"
    );
}

#[test]
fn synthesis_probe_comparison_uses_exact_admitted_companion_projection() {
    use voom_store::repo::media::audio_synthesis_operations::AudioSynthesisCompanion;
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/owner-publication-synthesis-probe.json"
    ))
    .unwrap();
    let output: voom_worker_protocol::OwnerObservedOutput =
        serde_json::from_value(fixture["original_output"].clone()).unwrap();
    let probe: OwnerProbeEvidence =
        serde_json::from_value(fixture["canonical_probe"].clone()).unwrap();
    let result_id = fixture["worker_result"]["selected_output_streams"][0]["snapshot_stream_id"]
        .as_str()
        .unwrap();
    let companions = [AudioSynthesisCompanion {
        id: 1,
        operation_id: AudioSynthesisOperationId(1),
        ordinal: 0,
        companion_id: "companion".to_owned(),
        source_snapshot_stream_id: "stream-1".to_owned(),
        source_provider_stream_index: 1,
        result_snapshot_stream_id: result_id.to_owned(),
        result_provider_stream_index: Some(2),
        codec: Some("aac".to_owned()),
        channels: Some(2),
        language: Some("eng".to_owned()),
        title: None,
        disposition_default: Some(true),
        disposition_forced: Some(false),
        disposition_commentary: Some(false),
        lineage_id: None,
    }];
    validate_original_probe(
        &output,
        &probe,
        Some(&companions),
        &fixture["worker_result"],
        None,
    )
    .unwrap();
    assert!(
        validate_original_probe(&output, &probe, None, &fixture["worker_result"], None).is_err(),
        "a stable companion ID requires the exact admitted operation anchor"
    );
    let mut wrong_worker = probe.clone();
    wrong_worker.worker_id = WorkerId(probe.worker_id.0 + 1);
    assert!(
        validate_original_probe(
            &output,
            &wrong_worker,
            Some(&companions),
            &fixture["worker_result"],
            None,
        )
        .is_err()
    );
    let mut wrong_stream = probe.clone();
    wrong_stream.result.snapshot["streams"][2]["id"] = json!("foreign-companion");
    assert!(
        validate_original_probe(
            &output,
            &wrong_stream,
            Some(&companions),
            &fixture["worker_result"],
            None,
        )
        .is_err()
    );
    let mut wrong_facts = probe.clone();
    wrong_facts.result.snapshot["streams"][2]["channels"] = json!(6);
    assert!(
        validate_original_probe(
            &output,
            &wrong_facts,
            Some(&companions),
            &fixture["worker_result"],
            None,
        )
        .is_err()
    );
    let mut wrong_companions = companions.clone();
    wrong_companions[0].result_snapshot_stream_id = "foreign-operation-companion".to_owned();
    assert!(
        validate_original_probe(
            &output,
            &probe,
            Some(&wrong_companions),
            &fixture["worker_result"],
            None,
        )
        .is_err()
    );
}

#[test]
fn owner_result_projection_keeps_unknown_worker_fields_and_original_facts() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/owner-publication-synthesis-probe.json"
    ))
    .unwrap();
    let mut complete = fixture["worker_result"].clone();
    complete["agent_observed"] = json!({"owner": "extension"});
    complete["artifact_access"] = json!({"access": "extension"});
    let original = complete.clone();
    let projected = owner_worker_result(&complete).unwrap();
    serde_json::from_value::<voom_worker_protocol::TranscodeAudioResult>(projected.clone())
        .unwrap();
    assert_eq!(projected, fixture["worker_result"]);
    assert_eq!(
        complete, original,
        "projection must not rewrite retained completion evidence"
    );
    complete["unexpected_worker_field"] = json!(true);
    assert!(
        serde_json::from_value::<voom_worker_protocol::TranscodeAudioResult>(
            owner_worker_result(&complete).unwrap()
        )
        .is_err(),
        "owner projection must not erase an unaccepted worker field"
    );
}

struct WaitGate {
    acquisitions: AtomicUsize,
    at_boundary: Notify,
    published: Notify,
    /// Armed by tests that must publish only after the waiter's first read ended.
    first_read_armed: std::sync::atomic::AtomicBool,
    first_read_started: Notify,
}

struct WaitFixture {
    cp: ControlPlane,
    publisher: sqlx::SqlitePool,
    pending: PendingMedia,
    gate: Arc<WaitGate>,
    owner: voom_test_support::commit_node::SimulatedOwnerNode,
    _database: voom_test_support::TempDatabase,
}

async fn gated_pool(url: &str, gate: Arc<WaitGate>) -> sqlx::SqlitePool {
    let callback_gate = gate;
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .max_lifetime(None)
        .idle_timeout(None)
        .before_acquire(move |_, _| {
            let gate = callback_gate.clone();
            Box::pin(async move {
                if gate.first_read_armed.swap(false, Ordering::SeqCst) {
                    gate.first_read_started.notify_one();
                }
                if gate.acquisitions.load(Ordering::SeqCst) != usize::MAX
                    && gate.acquisitions.fetch_add(1, Ordering::SeqCst) == 1
                {
                    gate.at_boundary.notify_one();
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        gate.published.notified(),
                    )
                    .await
                    .map_err(|_| sqlx::Error::PoolTimedOut)?;
                }
                Ok(true)
            })
        })
        .connect(url)
        .await
        .unwrap()
}

async fn waiter_fixture() -> WaitFixture {
    let database = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", database.path().display());
    voom_store::init(&url).await.unwrap();
    let gate = Arc::new(WaitGate {
        acquisitions: AtomicUsize::new(usize::MAX),
        at_boundary: Notify::new(),
        published: Notify::new(),
        first_read_armed: std::sync::atomic::AtomicBool::new(false),
        first_read_started: Notify::new(),
    });
    let pool = gated_pool(&url, gate.clone()).await;
    let cp = ControlPlane::open_with_pool(
        pool.clone().into(),
        Arc::new(voom_core::clock_test_support::FrozenClock::new(
            OffsetDateTime::UNIX_EPOCH,
        )),
    )
    .await
    .unwrap();
    voom_store::test_support::seed_test_rooted_location(&pool)
        .await
        .unwrap();
    let owner = voom_test_support::commit_node::SimulatedOwnerNode::new().unwrap();
    owner.install(&pool).await.unwrap();
    sqlx::query("INSERT INTO workers (id,name,kind,status,registered_at,last_seen_at,node_id,node_incarnation_id) VALUES (1,'waiter','remote','active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z',9000001,?)")
        .bind(owner.incarnation_id.to_string()).execute(&pool).await.unwrap();
    sqlx::raw_sql(r#"
        INSERT INTO jobs (id,kind,state,created_at,updated_at)
        VALUES (1,'workflow','open','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
        INSERT INTO tickets (id,job_id,kind,state,payload,next_eligible_at,created_at,state_changed_at)
        VALUES (1,1,'remux','leased',
        '{"rendered_payload":{"source_file_version_id":9000001,"source_location_id":9000001}}',
        '1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
        INSERT INTO leases (id,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds)
        VALUES (1,1,1,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z',
        '1970-01-01T00:00:00Z',60);
        INSERT INTO artifact_access_plans (id,lease_id,ticket_id,worker_id,node_id,owner_node_id,
        access_evidence,status,created_at,updated_at)
        VALUES (1,1,1,1,9000001,9000001,
        '{"declaration":[{"target":{"kind":"storage_root","storage_root_id":9000001},"rights":["read"]}],"root_epochs":[{"storage_root_id":9000001,"root_epoch":1}]}',
        'selected','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
    "#).execute(&pool).await.unwrap();
    let context = RemoteMediaCompletionContext {
        node_id: owner.node_id,
        incarnation_id: owner.incarnation_id,
        worker_id: WorkerId(1),
        lease_id: LeaseId(1),
        ticket_id: TicketId(1),
        job_id: JobId(1),
        source_file_version_id: FileVersionId(9_000_001),
        source_location_id: FileLocationId(9_000_001),
        source_location_fence: Some(SourceLocationFence {
            epoch: 0,
            storage_root_id: voom_core::StorageRootId(9_000_001),
            provider_relative_locator: ProviderRelativeLocator::new(
                "workflow-fixture.mkv".to_owned(),
            )
            .unwrap(),
        }),
        idempotency_key: "waiter-completion".to_owned(),
        request_hash: "waiter-hash".to_owned(),
        result: json!({}),
    };
    WaitFixture {
        cp,
        publisher: voom_store::connect(&url).await.unwrap(),
        pending: PendingMedia {
            context,
            commits: Vec::new(),
        },
        gate,
        owner,
        _database: database,
    }
}

#[tokio::test]
async fn waiter_replays_publication_committed_between_snapshots() {
    let WaitFixture {
        cp,
        publisher,
        pending,
        gate,
        _database,
        ..
    } = waiter_fixture().await;
    let context = pending.context.clone();
    let plan = cp
        .artifact_access_plans()
        .get_by_lease(context.lease_id)
        .await
        .unwrap()
        .unwrap();
    let expected = RemoteCompleteOutcome {
        lease_id: context.lease_id,
        ticket_id: context.ticket_id,
        worker_id: context.worker_id,
        artifact_access_plan: crate::cases::execution::remote_execution::remote_plan(&plan),
    };
    let publish = async {
        gate.at_boundary.notified().await;
        let mut tx =
            voom_store::tx::begin_write_first(&StorePool::wrap(&publisher), "waiter test publish")
                .await
                .unwrap();
        sqlx::query("UPDATE leases SET state='released',release_reason='released',released_at='1970-01-01T00:00:00Z' WHERE id=1")
            .execute(&mut **tx).await.unwrap();
        sqlx::query("UPDATE tickets SET state='succeeded' WHERE id=1")
            .execute(&mut **tx)
            .await
            .unwrap();
        let replay = context.replay_input(OffsetDateTime::UNIX_EPOCH);
        assert!(matches!(
            cp.remote_idempotency()
                .reserve_or_replay_in_tx(&mut tx, replay.clone())
                .await
                .unwrap(),
            IdempotencyOutcome::Reserved
        ));
        cp.complete_remote_ok_in_tx(
            &mut tx,
            context.node_id,
            &replay.route_key,
            Some(context.worker_id),
            &replay.idempotency_key,
            &expected,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        gate.published.notify_one();
    };
    gate.acquisitions.store(0, Ordering::SeqCst);
    let (observed, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(pending.wait(&cp), publish)
    })
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(observed.unwrap()).unwrap(),
        serde_json::to_value(&expected).unwrap(),
        "publication must return its persisted replay, not a lost-lease conflict"
    );
    assert_eq!(
        gate.acquisitions.load(Ordering::SeqCst),
        2,
        "the isolated pool must reach exactly the forced snapshot boundary"
    );
}

/// Publish the waiter's replay from `publisher` once its first read has finished, then
/// return what `wait_with_fallback` observed. `wake` commits through `commit_and_wake`;
/// otherwise the commit is silent, as a write from another process would be.
async fn waiter_observes_publication(
    fixture: WaitFixture,
    fallback: std::time::Duration,
    wake: bool,
) -> (RemoteCompleteOutcome, RemoteCompleteOutcome) {
    let WaitFixture {
        cp,
        publisher,
        pending,
        gate,
        _database,
        ..
    } = fixture;
    let context = pending.context.clone();
    let plan = cp
        .artifact_access_plans()
        .get_by_lease(context.lease_id)
        .await
        .unwrap()
        .unwrap();
    let expected = RemoteCompleteOutcome {
        lease_id: context.lease_id,
        ticket_id: context.ticket_id,
        worker_id: context.worker_id,
        artifact_access_plan: crate::cases::execution::remote_execution::remote_plan(&plan),
    };
    let publish = async {
        gate.first_read_started.notified().await;
        // The pool holds one connection: this returns only after the waiter's first read
        // released it, so the waiter has seen no replay yet and is about to park.
        drop(cp.pool_for_test().acquire().await.unwrap());
        let mut tx =
            voom_store::tx::begin_write_first(&StorePool::wrap(&publisher), "waiter test publish")
                .await
                .unwrap();
        sqlx::query("UPDATE leases SET state='released',release_reason='released',released_at='1970-01-01T00:00:00Z' WHERE id=1")
            .execute(&mut **tx).await.unwrap();
        sqlx::query("UPDATE tickets SET state='succeeded' WHERE id=1")
            .execute(&mut **tx)
            .await
            .unwrap();
        let replay = context.replay_input(OffsetDateTime::UNIX_EPOCH);
        cp.remote_idempotency()
            .reserve_or_replay_in_tx(&mut tx, replay.clone())
            .await
            .unwrap();
        cp.complete_remote_ok_in_tx(
            &mut tx,
            context.node_id,
            &replay.route_key,
            Some(context.worker_id),
            &replay.idempotency_key,
            &expected,
        )
        .await
        .unwrap();
        if wake {
            cp.commit_and_wake(tx).await.unwrap();
        } else {
            tx.commit().await.unwrap();
        }
    };
    gate.first_read_armed.store(true, Ordering::SeqCst);
    // The outer timeout only bounds a failing run; it never decides a passing one.
    let (observed, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(pending.wait_with_fallback(&cp, fallback), publish)
    })
    .await
    .unwrap();
    (observed.unwrap(), expected)
}

#[tokio::test]
async fn waiter_resolves_on_in_process_wake() {
    // A one-hour fallback means only the in-process wake can end this wait in time.
    let (observed, expected) = waiter_observes_publication(
        waiter_fixture().await,
        std::time::Duration::from_hours(1),
        true,
    )
    .await;
    assert_eq!(
        serde_json::to_value(observed).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[tokio::test]
async fn waiter_resolves_state_change_made_without_notify() {
    // No notify: the change is only visible to the fallback poll.
    let (observed, expected) = waiter_observes_publication(
        waiter_fixture().await,
        std::time::Duration::from_millis(20),
        false,
    )
    .await;
    assert_eq!(
        serde_json::to_value(observed).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[tokio::test]
async fn waiter_without_replay_rejects_expired_or_released_source() {
    for (state, expiry) in [
        ("held", "1970-01-01T00:00:00Z"),
        ("released", "1970-01-01T00:01:00Z"),
    ] {
        let fixture = waiter_fixture().await;
        sqlx::query("UPDATE leases SET state=?,expires_at=?,release_reason=CASE WHEN ?='held' THEN NULL ELSE 'released' END,released_at=CASE WHEN ?='held' THEN NULL ELSE '1970-01-01T00:00:00Z' END WHERE id=1")
            .bind(state).bind(expiry).bind(state).bind(state).execute(&fixture.publisher).await.unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture.pending.wait(&fixture.cp),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(error, VoomError::Conflict(_)),
            "without terminal replay, expired/non-held authority must fail"
        );
    }
}

/// A genuine owner-published remux whose staged commit waits for authorization.
struct OwnerCommit {
    fixture: WaitFixture,
    commit: voom_core::ids::ArtifactCommitRecordId,
    intent: voom_core::ids::ArtifactCommitIntentId,
    pin: FileLocationId,
}

const OWNER_OUTPUT: &str = "remux-stage/t1-out.mkv";

/// Lease 1 holds a remux to [`OWNER_OUTPUT`] whose tool run is not recorded yet.
async fn owner_remux() -> WaitFixture {
    let fixture = waiter_fixture().await;
    let pool = &fixture.publisher;
    voom_store::test_support::set_test_storage_root_self_defaults(pool)
        .await
        .unwrap();
    sqlx::raw_sql(r#"
        INSERT INTO worker_capabilities (worker_id, operation, codecs, hardware, artifact_access, extra)
        VALUES (1, 'probe_file', '[]', '[]', '[]', '{}');
        INSERT INTO worker_grants (worker_id, can_execute, can_access_read, can_access_write, denies, max_parallel)
        VALUES (1, '["probe_file"]', '[]', '[]', '[]', '{}');
    "#).execute(pool).await.unwrap();
    let dispatch = json!({
        "operation": "remux",
        "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 9_000_001, "provider_relative_locator": "workflow-fixture.mkv"},
        "expected": {"size_bytes": 1024, "content_hash": "blake3:workflow-fixture",
            "modified_at": null, "local_file_key": null},
        "output_container": "mkv",
        "output": {"storage_root_id": 9_000_001, "provider_relative_locator": OWNER_OUTPUT,
            "overwrite": false},
        "selection": {"keep_streams": [], "default_streams": [], "clear_default_streams": [],
            "track_order": []},
    });
    let payload = WorkflowTicketPayload::new_for_test(
        "workflow",
        "plan",
        "node",
        "branch",
        OperationKind::Remux,
        json!({"source_file_version_id": 9_000_001, "source_location_id": 9_000_001,
            "source_storage_root_id": 9_000_001, "media_dispatch": dispatch}),
    )
    .to_ticket_payload()
    .unwrap();
    sqlx::query(
        "UPDATE tickets SET kind = 'synthetic.workflow.operation.remux', payload = ? WHERE id = 1",
    )
    .bind(payload.to_string())
    .execute(pool)
    .await
    .unwrap();
    fixture
}

/// Report a run of `purpose` that wrote `output` and exited with `exit_code`, or did not end.
async fn report_tool_run(
    fixture: &WaitFixture,
    purpose: ToolRunPurpose,
    output: &str,
    exit_code: Option<i32>,
) {
    report_lease_tool_run(fixture, LeaseId(1), purpose, output, exit_code).await;
}

async fn report_lease_tool_run(
    fixture: &WaitFixture,
    lease: LeaseId,
    purpose: ToolRunPurpose,
    output: &str,
    exit_code: Option<i32>,
) {
    use voom_worker_protocol::{
        MediaTool, NodeToolRun, ToolRunBatch, ToolRunEnd, ToolRunReport, ToolRunStart,
    };
    let run_id = format!("{}-{output}-{exit_code:?}", purpose.as_str());
    // A run id has a size limit, and the locator of an extraction attempt is long.
    let run_id = run_id[run_id.len().saturating_sub(48)..].to_owned();
    let start = ToolRunReport::Started(ToolRunStart {
        run_id: run_id.clone(),
        purpose,
        tool: MediaTool::Mkvmerge,
        tool_version: Some("v99".to_owned()),
        program: "mkvmerge".to_owned(),
        args: vec!["--output".to_owned(), format!("/library/{output}")],
        cuda_visible_devices: None,
        started_at: OffsetDateTime::UNIX_EPOCH,
    });
    let end = exit_code.map(|code| {
        ToolRunReport::Ended(ToolRunEnd {
            run_id,
            duration_ms: 1,
            exit_code: Some(code),
            signal: None,
            failure: None,
            log_tail: String::new(),
        })
    });
    let runs = std::iter::once(start)
        .chain(end)
        .map(|report| NodeToolRun {
            worker_id: WorkerId(1),
            lease_id: Some(lease),
            scan_path: None,
            report,
        })
        .collect();
    let node_id = fixture.owner.node_id;
    fixture
        .cp
        .record_tool_runs(&fixture.owner.token, ToolRunBatch { node_id, runs })
        .await
        .unwrap();
}

async fn stage_owner_remux(fixture: &WaitFixture) -> Result<PendingMedia, VoomError> {
    let input = owner_completion_input(&fixture.owner);
    let ticket = fixture
        .cp
        .tickets()
        .get(TicketId(1))
        .await
        .unwrap()
        .unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(&fixture.publisher),
        "test: owner publication",
    )
    .await
    .unwrap();
    let pending = stage_in_tx(
        &fixture.cp,
        &mut tx,
        &input,
        &ticket,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await?
    .unwrap();
    tx.commit().await.unwrap();
    Ok(pending)
}

#[tokio::test]
async fn a_media_job_cannot_complete_without_the_run_that_wrote_its_output() {
    use ToolRunPurpose::{IdentifyTracks, Remux};
    let fixture = owner_remux().await;
    for (purpose, output, exit_code) in [
        (IdentifyTracks, OWNER_OUTPUT, Some(0)),
        (Remux, "remux-stage/t1-other.mkv", Some(0)),
        (Remux, OWNER_OUTPUT, None),
        (Remux, OWNER_OUTPUT, Some(1)),
    ] {
        report_tool_run(&fixture, purpose, output, exit_code).await;
        let refused = stage_owner_remux(&fixture).await.err();
        assert!(
            matches!(&refused, Some(VoomError::Conflict(message))
                if message.contains("no record of the finished tool run")),
            "{purpose:?} {output} {exit_code:?}: {refused:?}"
        );
    }
    report_tool_run(&fixture, Remux, OWNER_OUTPUT, Some(0)).await;
    stage_owner_remux(&fixture).await.unwrap();
}

/// The record of a discarded encode, or of a sample, must not stand for the published file.
#[tokio::test]
async fn an_encode_for_a_quality_target_needs_the_run_of_its_last_encode() {
    use ToolRunPurpose::{Encode, Sample};
    let fixture = owner_remux().await;
    let encode = |name: &str| json!({"setting": 28, "written_as": name, "size_bytes": 1});
    let result = json!({"quality": {
        "setting_name": "crf", "tries": [],
        "encodes": [encode("voom-quality-a/encode-1.mkv"), encode("voom-quality-a/encode-2.mkv")]
    }});
    let outputs = [MediaPlannedOutput {
        storage_root_id: voom_core::StorageRootId(1),
        provider_relative_locator: ProviderRelativeLocator::new(OWNER_OUTPUT.to_owned()).unwrap(),
        overwrite: false,
    }];
    for (purpose, output, accepted) in [
        (Encode, OWNER_OUTPUT, false),
        (Encode, "voom-quality-a/encode-1.mkv", false),
        (Sample, "voom-quality-a/encode-2.mkv", false),
        (Encode, "voom-quality-a/encode-2.mkv", true),
    ] {
        report_tool_run(&fixture, purpose, output, Some(0)).await;
        let mut tx = voom_store::test_support::begin_test_tx(&fixture.publisher)
            .await
            .unwrap();
        let checked =
            require_tool_runs_in_tx(&fixture.cp, &mut tx, LeaseId(1), &outputs, &result).await;
        assert_eq!(
            checked.is_ok(),
            accepted,
            "{purpose:?} {output}: {checked:?}"
        );
    }
}

async fn owner_commit() -> OwnerCommit {
    let fixture = owner_remux().await;
    report_tool_run(&fixture, ToolRunPurpose::Remux, OWNER_OUTPUT, Some(0)).await;
    let pending = stage_owner_remux(&fixture).await.unwrap();
    let pool = &fixture.publisher;
    let commit = pending.commits[0];
    let mut tx = voom_store::tx::begin_read_only(&StorePool::wrap(pool), "test: owner intent")
        .await
        .unwrap();
    let intent = fixture
        .cp
        .artifact_commit_intents()
        .get_by_commit_record_in_tx(&mut tx, commit)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    OwnerCommit {
        fixture,
        commit,
        intent: intent.id,
        pin: intent.staging_location_id,
    }
}

/// The owner's remux completion: worker result plus attributed observations.
fn owner_completion_input(
    owner: &voom_test_support::commit_node::SimulatedOwnerNode,
) -> RemoteCompleteInput {
    let facts = json!({"size_bytes": 1024, "content_hash": "blake3:workflow-fixture"});
    let output = json!({"size_bytes": 2048, "content_hash": "blake3:owner-output"});
    let snapshot = json!({"container": {"format_name": "matroska"},
        "streams": [{"index": 0, "kind": "video", "codec_name": "hevc"}]});
    RemoteCompleteInput {
        node_id: owner.node_id,
        token: owner.token.clone(),
        incarnation_id: owner.incarnation_id,
        worker_id: WorkerId(1),
        lease_id: LeaseId(1),
        idempotency_key: "owner-completion".to_owned(),
        request_hash: "owner-completion-hash".to_owned(),
        result: json!({
            "status": "remuxed", "provider": "test", "provider_version": "1",
            "input_pre": facts, "input_post": facts, "output": output,
            "output_container": "mkv", "kept_snapshot_stream_ids": [],
            "default_snapshot_stream_ids": [],
            "agent_observed": {"input_pre": facts, "input_post": facts, "outputs": [{
                "provider_relative_locator": OWNER_OUTPUT, "facts": output,
                "probe": {"worker_id": 1, "result": {"status": "probed", "provider": "test", "provider_version": "1", "pre_probe": output, "post_probe": output,
                    "snapshot": snapshot}},
            }]},
        }),
    }
}

impl OwnerCommit {
    async fn authorize(&self) -> VoomError {
        self.fixture
            .cp
            .remote_authorize_commit_intent(
                crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
                    intent_id: self.intent,
                    node_id: self.fixture.owner.node_id,
                    token: self.fixture.owner.token.clone(),
                    incarnation_id: self.fixture.owner.incarnation_id,
                    idempotency_key: format!("owner-authorize-{}", self.intent),
                    request_hash: "owner-authorize-hash".to_owned(),
                },
            )
            .await
            .unwrap_err()
    }

    async fn sql(&self, sql: &str) {
        sqlx::raw_sql(sql)
            .execute(&self.fixture.publisher)
            .await
            .unwrap();
    }

    /// (intent state, record state, staging pin retired)
    async fn states(&self) -> (String, String, bool) {
        let pool = &self.fixture.publisher;
        let intent = sqlx::query_scalar("SELECT state FROM artifact_commit_intents WHERE id = ?")
            .bind(i64::try_from(self.intent.0).unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
        let record = sqlx::query_scalar("SELECT state FROM artifact_commit_records WHERE id = ?")
            .bind(i64::try_from(self.commit.0).unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
        let retired: Option<String> =
            sqlx::query_scalar("SELECT retired_at FROM file_locations WHERE id = ?")
                .bind(i64::try_from(self.pin.0).unwrap())
                .fetch_one(pool)
                .await
                .unwrap();
        (intent, record, retired.is_some())
    }
}

const RELEASE_LEASE: &str = "UPDATE leases SET state = 'released', release_reason = 'released', \
    released_at = '1970-01-01T00:00:00Z' WHERE id = 1";

fn untouched() -> (String, String, bool) {
    ("pending".to_owned(), "pending".to_owned(), false)
}

#[tokio::test]
async fn owner_backed_lost_lease_settles_through_prepared_association() {
    let owned = owner_commit().await;
    owned.sql(RELEASE_LEASE).await;
    let error = owned.authorize().await;
    assert!(matches!(error, VoomError::Conflict(_)), "{error}");
    assert_eq!(
        owned.states().await,
        ("aborted".to_owned(), "failed".to_owned(), true),
        "owner evidence must validate so the refused attempt releases its slot"
    );
}

/// #1370: nothing can finish a started commit after the lease of its job has ended, and its staged
/// copy kept every later run from using the source.
#[tokio::test]
async fn a_started_commit_can_be_given_up_only_after_the_lease_of_its_job_has_ended() {
    let applying = r#"{"kind":"applying","reported_at":"1970-01-01T00:00:00Z"}"#;
    let applied = r#"{"kind":"applied","observed":{"size_bytes":2048,"content_hash":"blake3:owner-output"},"reported_at":"1970-01-01T00:00:00Z"}"#;
    let expire = "UPDATE leases SET expires_at = '1970-01-01T00:00:00Z' WHERE id = 1";
    for (state, epoch, receipt, end_lease) in [
        ("authorized", 2, applying, RELEASE_LEASE),
        ("authorized", 3, applied, RELEASE_LEASE),
        ("recovery_required", 3, applying, RELEASE_LEASE),
        ("recovery_required", 4, applied, expire),
    ] {
        let owned = owner_commit().await;
        owned
            .sql(&format!(
                "UPDATE artifact_commit_intents SET state = '{state}', intent_epoch = {epoch}, \
                 receipt = '{receipt}', authorized_at = '1970-01-01T00:00:00Z', \
                 commit_fence = randomblob(32), \
                 terminal_at = iif('{state}' = 'recovery_required', '1970-01-01T00:00:00Z', NULL), \
                 owner_incarnation_id = (SELECT incarnation_id FROM node_incarnations \
                     WHERE node_id = owner_node_id)"
            ))
            .await;
        let cp = &owned.fixture.cp;
        let handle: i64 =
            sqlx::query_scalar("SELECT artifact_handle_id FROM artifact_commit_intents")
                .fetch_one(&owned.fixture.publisher)
                .await
                .unwrap();
        let handle = voom_core::ArtifactHandleId(u64::try_from(handle).unwrap());

        let error = cp.abort_commit(handle, owned.intent).await.unwrap_err();
        assert!(
            matches!(&error, VoomError::Conflict(message) if message.contains("can still be finished")),
            "{error}"
        );
        assert_eq!(
            owned.states().await,
            (state.to_owned(), "pending".to_owned(), false)
        );

        owned.sql(end_lease).await;
        let report = cp.abort_commit(handle, owned.intent).await.unwrap();

        assert!(report.target_may_exist);
        assert_eq!(
            owned.states().await,
            ("aborted".to_owned(), "failed".to_owned(), true),
            "{state} {receipt}"
        );
        let live: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM file_locations WHERE retired_at IS NULL \
             AND file_version_id = (SELECT source_file_version_id FROM artifact_commit_intents)",
        )
        .fetch_one(&owned.fixture.publisher)
        .await
        .unwrap();
        assert_eq!(live, 1, "only the source itself is left");
        let again = cp.abort_commit(handle, owned.intent).await.unwrap_err();
        assert!(matches!(&again, VoomError::Conflict(_)), "{again}");
    }
}

#[tokio::test]
async fn owner_backed_missing_source_precedes_scope_refusals() {
    for corruption in [
        "json_set(report, '$.remote_completion.source_location_id', 8999999)",
        "json_set(report, '$.remote_completion.source_file_version_id', 9000002)",
    ] {
        let owned = owner_commit().await;
        owned.sql("INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
            produced_from_version_id, created_at, retired_at, epoch) VALUES (9000002, 9000001, \
            'blake3:other', 1, 'ingest', NULL, '1970-01-01T00:00:00Z', NULL, 0)").await;
        owned.sql(RELEASE_LEASE).await;
        owned
            .sql(&format!(
                "UPDATE artifact_verifications SET report = {corruption}"
            ))
            .await;
        let error = owned.authorize().await;
        assert!(
            matches!(&error, VoomError::Database { .. }) && error.to_string().contains("source"),
            "{corruption}: {error}"
        );
        assert_eq!(owned.states().await, untouched(), "{corruption}");
    }
}

#[tokio::test]
async fn owner_backed_prepared_address_is_checked() {
    for case in ["unchanged-pin-locator", "moved-pin-root"] {
        let owned = owner_commit().await;
        if case == "unchanged-pin-locator" {
            owned
                .sql(
                    "UPDATE artifact_commit_records SET report = json_set(report, \
                '$.staging_rooted_address.provider_relative_locator', 'remux-stage/other.mkv')",
                )
                .await;
        } else {
            owned.sql(&format!(
                "CREATE TEMP TABLE moved_root AS SELECT * FROM library_roots WHERE id = 9000001;
                 UPDATE moved_root SET id = 9000002, provider_locator = provider_locator || '-moved';
                 INSERT INTO library_roots SELECT * FROM moved_root;
                 UPDATE file_locations SET storage_root_id = 9000002, epoch = epoch + 1 WHERE id = {};
                 UPDATE artifact_commit_records SET report = json_set(report, '$.staging_rooted_address.storage_root_id', 9000002);",
                owned.pin.0
            )).await;
        }
        let error = owned.authorize().await;
        assert!(
            matches!(&error, VoomError::Database { .. }) && error.to_string().contains("prepared"),
            "{case}: {error}"
        );
        assert_eq!(owned.states().await, untouched(), "{case}");
    }
}

/// Re-point ticket 1 at a synthesize-audio workflow operation over the owner
/// fixture's source, whose pinned snapshot carries one 6-channel source stream.
async fn synthesis_ticket(fixture: &WaitFixture) {
    let snapshot = json!({"container": "mkv", "streams": [
        {"id": "v-1", "index": 0, "kind": "video", "codec_name": "h264"},
        {"id": "a-1", "index": 1, "kind": "audio", "codec_name": "eac3", "channels": 6,
            "language": "eng", "disposition": {"default": true, "forced": false, "commentary": false}}
    ]});
    insert_synthesis_snapshot(fixture, &snapshot).await;
    let companion = voom_plan::planner::audio::synthesis_companion_id("node-synthesis", "a-1");
    set_synthesis_payload(fixture, json!({"type": "synthesize_audio", "target_codec": "aac", "container": "mkv",
        "source_media_snapshot_id": 9_100_001, "filter": {"type": "channels", "op": "gte", "value": 6},
        "target_channels": 2, "operation_id": "node-synthesis",
        "companions": [{"companion_id": companion, "source_snapshot_stream_id": "a-1",
            "source_provider_stream_index": 1, "result_snapshot_stream_id": companion}]})).await;
}

async fn insert_synthesis_snapshot(fixture: &WaitFixture, snapshot: &Value) {
    sqlx::query("INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES (9100001, 9000001, '1970-01-01T00:00:00Z', ?)")
        .bind(snapshot.to_string()).execute(&fixture.publisher).await.unwrap();
}

async fn set_synthesis_payload(fixture: &WaitFixture, audio_payload: Value) {
    let pinned = voom_store::repo::media::identity::SqliteIdentityRepo::get_media_snapshot(
        &fixture.cp.identity(),
        voom_core::MediaSnapshotId(9_100_001),
    )
    .await
    .unwrap()
    .unwrap();
    let selection = crate::audio::selection::transcode_selection_from_payload_and_snapshot(
        &audio_payload,
        &pinned,
    )
    .unwrap();
    let mut settings = json!({"target_codec": audio_payload["target_codec"], "profile": "default",
        "add_track": true, "target_channels": audio_payload["target_channels"]});
    if let Some(compatibility) = &selection.compatibility {
        settings["compatibility"] = json!(compatibility);
    }
    let dispatch = json!({
        "operation": "transcode_audio", "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 9_000_001, "provider_relative_locator": "workflow-fixture.mkv"},
        "expected": {"size_bytes": 1024, "content_hash": "blake3:workflow-fixture",
            "modified_at": null, "local_file_key": null},
        "output_container": "mkv",
        "output": {"storage_root_id": 9_000_001, "provider_relative_locator": "synth-stage/out.mkv",
            "overwrite": false},
        "selection": selection.selection,
        "settings": settings,
    });
    let payload = WorkflowTicketPayload::new_for_test(
        "workflow", "plan", "node", "branch", OperationKind::TranscodeAudio,
        json!({"source_file_version_id": 9_000_001, "source_location_id": 9_000_001,
            "source_storage_root_id": 9_000_001, "media_dispatch": dispatch, "audio": audio_payload}),
    )
    .to_ticket_payload()
    .unwrap();
    sqlx::query("UPDATE tickets SET kind = 'synthetic.workflow.operation.transcode_audio', payload = ? WHERE id = 1")
        .bind(payload.to_string()).execute(&fixture.publisher).await.unwrap();
}

/// Admit ticket 1's synthesis under `lease`, as remote acquisition does.
async fn admit_synthesis(cp: &ControlPlane, lease: LeaseId) -> Result<(), VoomError> {
    let ticket = cp.tickets().get(TicketId(1)).await?.unwrap();
    let lease = cp.leases().get(lease).await?.unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(cp.pool_for_test()),
        "test: admit synthesis",
    )
    .await?;
    let admitted =
        admit_audio_in_tx(cp, &mut tx, &ticket, &lease, OffsetDateTime::UNIX_EPOCH).await?;
    commit_tx(tx).await?;
    match admitted {
        AudioAdmission::Dispatch(_) => Ok(()),
        AudioAdmission::Refused(reason) => Err(VoomError::Conflict(reason)),
        AudioAdmission::Committed(_) => unreachable!("no synthesis was committed"),
    }
}

#[tokio::test]
async fn abandoned_synthesis_commit_readmits_a_fresh_generation() {
    let owned = owner_commit().await;
    synthesis_ticket(&owned.fixture).await;
    let cp = &owned.fixture.cp;
    admit_synthesis(cp, LeaseId(1)).await.unwrap();
    // Stage the admitted generation on the owner-published commit the way a
    // synthesis completion binds it; a genuine synthesis verification carries
    // no workflow ticket binding.
    owned.sql(&format!("
        UPDATE audio_synthesis_dispatch_attempts SET status = 'terminal', evidence_kind = 'terminal_response', evidence_at = '1970-01-01T00:00:00Z';
        UPDATE audio_synthesis_operations SET state = 'staged',
            staging_path = (SELECT staging_path FROM audio_synthesis_dispatch_attempts),
            expected_size_bytes = 2048, expected_checksum = 'blake3:owner-output', worker_result = '{{}}',
            artifact_handle_id = (SELECT artifact_handle_id FROM artifact_commit_intents WHERE id = {intent}),
            artifact_location_id = (SELECT v.artifact_location_id FROM artifact_verifications v JOIN artifact_commit_intents i ON i.verification_id = v.id WHERE i.id = {intent}),
            verification_id = (SELECT verification_id FROM artifact_commit_intents WHERE id = {intent}),
            probe_worker_id = 1, probe_payload = '{{}}';
        UPDATE audio_synthesis_companions SET result_provider_stream_index = 2, codec = 'aac', channels = 2,
            disposition_default = 0, disposition_forced = 0, disposition_commentary = 0, result_facts = '{{}}';
        UPDATE artifact_verifications SET workflow_ticket_id = NULL, workflow_lease_id = NULL
            WHERE id = (SELECT verification_id FROM artifact_commit_intents WHERE id = {intent});",
        intent = owned.intent.0)).await;
    let refused = admit_synthesis(cp, LeaseId(1)).await.unwrap_err();
    assert!(
        refused.to_string().contains("already dispatched"),
        "staged producer must refuse: {refused}"
    );

    let handle: i64 =
        sqlx::query_scalar("SELECT artifact_handle_id FROM artifact_commit_intents WHERE id = ?")
            .bind(i64::try_from(owned.intent.0).unwrap())
            .fetch_one(&owned.fixture.publisher)
            .await
            .unwrap();
    let report = cp
        .abort_commit(
            voom_core::ArtifactHandleId(u64::try_from(handle).unwrap()),
            owned.intent,
        )
        .await
        .unwrap();
    assert_eq!(
        report.state,
        voom_store::repo::media::artifacts::ArtifactCommitState::Failed
    );

    // The superseded lease's waiter and completion report the abandonment, not corruption.
    let waiter = PendingMedia {
        context: owned.fixture.pending.context.clone(),
        commits: vec![owned.commit],
    };
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), waiter.wait(cp))
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&error, VoomError::Conflict(message) if message.contains("publication stopped")),
        "{error}"
    );
    let ticket = cp.tickets().get(TicketId(1)).await.unwrap().unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(cp.pool_for_test()),
        "test: late completion",
    )
    .await
    .unwrap();
    let error = stage_in_tx(
        cp,
        &mut tx,
        &owner_completion_input(&owned.fixture.owner),
        &ticket,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await
    .err()
    .unwrap();
    drop(tx);
    assert!(
        matches!(&error, VoomError::Conflict(message) if message.contains("abandoned")),
        "{error}"
    );

    // A retry of the same key on a new lease dispatches exactly one fresh generation.
    owned.sql(RELEASE_LEASE).await;
    owned.sql("INSERT INTO leases (id,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds)
        VALUES (2,1,1,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z','1970-01-01T00:00:00Z',60)").await;
    admit_synthesis(cp, LeaseId(2)).await.unwrap();
    let (lease, directory): (i64, String) = sqlx::query_as(
        "SELECT dispatch_lease_id, attempt_directory FROM audio_synthesis_dispatch_attempts WHERE generation = 1")
        .fetch_one(&owned.fixture.publisher).await.unwrap();
    assert_eq!(lease, 2);
    assert!(directory.ends_with("generation-1"), "{directory}");
    let repeated = admit_synthesis(cp, LeaseId(2)).await.unwrap_err();
    assert!(
        repeated.to_string().contains("already dispatched"),
        "{repeated}"
    );
}

/// Complete the synthesis that `lease` holds with `bytes` as its staged output, and return the
/// handle of the commit that waits for the owner.
async fn complete_synthesis(
    fixture: &WaitFixture,
    lease: LeaseId,
    bytes: &[u8],
) -> (PendingMedia, voom_core::ArtifactHandleId) {
    let pool = &fixture.publisher;
    let root: String =
        sqlx::query_scalar("SELECT provider_locator FROM library_roots WHERE id = 9000001")
            .fetch_one(pool)
            .await
            .unwrap();
    let staging: String = sqlx::query_scalar(
        "SELECT staging_path FROM audio_synthesis_dispatch_attempts WHERE dispatch_lease_id = ?",
    )
    .bind(i64::try_from(lease.0).unwrap())
    .fetch_one(pool)
    .await
    .unwrap();
    tokio::fs::create_dir_all(std::path::Path::new(&staging).parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&staging, bytes).await.unwrap();
    let locator = staging
        .strip_prefix(&format!("{root}/"))
        .unwrap()
        .to_owned();
    report_lease_tool_run(fixture, lease, ToolRunPurpose::Encode, &locator, Some(0)).await;
    let input = synthesis_completion_input(fixture, lease, &locator, bytes);
    let ticket = fixture
        .cp
        .tickets()
        .get(TicketId(1))
        .await
        .unwrap()
        .unwrap();
    let mut tx =
        voom_store::tx::begin_read_then_write(&StorePool::wrap(pool), "test: complete synthesis")
            .await
            .unwrap();
    let pending = stage_in_tx(
        &fixture.cp,
        &mut tx,
        &input,
        &ticket,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    let handle: i64 =
        sqlx::query_scalar("SELECT artifact_handle_id FROM artifact_commit_records WHERE id = ?")
            .bind(i64::try_from(pending.commits[0].0).unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
    let handle = voom_core::ArtifactHandleId(u64::try_from(handle).unwrap());
    (pending, handle)
}

fn synthesis_completion_input(
    fixture: &WaitFixture,
    lease: LeaseId,
    locator: &str,
    bytes: &[u8],
) -> RemoteCompleteInput {
    let companion = voom_plan::planner::audio::synthesis_companion_id("node-synthesis", "a-1");
    let source = json!({"size_bytes": 1024, "content_hash": "blake3:workflow-fixture"});
    let output = json!(voom_test_support::commit_node::observed_facts(bytes));
    let disposition = json!({"default": false, "forced": false, "commentary": false});
    let snapshot = json!({"container": {"format_name": "matroska"}, "streams": [
        {"index": 0, "kind": "video", "codec_name": "h264"},
        {"index": 1, "kind": "audio", "codec_name": "eac3", "channels": 6, "language": "eng",
            "disposition": {"default": true, "forced": false, "commentary": false}},
        {"index": 2, "kind": "audio", "codec_name": "aac", "channels": 2, "language": "eng",
            "disposition": disposition}
    ]});
    RemoteCompleteInput {
        node_id: fixture.owner.node_id,
        token: fixture.owner.token.clone(),
        incarnation_id: fixture.owner.incarnation_id,
        worker_id: WorkerId(1),
        lease_id: lease,
        idempotency_key: format!("synthesis-completion-{lease}"),
        request_hash: format!("synthesis-completion-hash-{lease}"),
        result: json!({
            "artifact_access": {"validated": true, "owner_node_id": fixture.owner.node_id,
                "access_evidence": {"declaration": [{"target": {"kind": "storage_root",
                    "storage_root_id": 9_000_001}, "rights": ["read"]}],
                    "root_epochs": [{"storage_root_id": 9_000_001, "root_epoch": 1}]}},
            "status": "transcoded", "provider": "test", "provider_version": "1",
            "input_pre": source, "input_post": source, "output": output,
            "output_container": "mkv", "selected_snapshot_stream_ids": [companion],
            "output_audio_codecs": ["aac"],
            "selected_output_streams": [{"snapshot_stream_id": companion,
                "output_provider_stream_index": 2, "codec": "aac", "channels": 2,
                "language": "eng", "title": null, "default": false, "disposition": disposition}],
            "agent_observed": {"input_pre": source, "input_post": source, "outputs": [{
                "provider_relative_locator": locator, "facts": output,
                "probe": {"worker_id": 1, "result": {"status": "probed", "provider": "test",
                    "provider_version": "1", "pre_probe": output, "post_probe": output,
                    "snapshot": snapshot}},
            }]},
        }),
    }
}

async fn commit_target(fixture: &WaitFixture, pending: &PendingMedia) -> std::path::PathBuf {
    let target: String =
        sqlx::query_scalar("SELECT target_path FROM artifact_commit_records WHERE id = ?")
            .bind(i64::try_from(pending.commits[0].0).unwrap())
            .fetch_one(&fixture.publisher)
            .await
            .unwrap();
    target.into()
}

/// Authorize `intent` and journal that its owner is about to write.
async fn start_commit(
    fixture: &WaitFixture,
    intent_id: voom_core::ids::ArtifactCommitIntentId,
) -> crate::artifact::commit::intent::AuthorizeCommitOutcome {
    let owner = &fixture.owner;
    let outcome = fixture
        .cp
        .remote_authorize_commit_intent(
            crate::artifact::commit::intent::RemoteCommitAuthorizeInput {
                intent_id,
                node_id: owner.node_id,
                token: owner.token.clone(),
                incarnation_id: owner.incarnation_id,
                idempotency_key: format!("authorize-{intent_id}"),
                request_hash: format!("authorize-hash-{intent_id}"),
            },
        )
        .await
        .unwrap();
    fixture
        .cp
        .remote_report_commit_applying(crate::artifact::commit::intent::RemoteCommitApplyingInput {
            intent_id,
            node_id: owner.node_id,
            token: owner.token.clone(),
            incarnation_id: owner.incarnation_id,
            idempotency_key: format!("applying-{intent_id}"),
            request_hash: format!("applying-hash-{intent_id}"),
        })
        .await
        .unwrap();
    outcome
}

/// Publish as the owner node does: add the target, or refuse other bytes that are there.
async fn drive_commit(fixture: &WaitFixture, handle: voom_core::ArtifactHandleId) {
    use crate::artifact::commit::intent::{
        AppliedEvidence, CommitOutcomeEvidence, MismatchedEvidence, RemoteCommitCompleteInput,
        RemoteCommitOutcomeInput,
    };
    use voom_test_support::commit_node::observed_facts;

    let intent: i64 = sqlx::query_scalar(
        "SELECT id FROM artifact_commit_intents WHERE artifact_handle_id = ? AND state = 'pending'",
    )
    .bind(i64::try_from(handle.0).unwrap())
    .fetch_one(&fixture.publisher)
    .await
    .unwrap();
    let intent_id = voom_core::ids::ArtifactCommitIntentId(u64::try_from(intent).unwrap());
    let outcome = start_commit(fixture, intent_id).await;
    let root: String =
        sqlx::query_scalar("SELECT provider_locator FROM library_roots WHERE id = 9000001")
            .fetch_one(&fixture.publisher)
            .await
            .unwrap();
    let root = std::path::Path::new(&root);
    let staged = tokio::fs::read(root.join(&outcome.staging_provider_relative_locator))
        .await
        .unwrap();
    let target = root.join(&outcome.target_provider_relative_locator);
    let existing = tokio::fs::read(&target).await.ok();
    let applies = existing.as_ref().is_none_or(|bytes| *bytes == staged);
    let evidence = if applies {
        tokio::fs::create_dir_all(target.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&target, &staged).await.unwrap();
        CommitOutcomeEvidence::Applied(AppliedEvidence {
            observed: observed_facts(&staged),
        })
    } else {
        CommitOutcomeEvidence::Mismatched(MismatchedEvidence {
            reason: "target already exists with different bytes".to_owned(),
            observed: existing.as_deref().map(observed_facts),
        })
    };
    let owner = &fixture.owner;
    fixture
        .cp
        .remote_report_commit_outcome(RemoteCommitOutcomeInput {
            intent_id,
            node_id: owner.node_id,
            token: owner.token.clone(),
            incarnation_id: owner.incarnation_id,
            idempotency_key: format!("outcome-{intent_id}"),
            request_hash: format!("outcome-hash-{intent_id}"),
            evidence,
        })
        .await
        .unwrap();
    if applies {
        fixture
            .cp
            .remote_complete_commit_intent(RemoteCommitCompleteInput {
                intent_id,
                node_id: owner.node_id,
                token: owner.token.clone(),
                incarnation_id: owner.incarnation_id,
                idempotency_key: format!("complete-{intent_id}"),
                request_hash: format!("complete-hash-{intent_id}"),
                fence_hex: outcome.fence_hex,
            })
            .await
            .unwrap();
    }
}

/// The step was abandoned after its file was written. The next generation encodes other bytes,
/// so it must not meet that file, which VOOM no longer records and must not replace.
#[tokio::test]
async fn synthesis_rerun_publishes_beside_the_file_of_an_abandoned_generation() {
    let fixture = owner_remux().await;
    let (pool, cp) = (&fixture.publisher, &fixture.cp);
    let library = tempfile::tempdir().unwrap();
    let root = library.path().canonicalize().unwrap();
    sqlx::query("UPDATE library_roots SET provider_locator = ? WHERE id = 9000001")
        .bind(root.to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
    synthesis_ticket(&fixture).await;
    admit_synthesis(cp, LeaseId(1)).await.unwrap();
    let (pending, handle) = complete_synthesis(&fixture, LeaseId(1), b"first encode").await;
    let stored: String = sqlx::query_scalar("SELECT target_path FROM audio_synthesis_operations")
        .fetch_one(pool)
        .await
        .unwrap();
    let leftover = commit_target(&fixture, &pending).await;
    assert_eq!(
        leftover,
        std::path::Path::new(&stored),
        "a first generation publishes where the operation always did"
    );

    // The owner wrote the file, and the job lost its lease before it could report it.
    let intent: i64 = sqlx::query_scalar("SELECT id FROM artifact_commit_intents")
        .fetch_one(pool)
        .await
        .unwrap();
    let intent = voom_core::ids::ArtifactCommitIntentId(u64::try_from(intent).unwrap());
    start_commit(&fixture, intent).await;
    tokio::fs::create_dir_all(leftover.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&leftover, b"first encode").await.unwrap();
    fixture.sql_release_lease_and_hold(2).await;
    cp.abort_commit(handle, intent).await.unwrap();
    sqlx::query(
        "INSERT INTO artifact_access_plans (lease_id, ticket_id, worker_id, node_id, \
         owner_node_id, access_evidence, status, created_at, updated_at) \
         SELECT 2, ticket_id, worker_id, node_id, owner_node_id, access_evidence, status, \
         created_at, updated_at FROM artifact_access_plans WHERE lease_id = 1",
    )
    .execute(pool)
    .await
    .unwrap();

    admit_synthesis(cp, LeaseId(2)).await.unwrap();
    let (pending, handle) = complete_synthesis(&fixture, LeaseId(2), b"second encode").await;
    let target = commit_target(&fixture, &pending).await;
    // A completion sent again after a restart finds the same commit and target.
    let (replayed, _) = complete_synthesis(&fixture, LeaseId(2), b"second encode").await;
    assert_eq!(replayed.commits, pending.commits);
    drive_commit(&fixture, handle).await;

    let state: String =
        sqlx::query_scalar("SELECT state FROM artifact_commit_records WHERE id = ?")
            .bind(i64::try_from(pending.commits[0].0).unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        state, "committed",
        "leftover {leftover:?}, target {target:?}"
    );
    assert_eq!(tokio::fs::read(&target).await.unwrap(), b"second encode");
    assert_eq!(tokio::fs::read(&leftover).await.unwrap(), b"first encode");
    let operation: String = sqlx::query_scalar("SELECT state FROM audio_synthesis_operations")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(operation, "committed");
}

impl WaitFixture {
    /// Release lease 1 and hold `lease` on ticket 1 for the same worker.
    async fn sql_release_lease_and_hold(&self, lease: i64) {
        sqlx::raw_sql(RELEASE_LEASE)
            .execute(&self.publisher)
            .await
            .unwrap();
        sqlx::query("INSERT INTO leases (id,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds)
            VALUES (?,1,1,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z','1970-01-01T00:00:00Z',60)")
            .bind(lease).execute(&self.publisher).await.unwrap();
    }
}

/// Re-point ticket 1 at an extract-audio workflow operation over the waiter
/// fixture's source, whose pinned snapshot carries one non-commentary audio stream.
async fn extraction_ticket(fixture: &WaitFixture) {
    extraction_ticket_of(fixture, &[("a-1", "eng")]).await;
}

/// [`extraction_ticket`] over a snapshot with one audio stream of each `(id, language)`.
async fn extraction_ticket_of(fixture: &WaitFixture, audio: &[(&str, &str)]) {
    let video = json!({"id": "v-1", "index": 0, "kind": "video", "codec_name": "h264"});
    let audio = (1..).zip(audio).map(|(index, (id, language))| {
        json!({"id": id, "index": index, "kind": "audio", "codec_name": "eac3", "channels": 6,
            "language": language,
            "disposition": {"default": index == 1, "forced": false, "commentary": false}})
    });
    let streams: Vec<_> = std::iter::once(video).chain(audio).collect();
    let snapshot = json!({"container": "mkv", "streams": streams});
    sqlx::query("INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES (9100001, 9000001, '1970-01-01T00:00:00Z', ?)")
        .bind(snapshot.to_string()).execute(&fixture.publisher).await.unwrap();
    plan_extraction_ticket(fixture, "node-extraction").await;
}

/// Give ticket 1 the extraction of the snapshot's only audio stream, planned as `operation_id`.
async fn plan_extraction_ticket(fixture: &WaitFixture, operation_id: &str) {
    let pinned = voom_store::repo::media::identity::SqliteIdentityRepo::get_media_snapshot(
        &fixture.cp.identity(),
        voom_core::MediaSnapshotId(9_100_001),
    )
    .await
    .unwrap()
    .unwrap();
    let outputs = voom_plan::planner::audio::extract_audio_outputs(
        &crate::media_snapshot::planning_input(1, &pinned),
        None,
        operation_id,
        "opus",
    )
    .unwrap();
    let dispatched: Vec<_> = (1..)
        .zip(&outputs)
        .map(|(index, output)| {
            let number = if index == 1 {
                String::new()
            } else {
                index.to_string()
            };
            let locator = format!("extract-stage/out{number}.eng.opus");
            json!({"output_id": output.output_id,
                "selection": {"snapshot_stream_id": output.source_snapshot_stream_id,
                    "provider_stream_index": index},
                "audio_codec": "opus",
                "output": {"storage_root_id": 9_000_001, "provider_relative_locator": locator,
                    "overwrite": false}})
        })
        .collect();
    let audio_payload = json!({"type": "extract_audio", "target_codec": "opus", "container": "ogg",
        "source_media_snapshot_id": 9_100_001, "operation_id": operation_id,
        "outputs": outputs});
    let dispatch = json!({
        "operation": "extract_audio", "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 9_000_001, "provider_relative_locator": "workflow-fixture.mkv"},
        "expected": {"size_bytes": 1024, "content_hash": "blake3:workflow-fixture",
            "modified_at": null, "local_file_key": null},
        "output_container": "ogg",
        "outputs": dispatched,
    });
    let payload = WorkflowTicketPayload::new_for_test(
        "workflow", "plan", "node", "branch", OperationKind::ExtractAudio,
        json!({"source_file_version_id": 9_000_001, "source_location_id": 9_000_001,
            "source_storage_root_id": 9_000_001, "media_dispatch": dispatch, "audio": audio_payload}),
    )
    .to_ticket_payload()
    .unwrap();
    sqlx::query("UPDATE tickets SET kind = 'synthetic.workflow.operation.extract_audio', payload = ? WHERE id = 1")
        .bind(payload.to_string()).execute(&fixture.publisher).await.unwrap();
}

/// Admit ticket 1's extraction under `lease`, as remote acquisition does, and
/// return the output locators of the dispatch handed to the encoder.
async fn admit_extraction(cp: &ControlPlane, lease: LeaseId) -> Result<Vec<String>, VoomError> {
    let ticket = cp.tickets().get(TicketId(1)).await?.unwrap();
    let lease = cp.leases().get(lease).await?.unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(cp.pool_for_test()),
        "test: admit extraction",
    )
    .await?;
    let admitted =
        admit_audio_in_tx(cp, &mut tx, &ticket, &lease, OffsetDateTime::UNIX_EPOCH).await?;
    commit_tx(tx).await?;
    let payload = match admitted {
        AudioAdmission::Dispatch(payload) => payload,
        AudioAdmission::Refused(reason) => return Err(VoomError::Conflict(reason)),
        AudioAdmission::Committed(_) => unreachable!("no extraction was committed"),
    };
    let outputs = payload["rendered_payload"]["media_dispatch"]["outputs"]
        .as_array()
        .unwrap();
    Ok(outputs
        .iter()
        .map(|output| {
            output["output"]["provider_relative_locator"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect())
}

/// (key, state, claim lease, attempt directory) of every extraction operation and
/// attempt, by id; an operation planned without an attempt shows a `None` directory.
async fn extraction_operations(
    pool: &sqlx::SqlitePool,
) -> Vec<(String, String, Option<i64>, Option<String>)> {
    sqlx::query_as(
        "SELECT operation.operation_key, operation.state, operation.claim_lease_id, \
         attempt.attempt_directory FROM audio_extract_operations operation \
         LEFT JOIN audio_extract_dispatch_attempts attempt ON attempt.operation_id = operation.id \
         ORDER BY operation.id, attempt.generation",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A completion is matched by the lease that sent it, as [`audio::resolve_in_tx`] does.
async fn begin_read(cp: &ControlPlane) -> voom_store::tx::StoreTx<'static> {
    voom_store::tx::begin_read_only(&StorePool::wrap(cp.pool_for_test()), "test: find claim")
        .await
        .unwrap()
}

/// #1264: a new attempt starts over in its own folder, but only once the lease of the attempt
/// before it has ended.
#[tokio::test]
async fn an_extraction_starts_over_once_the_lease_of_its_attempt_has_ended() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    let first = admit_extraction(cp, LeaseId(1)).await.unwrap();
    let before = extraction_operations(&fixture.publisher).await;
    assert_eq!(before.len(), 1, "{before:?}");

    let refused = admit_extraction(cp, LeaseId(1)).await.unwrap_err();
    assert!(
        matches!(&refused, VoomError::Conflict(message) if message.contains("already dispatched")),
        "{refused}"
    );
    assert_eq!(
        extraction_operations(&fixture.publisher).await,
        before,
        "a refused admission plans, claims, and dispatches nothing"
    );

    fixture.sql_release_lease_and_hold(2).await;
    let second = admit_extraction(cp, LeaseId(2)).await.unwrap();
    assert_ne!(first, second);
    let after = extraction_operations(&fixture.publisher).await;
    assert_eq!(after.len(), 2, "one operation with two attempts: {after:?}");
    for (attempt, (key, state, claim, directory)) in after.iter().enumerate() {
        assert_eq!((key, state.as_str()), (&before[0].0, "planned"));
        assert_eq!(*claim, Some(2), "the old lease can no longer publish");
        let folder = format!("/generation-{attempt}");
        assert!(directory.as_ref().unwrap().ends_with(&folder), "{after:?}");
    }
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM audio_extract_dispatch_attempts ORDER BY generation",
    )
    .fetch_all(&fixture.publisher)
    .await
    .unwrap();
    assert_eq!(statuses, ["quarantined", "active"]);
    let mut tx = begin_read(cp).await;
    let claimed = SqliteAudioExtractOperationRepo::claimed_for_lease_in_tx;
    assert!(claimed(&mut tx, LeaseId(1)).await.unwrap().is_none());
    assert!(claimed(&mut tx, LeaseId(2)).await.unwrap().is_some());
}

#[tokio::test]
async fn a_synthesis_starts_over_once_the_lease_of_its_attempt_has_ended() {
    for rescanned in [false, true] {
        let owned = owner_commit().await;
        synthesis_ticket(&owned.fixture).await;
        let cp = &owned.fixture.cp;
        admit_synthesis(cp, LeaseId(1)).await.unwrap();
        admit_synthesis(cp, LeaseId(1)).await.unwrap_err();

        if rescanned {
            owned.sql(RESCAN).await;
            let refused = admit_synthesis(cp, LeaseId(1)).await.unwrap_err();
            assert!(
                refused.to_string().contains("already dispatched"),
                "{refused}"
            );
            let snapshot: i64 = sqlx::query_scalar(
                "SELECT source_media_snapshot_id FROM audio_synthesis_operations",
            )
            .fetch_one(&owned.fixture.publisher)
            .await
            .unwrap();
            assert_eq!(snapshot, 9_100_001, "a refused step changes nothing");
        }
        owned.fixture.sql_release_lease_and_hold(2).await;
        admit_synthesis(cp, LeaseId(2)).await.unwrap();
        let attempts: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT dispatch_lease_id, status, attempt_directory \
             FROM audio_synthesis_dispatch_attempts ORDER BY generation",
        )
        .fetch_all(&owned.fixture.publisher)
        .await
        .unwrap();
        let [first, second] = attempts.as_slice() else {
            unreachable!("one attempt for each lease: {attempts:?}");
        };
        assert_eq!((first.0, first.1.as_str()), (1, "quarantined"));
        assert_eq!((second.0, second.1.as_str()), (2, "active"));
        assert!(second.2.ends_with("/generation-1"), "{second:?}");

        let mut tx = begin_read(cp).await;
        let claimed = SqliteAudioSynthesisOperationRepo::claimed_for_lease_in_tx;
        assert!(claimed(&mut tx, LeaseId(1)).await.unwrap().is_none());
        let (record, _) = claimed(&mut tx, LeaseId(2)).await.unwrap().unwrap();
        let snapshot = if rescanned { 9_100_002 } else { 9_100_001 };
        assert_eq!(record.operation.source_media_snapshot_id.0, snapshot);
    }
}

#[tokio::test]
async fn an_added_track_with_changed_settings_is_new_work() {
    let states = [
        "UPDATE audio_synthesis_operations SET state = 'planned'",
        "UPDATE audio_synthesis_operations SET state = 'staged'",
        "UPDATE audio_synthesis_operations SET state = 'committed', \
         finished_at = '1970-01-01T00:00:00Z'",
    ];
    let changes = [
        ("\"target_codec\":\"aac\"", "\"target_codec\":\"ac3\""),
        ("\"target_channels\":2", "\"target_channels\":1"),
    ];
    for state in states {
        for (before, after) in changes {
            for earlier_version in [false, true] {
                let case = format!("{state}, {after}, earlier version: {earlier_version}");
                let owned = owner_commit().await;
                synthesis_ticket(&owned.fixture).await;
                let cp = &owned.fixture.cp;
                admit_synthesis(cp, LeaseId(1)).await.unwrap();
                if earlier_version {
                    use_key_of_earlier_version(&owned).await;
                }
                owned.sql(state).await;
                owned.fixture.sql_release_lease_and_hold(2).await;
                let old = synthesis_operations(&owned).await;
                owned
                    .sql(&format!(
                        "UPDATE tickets SET payload = replace(payload, '{before}', '{after}')"
                    ))
                    .await;

                admit_synthesis(cp, LeaseId(2)).await.unwrap();

                let all = synthesis_operations(&owned).await;
                let [first, second] = all.as_slice() else {
                    unreachable!("{case}: one operation for each setting: {all:?}");
                };
                assert_eq!(first, &old[0], "{case}: the old one is unchanged");
                assert_ne!(first.target_path, second.target_path, "{case}");
                assert_eq!((second.generation, second.lease), (0, Some(2)), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_track_for_compatibility_is_other_work_than_the_same_added_track() {
    let owned = owner_commit().await;
    let disposition = json!({"default": true, "forced": false, "commentary": false});
    let snapshot = json!({"container": "mkv", "streams": [
        {"id": "v-1", "index": 0, "kind": "video", "codec_name": "h264"},
        {"id": "a-1", "index": 1, "kind": "audio", "codec_name": "flac", "channels": 8,
            "channel_layout": "7.1", "language": "eng", "disposition": disposition}
    ]});
    insert_synthesis_snapshot(&owned.fixture, &snapshot).await;
    let companion = voom_plan::planner::audio::synthesis_companion_id("node-synthesis", "a-1");
    let added = json!({"type": "synthesize_audio", "target_codec": "eac3", "container": "mkv",
        "source_media_snapshot_id": 9_100_001, "target_channels": 6,
        "filter": {"type": "channels", "op": "gte", "value": 8},
        "operation_id": "node-synthesis",
        "companions": [{"companion_id": companion, "source_snapshot_stream_id": "a-1",
            "source_provider_stream_index": 1, "result_snapshot_stream_id": companion}]});
    let mut compatible = added.clone();
    compatible["type"] = json!("ensure_audio_compatibility");
    compatible.as_object_mut().unwrap().remove("filter");
    compatible["compatibility"] = json!({
        "source_snapshot_stream_id": "a-1", "source_provider_stream_index": 1,
        "source_channels": 8, "source_channel_layout": "7.1",
        "target_channel_layout": "5.1(side)", "result_snapshot_stream_id": companion,
        "retained_streams": [{"snapshot_stream_id": "v-1", "provider_stream_index": 0},
            {"snapshot_stream_id": "a-1", "provider_stream_index": 1}]});

    set_synthesis_payload(&owned.fixture, added).await;
    admit_synthesis(&owned.fixture.cp, LeaseId(1))
        .await
        .unwrap();
    owned.fixture.sql_release_lease_and_hold(2).await;
    set_synthesis_payload(&owned.fixture, compatible).await;
    admit_synthesis(&owned.fixture.cp, LeaseId(2))
        .await
        .unwrap();

    let all = synthesis_operations(&owned).await;
    let [first, second] = all.as_slice() else {
        unreachable!("one operation for each kind: {all:?}");
    };
    assert_ne!(first.key, second.key);
}

const EARLIER_KEY: &str = "synthesize:9000001:node-synthesis";

/// Stores the only operation as VOOM did before #1269, when keys did not name the settings.
async fn use_key_of_earlier_version(owned: &OwnerCommit) {
    let created = &synthesis_operations(owned).await[0];
    assert!(
        created.key.starts_with(&format!("{EARLIER_KEY}:")),
        "{created:?}"
    );
    let token = |key: &str| blake3::hash(key.as_bytes()).to_hex()[..16].to_owned();
    let (new, earlier) = (token(&created.key), token(EARLIER_KEY));
    owned
        .sql(&format!(
            "UPDATE audio_synthesis_operations SET operation_key = '{EARLIER_KEY}', \
             target_path = replace(target_path, '{new}', '{earlier}')"
        ))
        .await;
}

#[tokio::test]
async fn an_added_track_finds_its_operation_under_the_key_of_an_earlier_version() {
    let owned = owner_commit().await;
    synthesis_ticket(&owned.fixture).await;
    let cp = &owned.fixture.cp;
    admit_synthesis(cp, LeaseId(1)).await.unwrap();
    use_key_of_earlier_version(&owned).await;
    owned.fixture.sql_release_lease_and_hold(2).await;

    admit_synthesis(cp, LeaseId(2)).await.unwrap();

    let all = synthesis_operations(&owned).await;
    let [found] = all.as_slice() else {
        unreachable!("the earlier operation goes on: {all:?}");
    };
    assert_eq!((found.key.as_str(), found.generation), (EARLIER_KEY, 1));
}

#[derive(Debug, PartialEq)]
struct SynthesisRow {
    key: String,
    target_path: String,
    state: String,
    generation: i64,
    lease: Option<i64>,
}

async fn synthesis_operations(owned: &OwnerCommit) -> Vec<SynthesisRow> {
    let rows: Vec<(String, String, String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT operation_key, target_path, state, dispatch_generation, claim_lease_id \
         FROM audio_synthesis_operations ORDER BY id",
    )
    .fetch_all(&owned.fixture.publisher)
    .await
    .unwrap();
    rows.into_iter()
        .map(
            |(key, target_path, state, generation, lease)| SynthesisRow {
                key,
                target_path,
                state,
                generation,
                lease,
            },
        )
        .collect()
}

/// Every scan makes a new snapshot, and the next plan names that one.
const RESCAN: &str = "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
    SELECT 9100002, file_version_id, '1970-01-02T00:00:00Z', payload \
    FROM media_snapshots WHERE id = 9100001; \
    UPDATE tickets SET payload = replace(payload, '9100001', '9100002')";

#[tokio::test]
async fn an_extraction_starts_over_after_a_rescan() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    admit_extraction(&fixture.cp, LeaseId(1)).await.unwrap();
    fixture.sql_release_lease_and_hold(2).await;
    sqlx::raw_sql(RESCAN)
        .execute(&fixture.publisher)
        .await
        .unwrap();

    admit_extraction(&fixture.cp, LeaseId(2)).await.unwrap();
    let operations = extraction_operations(&fixture.publisher).await;
    let [first, second] = operations.as_slice() else {
        unreachable!("a new scan plans a new operation: {operations:?}");
    };
    assert_eq!((first.2, second.2), (Some(1), Some(2)));
    assert_ne!(first.3, second.3, "each has its own folder");
}

/// The end of the lease does not free an output that is already being published.
#[tokio::test]
async fn an_audio_step_in_publication_is_refused_after_its_lease_has_ended() {
    for state in ["staged", "prepared"] {
        let fixture = waiter_fixture().await;
        extraction_ticket(&fixture).await;
        admit_extraction(&fixture.cp, LeaseId(1)).await.unwrap();
        sqlx::query("UPDATE audio_extract_operations SET state = ?")
            .bind(state)
            .execute(&fixture.publisher)
            .await
            .unwrap();
        let before = extraction_operations(&fixture.publisher).await;
        fixture.sql_release_lease_and_hold(2).await;
        let refused = admit_extraction(&fixture.cp, LeaseId(2)).await.unwrap_err();
        assert!(
            refused.to_string().contains("already dispatched"),
            "{refused}"
        );
        assert_eq!(extraction_operations(&fixture.publisher).await, before);
    }

    let owned = owner_commit().await;
    synthesis_ticket(&owned.fixture).await;
    admit_synthesis(&owned.fixture.cp, LeaseId(1))
        .await
        .unwrap();
    owned
        .sql("UPDATE audio_synthesis_operations SET state = 'staged'")
        .await;
    owned.fixture.sql_release_lease_and_hold(2).await;
    let refused = admit_synthesis(&owned.fixture.cp, LeaseId(2))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("already dispatched"),
        "{refused}"
    );
}

/// #1264: a refused audio step fails alone. As an error of the request it stopped the node agent.
#[tokio::test]
async fn a_refused_audio_step_fails_alone_and_the_worker_gets_other_work() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    let pool = &fixture.publisher;
    admit_extraction(cp, LeaseId(1)).await.unwrap();
    let before = extraction_operations(pool).await;
    voom_store::test_support::set_test_storage_root_self_defaults(pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        r#"
        INSERT INTO scheduler_node_limits (node_id, max_parallel_leases, created_at, updated_at)
        VALUES (9000001, 4, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO worker_capabilities (worker_id, operation, codecs, hardware, artifact_access, extra)
        VALUES (1, 'extract_audio', '[]', '[]', '["shared_mount"]', '{}');
        INSERT INTO worker_grants (worker_id, can_execute, can_access_read, can_access_write, denies, max_parallel)
        VALUES (1, '["extract_audio"]', '[]', '[]', '[]', '{"extract_audio": 4}');
        INSERT INTO tickets (id,job_id,kind,state,priority,payload,next_eligible_at,created_at,state_changed_at)
        SELECT 2,1,kind,'ready',5,payload,next_eligible_at,created_at,state_changed_at FROM tickets WHERE id = 1;
        "#,
    )
    .execute(pool)
    .await
    .unwrap();
    plan_extraction_ticket(&fixture, "node-other").await;
    sqlx::raw_sql(
        "INSERT INTO tickets \
         (id,job_id,kind,state,priority,payload,next_eligible_at,created_at,state_changed_at) \
         SELECT 3,1,kind,'ready',0,payload,next_eligible_at,created_at,state_changed_at \
         FROM tickets WHERE id = 1",
    )
    .execute(pool)
    .await
    .unwrap();

    let outcome = cp
        .remote_acquire(
            crate::cases::execution::remote_execution::RemoteAcquireInput {
                node_id: fixture.owner.node_id,
                token: fixture.owner.token.clone(),
                incarnation_id: fixture.owner.incarnation_id,
                worker_id: WorkerId(1),
                idempotency_key: "refused-audio".to_owned(),
                request_hash: "refused-audio".to_owned(),
                lease_ttl_seconds: 60,
            },
        )
        .await
        .unwrap();

    let crate::cases::execution::remote_execution::RemoteAcquireOutcome::Leased(dispatch) = outcome
    else {
        unreachable!("the other step is ready: {outcome:?}");
    };
    assert_eq!(dispatch.ticket_id, TicketId(3));
    let refused = cp.tickets().get(TicketId(2)).await.unwrap().unwrap();
    assert_eq!(
        refused.state,
        voom_store::repo::execution::tickets::TicketState::Failed
    );
    let reason: String = sqlx::query_scalar(
        "SELECT json_extract(payload, '$.reason') FROM events \
         WHERE kind = 'ticket.failed_terminal' AND subject_id = 2",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(reason.contains("already dispatched"), "{reason}");
    assert_eq!(extraction_operations(pool).await[..1], before);
}

/// The operation key and the committed target must not name the job: a second job over
/// the same source has to find the first job's operation.
#[tokio::test]
async fn extraction_in_a_later_job_finds_the_earlier_operation() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    let plan_in_workflow = async |workflow: &str| {
        let dir = ticket_output_dir(workflow, "policy-node-1", "root");
        sqlx::query(
            "UPDATE tickets SET payload = json_set(payload, \
             '$.rendered_payload.media_dispatch.outputs[0].output.provider_relative_locator', ?) \
             WHERE id = 1",
        )
        .bind(format!("{dir}/out.eng.opus"))
        .execute(&fixture.publisher)
        .await
        .unwrap();
    };

    plan_in_workflow("workflow-1-file-1-phase-0").await;
    admit_extraction(cp, LeaseId(1)).await.unwrap();
    let before = extraction_operations(&fixture.publisher).await;
    assert_eq!(before.len(), 1, "{before:?}");
    let target: String =
        sqlx::query_scalar("SELECT target_path FROM audio_extract_operation_outputs")
            .fetch_one(&fixture.publisher)
            .await
            .unwrap();
    assert!(!target.contains("workflow-1"), "{target}");

    fixture.sql_release_lease_and_hold(2).await;
    plan_in_workflow("workflow-2-file-1-phase-0").await;
    admit_extraction(cp, LeaseId(2)).await.unwrap();
    let after = extraction_operations(&fixture.publisher).await;
    assert_eq!(after.len(), 2, "one operation with two attempts: {after:?}");
    assert!(after.iter().all(|row| row.0 == before[0].0), "{after:?}");
}

/// #1236: sources in different folders can share a file name.
#[tokio::test]
async fn same_named_sources_extract_to_different_targets() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    admit_extraction(cp, LeaseId(1)).await.unwrap();

    // A second source with its own snapshot, planned with the same output name.
    let pool = &fixture.publisher;
    let other = voom_store::test_support::seed_synthetic_rooted_locations(pool, 9_200_000, 1)
        .await
        .unwrap()[0]
        .0;
    sqlx::query(
        "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
         SELECT 9200001, ?, probed_at, payload FROM media_snapshots WHERE id = 9100001",
    )
    .bind(i64::try_from(other.0).unwrap())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE tickets SET payload = json_set(payload, \
         '$.rendered_payload.source_file_version_id', ?, \
         '$.rendered_payload.audio.source_media_snapshot_id', 9200001) WHERE id = 1",
    )
    .bind(i64::try_from(other.0).unwrap())
    .execute(pool)
    .await
    .unwrap();
    fixture.sql_release_lease_and_hold(2).await;
    admit_extraction(cp, LeaseId(2)).await.unwrap();

    let targets = extraction_targets(pool).await;
    assert_eq!(targets.len(), 2, "{targets:?}");
    assert_ne!(targets[0], targets[1]);
    for target in &targets {
        assert!(target.ends_with("/out.eng.opus"), "{target}");
    }
}

async fn extraction_targets(pool: &sqlx::SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT target_path FROM audio_extract_operation_outputs ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// #1236: a database can hold an operation that was planned at the shared target used
/// before. Its key and target must still be recognized, or a second encoder starts.
#[tokio::test]
async fn extraction_recorded_at_the_old_shared_target_is_found_again() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    let pool = &fixture.publisher;
    admit_extraction(cp, LeaseId(1)).await.unwrap();
    let root: String =
        sqlx::query_scalar("SELECT provider_locator FROM library_roots WHERE id = 9000001")
            .fetch_one(pool)
            .await
            .unwrap();
    let old_target = std::path::Path::new(&root)
        .join(".committed/audio/extract-stage/out.eng.opus")
        .to_string_lossy()
        .into_owned();
    let mut hash = Sha256::new();
    for field in ["9000001", "9100001", "node-extraction", &old_target] {
        hash.update(format!("{}:{field}", field.len()));
    }
    let before = extraction_operations(pool).await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].0, format!("{:x}", hash.finalize()));
    sqlx::query("UPDATE audio_extract_operation_outputs SET target_path = ?")
        .bind(&old_target)
        .execute(pool)
        .await
        .unwrap();

    fixture.sql_release_lease_and_hold(2).await;
    admit_extraction(cp, LeaseId(2)).await.unwrap();

    let after = extraction_operations(pool).await;
    assert_eq!(after.len(), 2, "one operation with two attempts: {after:?}");
    assert!(after.iter().all(|row| row.0 == before[0].0), "{after:?}");
    assert_eq!(extraction_targets(pool).await, [old_target]);
}

/// Versions of one file share a folder, so that promotion can drop it. A name that an
/// earlier scan or operation holds goes to the next kind of folder.
#[tokio::test]
async fn extraction_folder_is_shared_by_a_file_until_a_name_is_held() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    let pool = &fixture.publisher;
    admit_extraction(cp, LeaseId(1)).await.unwrap();

    for (lease, operation, name) in [
        (2, "node-a", "other"),
        (3, "node-b", "out"),
        (4, "node-c", "out"),
    ] {
        plan_extraction_ticket(&fixture, operation).await;
        sqlx::query(
            "UPDATE tickets SET payload = json_set(payload, \
             '$.rendered_payload.media_dispatch.outputs[0].output.provider_relative_locator', ?) \
             WHERE id = 1",
        )
        .bind(format!("extract-stage/{name}.eng.opus"))
        .execute(pool)
        .await
        .unwrap();
        fixture.sql_release_lease_and_hold(lease).await;
        admit_extraction(cp, LeaseId(u64::try_from(lease).unwrap()))
            .await
            .unwrap();
    }

    let targets = extraction_targets(pool).await;
    let folders = targets
        .iter()
        .map(|target| target.rsplit('/').nth(1).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(folders.len(), 4, "{targets:?}");
    assert!(folders[0].starts_with("file-"), "{targets:?}");
    assert_eq!(folders[0], folders[1]);
    assert!(folders[2].starts_with("scan-"), "{targets:?}");
    assert!(folders[3].starts_with("operation-"), "{targets:?}");
}

/// A moved staging root means a new place to publish, not a drift of the old operation.
#[tokio::test]
async fn extraction_after_the_staging_root_moved_is_a_new_operation() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let pool = &fixture.publisher;
    admit_extraction(&fixture.cp, LeaseId(1)).await.unwrap();
    sqlx::query("UPDATE library_roots SET provider_locator = '/moved' WHERE id = 9000001")
        .execute(pool)
        .await
        .unwrap();
    fixture.sql_release_lease_and_hold(2).await;
    admit_extraction(&fixture.cp, LeaseId(2)).await.unwrap();

    let targets = extraction_targets(pool).await;
    assert_eq!(targets.len(), 2, "{targets:?}");
    assert!(
        targets[1].starts_with("/moved/.committed/audio/"),
        "{targets:?}"
    );
}

/// ADR 0150: after an extraction group is abandoned, the same source and settings
/// extract again under a fresh operation whose staging cannot meet the abandoned
/// generation's bytes.
#[tokio::test]
async fn extraction_admission_over_an_abandoned_predecessor_dispatches_a_fresh_operation() {
    let fixture = waiter_fixture().await;
    extraction_ticket(&fixture).await;
    let cp = &fixture.cp;
    let abandoned_outputs = admit_extraction(cp, LeaseId(1)).await.unwrap();
    let (abandoned_key, _, _, abandoned_directory) =
        extraction_operations(&fixture.publisher).await.remove(0);
    // The generation completed into a prepared group, which the operator then
    // abandoned through the store transition `abandon-extraction-group` commits.
    // Admission reads only the operation's key, state and generation, so the
    // group's commit records and intents, which that command also settles, are
    // left out; the command itself is covered in `artifact::commit`'s tests.
    sqlx::raw_sql(
        "UPDATE audio_extract_dispatch_attempts SET status = 'terminal', \
            evidence_kind = 'terminal_response', evidence_at = '1970-01-01T00:00:00Z';
         UPDATE audio_extract_operations SET state = 'prepared';",
    )
    .execute(&fixture.publisher)
    .await
    .unwrap();
    let operation_id: i64 = sqlx::query_scalar("SELECT id FROM audio_extract_operations")
        .fetch_one(&fixture.publisher)
        .await
        .unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(&fixture.publisher),
        "test: abandon",
    )
    .await
    .unwrap();
    voom_store::repo::media::audio_extract_operations::SqliteAudioExtractOperationRepo::abandon_operation_in_tx(
        &mut tx,
        AudioExtractOperationId(u64::try_from(operation_id).unwrap()),
        0,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    fixture.sql_release_lease_and_hold(2).await;
    let fresh_outputs = admit_extraction(cp, LeaseId(2)).await.unwrap();

    let operations = extraction_operations(&fixture.publisher).await;
    let [abandoned, fresh] = operations.as_slice() else {
        panic!("re-admission adds exactly one operation: {operations:?}");
    };
    assert_eq!(
        abandoned,
        &(
            abandoned_key.clone(),
            "abandoned".to_owned(),
            None,
            abandoned_directory.clone()
        ),
        "the abandoned row is history, never re-claimed"
    );
    assert_eq!(fresh.0, format!("{abandoned_key}#abandoned-1"));
    assert_eq!(fresh.1, "planned");
    assert_eq!(
        fresh.2,
        Some(2),
        "the fresh operation is claimed by the new lease"
    );
    assert_ne!(
        fresh.3, abandoned_directory,
        "the fresh generation must not stage into the abandoned generation's directory"
    );
    assert_eq!(fresh_outputs.len(), abandoned_outputs.len());
    let fresh_directory = fresh.3.as_deref().unwrap();
    let fresh_relative = &fresh_directory[fresh_directory.rfind("operation-").unwrap()..];
    for (fresh_output, abandoned_output) in fresh_outputs.iter().zip(&abandoned_outputs) {
        assert!(
            fresh_output.starts_with(&format!("{fresh_relative}/")),
            "the dispatch stages under the claimed attempt directory: {fresh_output}"
        );
        assert_ne!(
            fresh_output, abandoned_output,
            "rewritten output paths must not collide"
        );
    }
}

/// End lease 1 of a ticket that has a second attempt; `crash` reports a crash, else it expires.
async fn end_first_attempt(
    fixture: &WaitFixture,
    crash: bool,
) -> voom_store::repo::execution::tickets::TicketState {
    sqlx::query("UPDATE tickets SET max_attempts = 2, attempt = 1, state = 'leased' WHERE id = 1")
        .execute(&fixture.publisher)
        .await
        .unwrap();
    let cp = &fixture.cp;
    let now = OffsetDateTime::UNIX_EPOCH;
    if crash {
        let class = voom_core::FailureClass::WorkerCrash;
        cp.fail_lease(LeaseId(1), "gone".to_owned(), class, now)
            .await
            .unwrap();
    } else {
        cp.expire_due(now + time::Duration::days(1)).await.unwrap();
    }
    cp.tickets().get(TicketId(1)).await.unwrap().unwrap().state
}

#[tokio::test]
async fn a_crash_is_final_once_the_step_cannot_start_again() {
    use voom_store::repo::execution::tickets::TicketState::{Failed, Ready};
    for crash in [true, false] {
        let fixture = owner_remux().await;
        assert_eq!(end_first_attempt(&fixture, crash).await, Ready);

        let closed = owner_remux().await;
        sqlx::query("UPDATE jobs SET state = 'cancelled'")
            .execute(&closed.publisher)
            .await
            .unwrap();
        assert_eq!(end_first_attempt(&closed, crash).await, Failed);

        let published = owner_commit().await;
        assert_eq!(end_first_attempt(&published.fixture, crash).await, Failed);

        // A verify step records a verification too, but it publishes nothing.
        let verified = owner_commit().await;
        verified
            .sql(
                "UPDATE artifact_verifications SET workflow_ticket_id = NULL, \
                 workflow_lease_id = NULL; \
                 INSERT INTO artifact_verifications (artifact_handle_id, artifact_location_id, path, \
                 worker_id, status, expected_size_bytes, expected_checksum, failure_class, \
                 error_code, message, report, started_at, finished_at, workflow_lease_id, \
                 workflow_ticket_id) \
                 SELECT artifact_handle_id, artifact_location_id, path, worker_id, 'failed', \
                 expected_size_bytes, expected_checksum, 'worker_crash', 'WORKER_CRASH', 'gone', \
                 report, started_at, finished_at, 1, 1 FROM artifact_verifications",
            )
            .await;
        assert_eq!(end_first_attempt(&verified.fixture, crash).await, Ready);

        for (state, expected) in [("planned", Ready), ("prepared", Failed)] {
            let extraction = waiter_fixture().await;
            extraction_ticket(&extraction).await;
            admit_extraction(&extraction.cp, LeaseId(1)).await.unwrap();
            sqlx::query("UPDATE audio_extract_operations SET state = ?")
                .bind(state)
                .execute(&extraction.publisher)
                .await
                .unwrap();
            assert_eq!(end_first_attempt(&extraction, crash).await, expected);
        }

        for (state, expected) in [("planned", Ready), ("staged", Failed)] {
            let synthesis = owner_commit().await;
            synthesis_ticket(&synthesis.fixture).await;
            synthesis
                .sql("UPDATE artifact_verifications SET workflow_ticket_id = NULL, workflow_lease_id = NULL")
                .await;
            admit_synthesis(&synthesis.fixture.cp, LeaseId(1))
                .await
                .unwrap();
            synthesis
                .sql(&format!(
                    "UPDATE audio_synthesis_operations SET state = '{state}'"
                ))
                .await;
            assert_eq!(end_first_attempt(&synthesis.fixture, crash).await, expected);
        }
    }
}

/// Lease 1 holds a video step whose stored decision states the default HEVC settings.
async fn owner_video() -> WaitFixture {
    use voom_policy::compiled::CompiledTranscodeVideoOperation;
    let fixture = owner_remux().await;
    let profile = voom_core::TranscodeVideoProfile::default_hevc();
    let dispatch = json!({
        "operation": "transcode_video",
        "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 9_000_001,
            "provider_relative_locator": "workflow-fixture.mkv"},
        "expected": {"size_bytes": 1024, "content_hash": "blake3:workflow-fixture",
            "modified_at": null, "local_file_key": null},
        "output_container": "mkv", "output_video_codec": "hevc",
        "output": {"storage_root_id": 9_000_001, "provider_relative_locator": OWNER_OUTPUT,
            "overwrite": false},
        "profile": profile,
    });
    let payload = WorkflowTicketPayload::new_for_test(
        "workflow",
        "plan",
        "policy-node_video",
        "root",
        OperationKind::TranscodeVideo,
        json!({"source_file_version_id": 9_000_001, "source_location_id": 9_000_001,
            "source_storage_root_id": 9_000_001, "media_dispatch": dispatch}),
    )
    .to_ticket_payload()
    .unwrap();
    let statement =
        voom_policy::CompiledOperation::TranscodeVideo(CompiledTranscodeVideoOperation {
            target_codec: "hevc".to_owned(),
            container: "mkv".to_owned(),
            profile: voom_policy::VideoProfileRef::Named(profile.name.clone()),
            resolved_profile: Some(profile),
        });
    sqlx::query(
        "UPDATE tickets SET kind = 'synthetic.workflow.operation.transcode_video', payload = ? \
         WHERE id = 1",
    )
    .bind(payload.to_string())
    .execute(&fixture.publisher)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO policy_decisions (job_id, branch_id, phase_ordinal, phase_name, \
             statement_ordinal, file_version_id, media_snapshot_id, location, kind, statement, \
             conditions, outcome, reason, settings, node_id, created_at) VALUES \
         (1, 'movie', 0, 'video', 0, 9000001, 1, 'operations[0]', 'transcode_video', ?, '[]', \
          'run', 'codec differs', '{}', 'video', '1970-01-01T00:00:00Z')",
    )
    .bind(serde_json::to_string(&statement).unwrap())
    .execute(&fixture.publisher)
    .await
    .unwrap();
    fixture
}

fn kept_original_input(
    owner: &voom_test_support::commit_node::SimulatedOwnerNode,
) -> RemoteCompleteInput {
    let mut input = owner_completion_input(owner);
    let facts = json!({"size_bytes": 1024, "content_hash": "blake3:workflow-fixture"});
    input.result = json!({
        "status": "original_kept", "provider": "test", "provider_version": "1",
        "input_pre": facts, "input_post": facts,
        "kept": {"reason": "over_size_limit", "source_bytes": 1000, "result_bytes": 1100,
            "max_size_percent": 100},
        "agent_observed": {"input_pre": facts, "input_post": facts, "outputs": []},
    });
    input
}

async fn complete_owner_step(
    fixture: &WaitFixture,
    input: &RemoteCompleteInput,
) -> Result<Option<PendingMedia>, VoomError> {
    let ticket = fixture.cp.tickets().get(TicketId(1)).await?.unwrap();
    let mut tx = voom_store::tx::begin_read_then_write(
        &StorePool::wrap(&fixture.publisher),
        "test: owner publication",
    )
    .await?;
    let pending = stage_in_tx(
        &fixture.cp,
        &mut tx,
        input,
        &ticket,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await?;
    tx.commit().await.unwrap();
    Ok(pending)
}

async fn kept_by_owner(fixture: &WaitFixture) -> Vec<voom_plan::KeptOriginalVideo> {
    fixture
        .cp
        .kept_originals_for_planning(&[FileVersionId(9_000_001)], None)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_kept_original_is_remembered_and_publishes_nothing() {
    let fixture = owner_video().await;

    let pending = complete_owner_step(&fixture, &kept_original_input(&fixture.owner))
        .await
        .unwrap();

    assert!(pending.is_none(), "nothing waits for a publication");
    let kept = kept_by_owner(&fixture).await;
    assert_eq!(kept.len(), 1);
    assert_eq!(
        kept[0].settings.clone().unwrap(),
        voom_plan::kept_video_settings(
            &voom_core::TranscodeVideoProfile::default_hevc(),
            &voom_policy::compiled::CompiledTranscodeVideoOperation {
                target_codec: "hevc".to_owned(),
                container: "mkv".to_owned(),
                profile: voom_policy::VideoProfileRef::Named("default-hevc".to_owned()),
                resolved_profile: None,
            },
        )
        .unwrap()
    );
    assert!(
        kept[0].reason.starts_with("original kept on 1970-01-01: "),
        "{}",
        kept[0].reason
    );
    for table in ["artifact_handles", "artifact_commit_records"] {
        let rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&fixture.publisher)
            .await
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
}

#[tokio::test]
async fn a_kept_original_with_an_output_or_a_changed_source_is_refused() {
    let fixture = owner_video().await;
    let accepted = kept_original_input(&fixture.owner);
    let reported =
        owner_completion_input(&fixture.owner).result["agent_observed"]["outputs"].clone();
    let other = json!({"size_bytes": 1024, "content_hash": "blake3:other"});
    for (path, value) in [
        ("/agent_observed/outputs", reported),
        ("/agent_observed/input_post", other.clone()),
        ("/input_post", other),
        ("/kept/reason", json!("unknown")),
    ] {
        let mut input = accepted.clone();
        *input.result.pointer_mut(path).unwrap() = value;
        let refused = complete_owner_step(&fixture, &input).await.err();
        assert!(
            matches!(refused, Some(VoomError::MalformedWorkerResult(_))),
            "{path}: {refused:?}"
        );
    }
    assert!(kept_by_owner(&fixture).await.is_empty());
}

#[tokio::test]
async fn only_a_video_step_can_keep_its_original() {
    let fixture = owner_remux().await;

    let refused = complete_owner_step(&fixture, &kept_original_input(&fixture.owner)).await;

    let refused = refused.err();
    assert!(
        matches!(refused, Some(VoomError::Conflict(_))),
        "treated as a remux without a finished tool run: {refused:?}"
    );
    assert!(kept_by_owner(&fixture).await.is_empty());
}

/// One output of [`owner_extraction`]: the worker's result entry and the owner's observation.
fn extracted_output(
    attempt_path: &str,
    index: u32,
    locator: &str,
    output_id: &str,
    stream: (&str, &str),
) -> (Value, Value) {
    let (stream_id, language) = stream;
    let facts = json!({"size_bytes": 2000 + index, "content_hash": format!("blake3:{stream_id}"),
        "modified_at": null, "local_file_key": null});
    let reported = json!({"output_id": output_id,
        "selection": {"snapshot_stream_id": stream_id, "provider_stream_index": index},
        "path": attempt_path, "output": facts, "output_container": "ogg",
        "output_audio_codec": "opus", "output_language": language, "output_title": null});
    let snapshot = json!({"container": {"format_name": "ogg"}, "streams": [
        {"index": 0, "kind": "audio", "codec_name": "opus", "channels": 6, "language": language}]});
    let observed = json!({"provider_relative_locator": locator, "facts": facts,
        "probe": {"worker_id": 1, "result": {"status": "probed", "provider": "test",
            "provider_version": "1", "pre_probe": facts, "post_probe": facts,
            "snapshot": snapshot}}});
    (reported, observed)
}

/// Lease 1 extracted two audio tracks and reported them, so one group of two commits is prepared.
async fn owner_extraction() -> (WaitFixture, [ArtifactCommitIntentId; 2]) {
    const STREAMS: [(&str, &str); 2] = [("a-1", "eng"), ("a-2", "fre")];
    let fixture = owner_remux().await;
    extraction_ticket_of(&fixture, &STREAMS).await;
    let locators = admit_extraction(&fixture.cp, LeaseId(1)).await.unwrap();
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM audio_extract_dispatch_attempt_paths ORDER BY ordinal",
    )
    .fetch_all(&fixture.publisher)
    .await
    .unwrap();
    let ticket = fixture
        .cp
        .tickets()
        .get(TicketId(1))
        .await
        .unwrap()
        .unwrap();
    let planned = &ticket.payload["rendered_payload"]["media_dispatch"]["outputs"];
    let mut reported = Vec::new();
    let mut observed = Vec::new();
    for (index, (locator, stream)) in (1..).zip(locators.iter().zip(STREAMS)) {
        let at = usize::try_from(index - 1).unwrap();
        let output_id = planned[at]["output_id"].as_str().unwrap();
        report_tool_run(&fixture, ToolRunPurpose::Encode, locator, Some(0)).await;
        let (result, seen) = extracted_output(&paths[at], index, locator, output_id, stream);
        reported.push(result);
        observed.push(seen);
    }
    let facts = json!({"size_bytes": 1024, "content_hash": "blake3:workflow-fixture",
        "modified_at": null, "local_file_key": null});
    let mut input = owner_completion_input(&fixture.owner);
    input.result = json!({
        "status": "extracted", "provider": "test", "provider_version": "1",
        "input_pre": facts, "input_post": facts, "output": reported[0]["output"],
        "output_container": "ogg", "output_audio_codec": "opus",
        "selected_snapshot_stream_id": "a-1", "output_language": "eng", "output_title": null,
        "outputs": reported,
        "agent_observed": {"input_pre": facts, "input_post": facts, "outputs": observed},
    });
    let pending = complete_owner_step(&fixture, &input)
        .await
        .unwrap()
        .unwrap();
    let intents: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM artifact_commit_intents ORDER BY commit_record_id")
            .fetch_all(&fixture.publisher)
            .await
            .unwrap();
    assert_eq!(pending.commits.len(), 2);
    let intents =
        [intents[0], intents[1]].map(|id| ArtifactCommitIntentId(u64::try_from(id).unwrap()));
    (fixture, intents)
}

async fn group_states(pool: &sqlx::SqlitePool) -> (String, Vec<(String, String)>) {
    let operation = sqlx::query_scalar("SELECT state FROM audio_extract_operations")
        .fetch_one(pool)
        .await
        .unwrap();
    let members = sqlx::query_as(
        "SELECT intent.state, record.state FROM artifact_commit_intents intent \
         JOIN artifact_commit_records record ON record.id = intent.commit_record_id \
         ORDER BY record.id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (operation, members)
}

/// #1370: the node journaled `applying` for the first of two members when the lease of the job
/// ended. Neither the node nor its restart can report on the target any more, so the group can
/// only be given up, and the file that may be at that target is named to the operator.
#[tokio::test]
async fn a_started_group_can_be_given_up_only_after_the_lease_of_its_job_has_ended() {
    let expire = "UPDATE leases SET expires_at = '1970-01-01T00:00:00Z' WHERE id = 1";
    for (restarted, end_lease) in [(false, RELEASE_LEASE), (true, expire)] {
        let (fixture, intents) = owner_extraction().await;
        let cp = &fixture.cp;
        start_first_member(&fixture, intents).await;
        let incarnation = if restarted {
            restart_owner(&fixture).await
        } else {
            fixture.owner.incarnation_id
        };
        let (operation_id, generation): (i64, u32) =
            sqlx::query_as("SELECT id, dispatch_generation FROM audio_extract_operations")
                .fetch_one(&fixture.publisher)
                .await
                .unwrap();
        let operation_id = AudioExtractOperationId(u64::try_from(operation_id).unwrap());

        let held = cp
            .abandon_extraction_group(operation_id, generation)
            .await
            .unwrap_err();
        assert!(held.to_string().contains("is not abandonable"), "{held}");

        sqlx::raw_sql(end_lease)
            .execute(&fixture.publisher)
            .await
            .unwrap();
        let report = report_target_absent(&fixture, intents[0], incarnation).await;
        assert!(matches!(report, Err(VoomError::Conflict(_))), "{report:?}");

        // An ended lease does not open a member that is already closed.
        for closed in ["completed", "aborted"] {
            set_intent_state(&fixture, intents[0], closed).await;
            let refused = cp
                .abandon_extraction_group(operation_id, generation)
                .await
                .unwrap_err();
            assert!(
                refused.to_string().contains("is not abandonable"),
                "{refused}"
            );
        }
        set_intent_state(&fixture, intents[0], "authorized").await;

        let group = cp
            .abandon_extraction_group(operation_id, generation)
            .await
            .unwrap();

        let may_exist: Vec<bool> = group.members.iter().map(|m| m.target_may_exist).collect();
        assert_eq!(may_exist, [true, false]);
        let settled = ("aborted".to_owned(), "failed".to_owned());
        assert_eq!(
            group_states(&fixture.publisher).await,
            ("abandoned".to_owned(), vec![settled.clone(), settled])
        );
    }
}

/// Authorize both members and journal `applying` for the first.
async fn start_first_member(fixture: &WaitFixture, intents: [ArtifactCommitIntentId; 2]) {
    let (cp, owner) = (&fixture.cp, &fixture.owner);
    for intent in intents {
        cp.remote_authorize_commit_intent(RemoteCommitAuthorizeInput {
            intent_id: intent,
            node_id: owner.node_id,
            token: owner.token.clone(),
            incarnation_id: owner.incarnation_id,
            idempotency_key: format!("authorize-{intent}"),
            request_hash: format!("authorize-{intent}"),
        })
        .await
        .unwrap();
    }
    cp.remote_report_commit_applying(RemoteCommitApplyingInput {
        intent_id: intents[0],
        node_id: owner.node_id,
        token: owner.token.clone(),
        incarnation_id: owner.incarnation_id,
        idempotency_key: "applying".to_owned(),
        request_hash: "applying".to_owned(),
    })
    .await
    .unwrap();
}

/// Replace the owner's incarnation, as a restart of its agent does.
async fn restart_owner(fixture: &WaitFixture) -> NodeIncarnationId {
    let new = NodeIncarnationId::generate().unwrap();
    sqlx::raw_sql(&format!(
        "UPDATE node_incarnations SET status = 'retired', ended_at = '1970-01-01T00:00:00Z'; \
         INSERT INTO node_incarnations (incarnation_id, node_id, status, started_at, \
         last_seen_at) VALUES ('{new}', 9000001, 'active', '1970-01-01T00:00:00Z', \
         '1970-01-01T00:00:00Z'); \
         UPDATE nodes SET active_incarnation_id = '{new}' WHERE id = 9000001"
    ))
    .execute(&fixture.publisher)
    .await
    .unwrap();
    new
}

async fn report_target_absent(
    fixture: &WaitFixture,
    intent_id: ArtifactCommitIntentId,
    incarnation_id: NodeIncarnationId,
) -> Result<(), VoomError> {
    fixture
        .cp
        .remote_report_commit_outcome(RemoteCommitOutcomeInput {
            intent_id,
            node_id: fixture.owner.node_id,
            token: fixture.owner.token.clone(),
            incarnation_id,
            idempotency_key: "observed-absent".to_owned(),
            request_hash: "observed-absent".to_owned(),
            evidence: CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
                reason: "target_absent_no_temp_sibling".to_owned(),
            }),
        })
        .await
        .map(|_| ())
}

async fn set_intent_state(fixture: &WaitFixture, intent: ArtifactCommitIntentId, state: &str) {
    sqlx::query(
        "UPDATE artifact_commit_intents SET state = ?1, \
         commit_fence = iif(?1 = 'authorized', randomblob(32), NULL), \
         terminal_at = iif(?1 = 'authorized', NULL, '1970-01-01T00:00:00Z') WHERE id = ?2",
    )
    .bind(state)
    .bind(i64::try_from(intent.0).unwrap())
    .execute(&fixture.publisher)
    .await
    .unwrap();
}
