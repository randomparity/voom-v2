use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::{
    Acquired, LeaseOutcome, VALIDATION_ATTEMPTS, ValidationOutcome, acquire_one, dispatch_to_child,
    granted_lease_ttl, is_validation_fresh, run_lease, settle_lease, validate_lease,
};
use crate::client::ArtifactAccessPlan;
use crate::runtime::fakes_test_support::{
    AcquireMode, CapturingWorker, FakeControlPlane, FakeWorker, HeartbeatAction, WorkerMode,
};
use crate::runtime::fixtures_test_support::{
    FenceCapture, advance_seconds, context, credentials, dispatch, dispatch_with_payload,
    held_lease, wait_for_count,
};
use crate::runtime::shutdown::{LeaseCancellation, ShutdownKind};
use rand::SeedableRng;
use rand::rngs::StdRng;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinSet;
use tracing::instrument::WithSubscriber;
use voom_core::{FailureClass, LeaseId, OperationKind};
use voom_worker_protocol::HttpClient;

#[test]
fn validation_accepts_only_responses_before_half_ttl() {
    let ttl = Duration::from_secs(30);
    assert!(is_validation_fresh(Duration::from_millis(14_999), ttl));
    assert!(!is_validation_fresh(Duration::from_secs(15), ttl));
    assert!(!is_validation_fresh(Duration::from_secs(16), ttl));
}

#[test]
fn granted_lease_ttl_normalizes_nonpositive_grants_to_one_second() {
    assert_eq!(granted_lease_ttl(0), Duration::from_secs(1));
    assert_eq!(granted_lease_ttl(-1), Duration::from_secs(1));
    assert_eq!(granted_lease_ttl(20), Duration::from_secs(20));
}

