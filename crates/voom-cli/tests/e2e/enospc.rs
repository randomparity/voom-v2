#![expect(
    clippy::panic_in_result_fn,
    reason = "propagate fixture errors with ? and show both values on assertion failure"
)]

use std::path::Path;

use serde_json::json;
use voom_control_plane::ControlPlane;
use voom_core::{FailureClass, TicketOperation, WorkerKind};
use voom_store::repo::execution::{
    leases::{Lease, LeaseState, NewLease, ReleaseReason},
    tickets::{NewTicket, Ticket, TicketState},
    workers::{RuntimeWorkerCapability, SqliteWorkerRepo},
};
use voom_store::test_support::{T0, fresh_initialized_pool_at, sqlite_url_for};
use voom_test_support::TempDatabase;
use voom_test_support::worker::{TestWorkerConfig, TestWorkerLaunch, target_debug_binary};
use voom_worker_protocol::{
    ClientHandle, HttpClient, NdjsonOutcome, OperationKind, OperationRequest, ProgressFrame,
    WorkerCredentials,
};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

// The owner emulator rejects backups. Relay the real worker frame unchanged
// so only the control plane decides whether the ticket gets another attempt.
async fn copy_ticket(
    cp: &ControlPlane,
    worker: &RuntimeWorkerCapability,
    input: &Path,
    output: &Path,
) -> TestResult<(ProgressFrame, Ticket, Lease)> {
    let ticket = cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: worker.operation.clone(),
            priority: 0,
            payload: json!({"source_path": input, "destination_path": output}),
            max_attempts: 2,
            created_at: T0,
        })
        .await?;
    cp.mark_ready_if_unblocked(ticket.id, T0).await?;
    let lease = cp
        .acquire_lease(NewLease {
            worker_id: worker.worker_id,
            ticket_id: ticket.id,
            now: T0,
            ttl: time::Duration::minutes(1),
        })
        .await?;
    let credentials = WorkerCredentials {
        worker_id: lease.worker_id,
        worker_epoch: worker.worker_epoch,
        secret: worker.extra["secret"]
            .as_str()
            .ok_or("missing secret")?
            .into(),
    };
    let endpoint = worker.extra["endpoint"]
        .as_str()
        .ok_or("missing endpoint")?
        .parse()?;
    let mut stream = HttpClient::new(endpoint)
        .dispatch(
            &credentials,
            &format!("backup-{}", lease.id.0),
            OperationRequest {
                operation: OperationKind::BackUpFile,
                lease_id: lease.id,
                payload: ticket.payload,
                heartbeat_deadline_ms: 1000,
                progress_idle_deadline_ms: 1000,
            },
        )
        .await?;
    assert_eq!(stream.response.lease_id, lease.id);
    let frame = loop {
        match stream.frames.next_frame().await? {
            NdjsonOutcome::Frame(_) => (),
            NdjsonOutcome::Terminated(frame) => break frame,
            NdjsonOutcome::StreamEnd => return Err("missing backup result".into()),
        }
    };
    assert_eq!(frame.lease_id(), lease.id);
    match &frame {
        ProgressFrame::Error { class, message, .. } => {
            cp.fail_lease(lease.id, message.clone(), *class, T0).await?;
        }
        ProgressFrame::Result { payload, .. } => {
            cp.release_lease(lease.id, payload.clone(), T0).await?;
        }
        ProgressFrame::Progress { .. } | ProgressFrame::ToolRun { .. } => {
            return Err("expected terminal frame".into());
        }
    }
    let ticket = cp.get_ticket(ticket.id.0).await?.ok_or("lost ticket")?;
    let lease = cp
        .get_scheduler_lease(lease.id.0)
        .await?
        .ok_or("lost lease")?;
    assert_eq!(lease.ticket_id, ticket.id);
    assert_eq!(lease.worker_id, worker.worker_id);
    assert_eq!(lease.state, LeaseState::Released);
    Ok((frame, ticket, lease))
}

#[tokio::test]
#[ignore = "requires the capped tmpfs from just test-enospc"]
async fn backup() -> TestResult<()> {
    let volume = std::env::var("VOOM_ENOSPC_ROOT")?;
    let output = tempfile::tempdir_in(volume)?;
    let db = TempDatabase::new()?;
    let pool = fresh_initialized_pool_at(db.path()).await?;
    let cp = ControlPlane::open(&sqlite_url_for(db.path())).await?;
    let mut launch = TestWorkerLaunch::start(
        &cp,
        TestWorkerConfig {
            binary_path: target_debug_binary("voom-backup-worker"),
            worker_name: "backup".into(),
            worker_kind: WorkerKind::Local,
            secret: "fixture".into(),
            operation: "back_up_file".into(),
            max_parallel: 1,
        },
    )
    .await?;
    let workers = SqliteWorkerRepo::new(pool.into())
        .runtime_capabilities_for_operations(&[TicketOperation::new("back_up_file")?])
        .await?;
    let [worker] = workers.as_slice() else {
        return Err("expected one worker".into());
    };
    let input = tempfile::NamedTempFile::new()?;
    input.as_file().set_len(20 * 1024 * 1024)?;
    let (frame, failed, lease) =
        copy_ticket(&cp, worker, input.path(), &output.path().join("big")).await?;
    let ProgressFrame::Error { class, message, .. } = frame else {
        return Err(format!("expected a failed backup, got {frame:?}").into());
    };
    assert_eq!(class, FailureClass::BackupFailure);
    assert!(
        message.contains("write temp") && message.contains("os error 28"),
        "{message}"
    );
    assert_eq!(lease.release_reason, Some(ReleaseReason::FailedTerminal));
    assert_eq!(failed.state, TicketState::Failed);
    assert_eq!((failed.attempt, failed.max_attempts), (1, 2), "ADR 0172");
    assert!(
        output.path().read_dir()?.next().is_none(),
        "partial copy leaked"
    );

    let small = tempfile::NamedTempFile::new()?;
    std::fs::write(small.path(), b"next ticket")?;
    let destination = output.path().join("small");
    let (frame, succeeded, lease) = copy_ticket(&cp, worker, small.path(), &destination).await?;
    let ProgressFrame::Result { payload, .. } = frame else {
        return Err(format!("worker did not recover: {frame:?}").into());
    };
    assert_eq!(lease.release_reason, Some(ReleaseReason::Released));
    assert_ne!(failed.id, succeeded.id);
    assert_eq!(succeeded.state, TicketState::Succeeded);
    assert_eq!(succeeded.result, Some(payload));
    assert_eq!(std::fs::read(destination)?, b"next ticket");
    launch.shutdown()
}