#[tokio::test(start_paused = true)]
async fn terminal_retry_retains_heartbeat_and_parallelism_permit() {
    let control = Arc::new(FakeControlPlane::default());
    let gate = Arc::new(Notify::new());
    *control.fail_gate.lock().await = Some(Arc::clone(&gate));
    let worker = Arc::new(FakeWorker::new(WorkerMode::Error));
    let permits = Arc::new(Semaphore::new(1));
    let held = held_lease(Arc::clone(&permits)).await;
    let (_worker_cancel_tx, worker_cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let task = tokio::spawn(run_lease(
        held,
        worker,
        credentials(),
        context(control.clone()),
        worker_cancel_rx,
        shutdown_rx,
        StdRng::seed_from_u64(459),
    ));

    wait_for_count(&control.fail_started, &control.fail_started_count, 1).await;
    assert!(Arc::clone(&permits).try_acquire_owned().is_err());
    advance_seconds(3).await;
    assert!(control.lease_heartbeats.load(Ordering::SeqCst) >= 2);
    assert!(Arc::clone(&permits).try_acquire_owned().is_err());

    gate.notify_waiters();
    task.await.unwrap();
    assert!(permits.try_acquire_owned().is_ok());
}

#[tokio::test]
async fn rejected_completion_fails_the_held_lease_as_a_malformed_result() {
    let control = Arc::new(FakeControlPlane::default());
    control.reject_complete.store(true, Ordering::SeqCst);

    settle_lease(
        &context(control.clone()),
        &dispatch(json!({})),
        LeaseOutcome::Complete(json!({"invalid": "result"})),
    )
    .await
    .unwrap();

    assert_eq!(control.complete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        control.failures.lock().await.as_slice(),
        &[FailureClass::MalformedWorkerResult]
    );
    let reasons = control.failure_reasons.lock().await;
    assert!(
        reasons[0].contains("artifact access validation missing"),
        "{reasons:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_validation_rotates_key_and_terminal_replay_never_dispatches() {
    let control = Arc::new(FakeControlPlane::default());
    control.heartbeat_actions.lock().await.extend([
        HeartbeatAction::Delay(Duration::from_secs(4)),
        HeartbeatAction::Success,
        HeartbeatAction::Conflict,
    ]);
    let context = context(control.clone());
    let dispatch = dispatch(json!({}));

    let validation = tokio::spawn({
        let context = context.clone();
        let dispatch = dispatch.clone();
        async move { validate_lease(&context, &dispatch).await }
    });
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::task::yield_now().await;
    assert!(matches!(
        validation.await.unwrap().unwrap(),
        ValidationOutcome::Fresh
    ));
    let keys = control.heartbeat_keys.lock().await;
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    drop(keys);

    *control.acquire_mode.lock().await = AcquireMode::Lease(Box::new(dispatch));
    let permits = Arc::new(Semaphore::new(1));
    let worker = FakeWorker::new(WorkerMode::Silent);
    let terminal = match acquire_one(&context, permits).await.unwrap() {
        Acquired::Terminal => true,
        Acquired::Idle | Acquired::Lease(_) => false,
    };
    assert!(
        terminal,
        "expired acquire replay must not become dispatchable"
    );
    assert_eq!(worker.dispatches.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn max_parallel_reserves_before_acquire_and_never_over_acquires() {
    let control = Arc::new(FakeControlPlane::default());
    let gate = Arc::new(Notify::new());
    *control.acquire_mode.lock().await = AcquireMode::GatedIdle(Arc::clone(&gate));
    let permits = Arc::new(Semaphore::new(2));
    let context = context(control.clone());
    let mut acquisitions = JoinSet::new();
    for _ in 0..3 {
        let context = context.clone();
        let permits = Arc::clone(&permits);
        acquisitions.spawn(async move { acquire_one(&context, permits).await });
    }
    wait_for_count(&control.acquire_notify, &control.acquire_started, 2).await;
    tokio::task::yield_now().await;
    assert_eq!(control.acquire_started.load(Ordering::SeqCst), 2);
    assert_eq!(control.max_active_acquires.load(Ordering::SeqCst), 2);
    *control.acquire_mode.lock().await = AcquireMode::Idle;
    gate.notify_waiters();
    while acquisitions.join_next().await.is_some() {}
    assert_eq!(control.max_active_acquires.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn validation_gives_the_lease_back_after_a_bounded_number_of_stale_attempts() {
    let control = Arc::new(FakeControlPlane::default());
    for _ in 0..VALIDATION_ATTEMPTS {
        control
            .heartbeat_actions
            .lock()
            .await
            .push_back(HeartbeatAction::Delay(Duration::from_secs(5)));
    }
    let context = context(control.clone());

    let outcome = validate_lease(&context, &dispatch(json!({})))
        .await
        .unwrap();

    assert!(matches!(outcome, ValidationOutcome::Terminal));
    assert_eq!(
        control.lease_heartbeats.load(Ordering::SeqCst),
        VALIDATION_ATTEMPTS as usize
    );
}

#[tokio::test(start_paused = true)]
async fn validation_uses_a_longer_granted_ttl_than_local_configuration() {
    let control = Arc::new(FakeControlPlane::default());
    control
        .heartbeat_actions
        .lock()
        .await
        .push_back(HeartbeatAction::Delay(Duration::from_secs(5)));
    let mut dispatch = dispatch(json!({}));
    dispatch.lease_ttl_seconds = 20;

    let outcome = validate_lease(&context(control.clone()), &dispatch)
        .await
        .unwrap();

    assert!(matches!(outcome, ValidationOutcome::Fresh));
    assert_eq!(control.lease_heartbeats.load(Ordering::SeqCst), 1);
    assert_eq!(control.heartbeat_ttls.lock().await.as_slice(), &[20]);
}

#[tokio::test(start_paused = true)]
async fn validation_rejects_a_shorter_granted_ttl_than_local_configuration() {
    let control = Arc::new(FakeControlPlane::default());
    for _ in 0..VALIDATION_ATTEMPTS {
        control
            .heartbeat_actions
            .lock()
            .await
            .push_back(HeartbeatAction::Delay(Duration::from_secs(5)));
    }
    let mut context = context(control.clone());
    context.lease_ttl = Duration::from_secs(20);
    let mut dispatch = dispatch(json!({}));
    dispatch.lease_ttl_seconds = 6;

    let outcome = validate_lease(&context, &dispatch).await.unwrap();

    assert!(matches!(outcome, ValidationOutcome::Terminal));
    assert_eq!(
        control.lease_heartbeats.load(Ordering::SeqCst),
        VALIDATION_ATTEMPTS as usize
    );
    assert_eq!(control.heartbeat_ttls.lock().await.as_slice(), &[6, 6, 6]);
}

#[test]
fn legacy_artifact_access_plan_fields_rejected_on_decode() {
    // Removed-field rule: the legacy synthetic/shared-mount plan shape is no
    // longer an accepted input on any mirror of the dispatch contract.
    for legacy in [
        r#"{"id":15,"input_handles":["input"],"output_handles":["output"],
            "selected_access_mode":"shared_mount"}"#,
        r#"{"id":15,"owner_node_id":null,"access_evidence":null,
            "selected_access_mode":"shared_mount"}"#,
    ] {
        let err = serde_json::from_str::<ArtifactAccessPlan>(legacy).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }
}

/// Answers one HTTP request with `answer` and closes the connection, as a dying worker does.
async fn dispatch_answered_with(answer: String) -> (FailureClass, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let child = HttpClient::new(listener.local_addr().unwrap());
    let worker = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"}") {
            assert_ne!(connection.read_buf(&mut request).await.unwrap(), 0);
        }
        connection.write_all(answer.as_bytes()).await.unwrap();
    });
    let mut dispatch = dispatch_with_payload(31, json!({"path": "/media/a.mkv"}));
    dispatch.operation = "probe_file".to_owned();
    let context = context(Arc::new(FakeControlPlane::default()));
    let outcome = dispatch_to_child(&dispatch, &child, &credentials(), &context).await;
    worker.await.unwrap();
    let LeaseOutcome::Failure(class, reason, _) = outcome else {
        unreachable!("the worker never sends a result");
    };
    (class, reason)
}

fn chunk(text: &str) -> String {
    format!("{:x}\r\n{text}\r\n", text.len())
}

#[tokio::test]
async fn a_worker_that_goes_away_crashed_and_one_that_breaks_the_protocol_did_not() {
    let head = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
    let accepted = format!(
        "{head}{}",
        chunk("{\"lease_id\":31,\"accepted_at\":\"1970-01-01T00:00:00Z\"}\n")
    );
    let end = "0\r\n\r\n";
    let crash = FailureClass::WorkerCrash;
    let malformed = FailureClass::MalformedWorkerResult;
    for (answer, expected, text) in [
        (String::new(), crash, "worker lost: request"),
        (head.to_owned(), crash, "worker lost: response read"),
        (format!("{head}{end}"), crash, "ended before its first line"),
        (accepted.clone(), crash, "worker lost: read error"),
        (
            format!("{accepted}{}", chunk("{")),
            crash,
            "worker lost: read error",
        ),
        (
            format!("{accepted}{end}"),
            crash,
            "ended before a terminal frame",
        ),
        (
            format!("{accepted}{}{end}", chunk("{}\n")),
            malformed,
            "json decode",
        ),
        (
            format!("{accepted}{}{end}", chunk("{")),
            malformed,
            "mid-frame",
        ),
        (
            format!("{head}{}{end}", chunk("{}\n")),
            malformed,
            "response decode",
        ),
    ] {
        let (class, reason) = dispatch_answered_with(answer.clone()).await;
        assert_eq!(class, expected, "{answer:?}: {reason}");
        assert!(reason.contains(text), "{answer:?}: {reason}");
    }
}

#[tokio::test]
async fn dispatch_to_child_forwards_owner_local_plan_and_normalized_operation() {
    // Issue #478: the control plane normalizes the operation before dispatch,
    // so the child request carries the bare wire token, and the dispatch's
    // owner-local plan rides along for the worker's validated echo.
    let child = CapturingWorker::new();
    let control = Arc::new(FakeControlPlane::default());
    let mut dispatch = dispatch_with_payload(31, json!({"path": "/media/a.mkv"}));
    dispatch.operation = "probe_file".to_owned();
    dispatch.artifact_access_plan = ArtifactAccessPlan {
        id: 32,
        owner_node_id: Some(7),
        access_evidence: Some(
            serde_json::from_value(json!({
                "declaration": [
                    {"target": {"kind": "storage_root", "storage_root_id": 5},
                     "rights": ["read"]}
                ],
                "root_epochs": [{"storage_root_id": 5, "root_epoch": 2}]
            }))
            .unwrap(),
        ),
    };

    let outcome = dispatch_to_child(
        &dispatch,
        &child,
        &credentials(),
        &context(Arc::clone(&control)),
    )
    .await;
    assert!(
        matches!(outcome, LeaseOutcome::Complete(_)),
        "expected a completed dispatch"
    );
    assert_eq!(
        child.key.lock().await.as_deref(),
        Some(
            voom_worker_protocol::owner_dispatch_idempotency_key(
                context(Arc::clone(&control)).incarnation_id,
                dispatch.lease_id
            )
            .as_str()
        ),
        "actual child request uses the same typed identity retained by admission"
    );
    let request = child.request.lock().await.take().unwrap();
    assert!(
        request.operation == OperationKind::ProbeFile,
        "child was dispatched"
    );
    assert_eq!(request.operation, OperationKind::ProbeFile);
    assert_eq!(request.lease_id, LeaseId(31));
    assert_eq!(
        request.lease_id, dispatch.lease_id,
        "the owner-local dispatch reaches the child with its lease identity"
    );
}

#[tokio::test(start_paused = true)]
async fn pending_completion_keeps_heartbeat_until_user_cancellation_settles() {
    let control = Arc::new(FakeControlPlane::default());
    *control.complete_gate.lock().await = Some(Arc::new(Notify::new()));
    let permits = Arc::new(Semaphore::new(1));
    let held = held_lease(Arc::clone(&permits)).await;
    let (cancel, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (_shutdown, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let task = tokio::spawn(run_lease(
        held,
        Arc::new(CapturingWorker::new()),
        credentials(),
        context(control.clone()),
        cancel_rx,
        shutdown_rx,
        StdRng::seed_from_u64(459),
    ));
    wait_for_count(&control.complete_started, &control.complete_calls, 1).await;
    advance_seconds(12).await;
    assert!(
        !task.is_finished(),
        "healthy completion remains held beyond the old ten-second producer deadline"
    );
    assert!(control.lease_heartbeats.load(Ordering::SeqCst) >= 6);
    assert!(control.failures.lock().await.is_empty());
    assert!(Arc::clone(&permits).try_acquire_owned().is_err());
    cancel.send(LeaseCancellation::User).unwrap();
    task.await.unwrap();
    assert_eq!(
        *control.failures.lock().await,
        [FailureClass::UserCancellation]
    );
    assert!(permits.try_acquire_owned().is_ok());
    let count = control.lease_heartbeats.load(Ordering::SeqCst);
    advance_seconds(3).await;
    assert_eq!(control.lease_heartbeats.load(Ordering::SeqCst), count);
}

#[tokio::test(start_paused = true)]
async fn local_fence_pending_completion_stops_without_late_mutation() {
    let control = Arc::new(FakeControlPlane::default());
    *control.complete_gate.lock().await = Some(Arc::new(Notify::new()));
    control
        .heartbeat_actions
        .lock()
        .await
        .push_back(HeartbeatAction::Conflict);
    let permits = Arc::new(Semaphore::new(1));
    let held = held_lease(Arc::clone(&permits)).await;
    let (_cancel, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (_shutdown, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let capture = FenceCapture::default();
    let subscriber = capture.subscriber();
    let task = tokio::spawn(
        run_lease(
            held,
            Arc::new(CapturingWorker::new()),
            credentials(),
            context(control.clone()),
            cancel_rx,
            shutdown_rx,
            StdRng::seed_from_u64(459),
        )
        .with_subscriber(subscriber),
    );
    wait_for_count(&control.complete_started, &control.complete_calls, 1).await;
    advance_seconds(2).await;
    task.await.unwrap();
    assert!(
        control.failures.lock().await.is_empty(),
        "a local fence must not be restamped as worker failure"
    );
    assert!(permits.try_acquire_owned().is_ok());
    assert_eq!(control.complete_calls.load(Ordering::SeqCst), 1);
    capture.assert_local_fence();
}

#[tokio::test(start_paused = true)]
async fn pending_completion_observes_shutdown_without_waiting_for_http_deadline() {
    let control = Arc::new(FakeControlPlane::default());
    *control.complete_gate.lock().await = Some(Arc::new(Notify::new()));
    let permits = Arc::new(Semaphore::new(1));
    let held = held_lease(Arc::clone(&permits)).await;
    let (_cancel, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let task = tokio::spawn(run_lease(
        held,
        Arc::new(CapturingWorker::new()),
        credentials(),
        context(control.clone()),
        cancel_rx,
        shutdown_rx,
        StdRng::seed_from_u64(459),
    ));
    wait_for_count(&control.complete_started, &control.complete_calls, 1).await;
    shutdown.send(ShutdownKind::User).unwrap();
    task.await.unwrap();
    assert_eq!(
        *control.failures.lock().await,
        [FailureClass::UserCancellation]
    );
    assert!(permits.try_acquire_owned().is_ok());
}

#[tokio::test(start_paused = true)]
async fn local_fence_hanging_heartbeat_cancels_dispatch_without_late_mutation() {
    let control = Arc::new(FakeControlPlane::default());
    control
        .heartbeat_actions
        .lock()
        .await
        .push_back(HeartbeatAction::Hang);
    let worker = Arc::new(FakeWorker::new(WorkerMode::PendingDispatch));
    let permits = Arc::new(Semaphore::new(1));
    let held = held_lease(Arc::clone(&permits)).await;
    let (_cancel, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (_shutdown, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let mut loop_context = context(control.clone());
    loop_context.progress_timeout = Duration::from_mins(1);
    let capture = FenceCapture::default();
    let task = tokio::spawn(
        run_lease(
            held,
            worker.clone(),
            credentials(),
            loop_context,
            cancel_rx,
            shutdown_rx,
            StdRng::seed_from_u64(459),
        )
        .with_subscriber(capture.subscriber()),
    );
    wait_for_count(&worker.dispatched, &worker.dispatches, 1).await;
    advance_seconds(7).await;
    task.await.unwrap();
    assert!(worker.dispatch_dropped.load(Ordering::SeqCst));
    assert!(permits.try_acquire_owned().is_ok());
    assert!(control.failures.lock().await.is_empty());
    assert_eq!(control.complete_calls.load(Ordering::SeqCst), 0);
    capture.assert_local_fence();
}

#[tokio::test]
async fn local_fence_diagnostic_excludes_confirmed_remote_terminality() {
    let capture = FenceCapture::default();
    settle_lease(
        &context(Arc::new(FakeControlPlane::default())),
        &dispatch(json!({})),
        LeaseOutcome::Complete(json!({"ok": true})),
    )
    .with_subscriber(capture.subscriber())
    .await
    .unwrap();
    assert!(capture.0.lock().unwrap().is_empty());
}

/// A worker output in staging, and a lease whose payload plans it. The plain
/// operation skips media validation, so only the settlement rules are tested.
fn staged_output() -> (tempfile::TempDir, std::path::PathBuf, serde_json::Value) {
    let root = tempfile::TempDir::new().unwrap();
    let output = root.path().join("out.mkv");
    std::fs::write(&output, b"worker output").unwrap();
    let payload = json!({"rendered_payload": {"media_dispatch": {
        "operation": "transcode_audio",
        "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 1, "provider_relative_locator": "source.mkv"},
        "expected": {
            "size_bytes": 1,
            "content_hash": format!("blake3:{}", "0".repeat(64)),
            "modified_at": null,
            "local_file_key": null
        },
        "output_container": "mkv",
        "output": {
            "storage_root_id": 1,
            "provider_relative_locator": "out.mkv",
            "overwrite": false
        },
        "selection": {"selected_streams": [
            {"snapshot_stream_id": "s1", "provider_stream_index": 1}
        ]},
        "settings": {"target_codec": "opus", "profile": "default"}
    }}});
    (root, output, payload)
}

struct StagedLease {
    output: std::path::PathBuf,
    cancel: watch::Sender<LeaseCancellation>,
    task: tokio::task::JoinHandle<()>,
    _root: tempfile::TempDir,
    _shutdown: watch::Sender<ShutdownKind>,
}

async fn run_staged_lease(
    control: &Arc<FakeControlPlane>,
    worker: Arc<dyn voom_worker_protocol::ClientHandle>,
) -> StagedLease {
    let (root, output, payload) = staged_output();
    let mut held = held_lease(Arc::new(Semaphore::new(1))).await;
    held.dispatch.dispatch_payload = payload;
    let mut context = context(control.clone());
    context.storage_roots.insert(1, root.path().to_path_buf());
    let (cancel, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let task = tokio::spawn(run_lease(
        held,
        worker,
        credentials(),
        context,
        cancel_rx,
        shutdown_rx,
        StdRng::seed_from_u64(1227),
    ));
    StagedLease {
        output,
        cancel,
        task,
        _root: root,
        _shutdown: shutdown,
    }
}

#[tokio::test]
async fn worker_output_is_removed_only_after_the_completion_is_accepted() {
    let control = Arc::new(FakeControlPlane::default());
    let gate = Arc::new(Notify::new());
    *control.complete_gate.lock().await = Some(Arc::clone(&gate));
    let lease = run_staged_lease(&control, Arc::new(CapturingWorker::new())).await;

    wait_for_count(&control.complete_started, &control.complete_calls, 1).await;
    assert!(lease.output.exists(), "the commit still reads this file");
    gate.notify_one();
    lease.task.await.unwrap();

    assert!(!lease.output.exists());
    assert!(control.failures.lock().await.is_empty());
}

#[tokio::test]
async fn worker_output_of_a_rejected_completion_is_kept() {
    let control = Arc::new(FakeControlPlane::default());
    control.reject_complete.store(true, Ordering::SeqCst);
    let lease = run_staged_lease(&control, Arc::new(CapturingWorker::new())).await;
    lease.task.await.unwrap();

    assert!(lease.output.exists(), "a stopped commit may still need it");
}

#[tokio::test]
async fn worker_output_is_kept_when_the_lease_is_unknown_at_completion() {
    let control = Arc::new(FakeControlPlane::default());
    control.lose_lease_on_complete.store(true, Ordering::SeqCst);
    let lease = run_staged_lease(&control, Arc::new(CapturingWorker::new())).await;
    lease.task.await.unwrap();

    assert!(
        lease.output.exists(),
        "nothing says the commit was recorded"
    );
}

#[tokio::test]
async fn worker_output_is_kept_when_the_completion_is_interrupted() {
    let control = Arc::new(FakeControlPlane::default());
    *control.complete_gate.lock().await = Some(Arc::new(Notify::new()));
    let lease = run_staged_lease(&control, Arc::new(CapturingWorker::new())).await;
    wait_for_count(&control.complete_started, &control.complete_calls, 1).await;
    lease.cancel.send(LeaseCancellation::User).unwrap();
    lease.task.await.unwrap();

    assert!(
        lease.output.exists(),
        "the commit may have been recorded or not"
    );
}

#[tokio::test]
async fn worker_output_of_a_failed_step_is_gone_before_the_failure_is_reported() {
    let control = Arc::new(FakeControlPlane::default());
    let gate = Arc::new(Notify::new());
    *control.fail_gate.lock().await = Some(Arc::clone(&gate));
    let lease = run_staged_lease(&control, Arc::new(FakeWorker::new(WorkerMode::Error))).await;

    wait_for_count(&control.fail_started, &control.fail_started_count, 1).await;
    assert!(!lease.output.exists(), "a retry may already use this path");
    gate.notify_one();
    lease.task.await.unwrap();
    assert_eq!(*control.failures.lock().await, [FailureClass::WorkerCrash]);
}

#[tokio::test]
async fn worker_output_is_kept_when_the_lease_is_fenced() {
    let control = Arc::new(FakeControlPlane::default());
    let worker = Arc::new(FakeWorker::new(WorkerMode::PendingDispatch));
    let lease = run_staged_lease(&control, worker.clone()).await;
    wait_for_count(&worker.dispatched, &worker.dispatches, 1).await;
    lease.cancel.send(LeaseCancellation::Fenced).unwrap();
    lease.task.await.unwrap();

    assert!(lease.output.exists(), "another lease may own this path");
}

#[tokio::test(start_paused = true)]
async fn tool_runs_reach_the_control_plane_before_the_job_is_settled() {
    let control = Arc::new(FakeControlPlane::default());
    let gate = Arc::new(Notify::new());
    *control.complete_gate.lock().await = Some(gate);
    let permits = Arc::new(Semaphore::new(1));
    let (_cancel, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (_shutdown, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let held = held_lease(permits).await;
    let lease_id = held.dispatch.lease_id;
    let task = tokio::spawn(run_lease(
        held,
        Arc::new(CapturingWorker::new()),
        credentials(),
        context(control.clone()),
        cancel_rx,
        shutdown_rx,
        StdRng::seed_from_u64(459),
    ));

    wait_for_count(&control.complete_started, &control.complete_calls, 1).await;

    let runs = control.tool_runs.lock().await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].report.run_id(), "captured");
    assert_eq!(runs[0].lease_id, Some(lease_id));
    assert_eq!(runs[0].worker_id, credentials().worker_id);
    task.abort();
}

#[test]
fn a_worker_that_never_answers_timed_out() {
    let error = voom_worker_protocol::ProtocolError::Timeout {
        elapsed: Duration::from_secs(30),
        detail: "dispatch: worker did not send a response line".to_owned(),
    };
    assert_eq!(
        super::stream_failure_class(&error),
        FailureClass::WorkerTimeout
    );
}
