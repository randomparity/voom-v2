use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::ChildEndpointRegistry;
use super::coordinator::CoordinatorContext;
use super::fakes_test_support::FakeControlPlane;
use super::heartbeat::NodeHeartbeatHandle;
use super::lease::HeldLeaseGuard;
use super::shutdown::{LeaseCancellation, ShutdownBudgets, ShutdownKind};
use crate::client::{
    AcquireIdle, AcquireOutcome, ArtifactAccessPlan, LeaseDispatch, LeaseHeartbeatOutcome,
};
use crate::config::{AgentConfig, LoadedAgentConfig, TokenSource, WorkerConfig};
use crate::tool_runs::ToolRunQueue;
use rand::TryRngCore;
use secrecy::SecretString;
use serde_json::{Value as JsonValue, json};
#[cfg(unix)]
use tempfile::TempDir;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use voom_core::{
    ArtifactAccessMode, LeaseId, NodeId, NodeIncarnationId, OperationKind, TicketId, WorkerId,
};
use voom_worker_protocol::{
    HttpServer, OperationFuture, OperationHandler, ServerHandle, ServerRunning, WorkerCredentials,
};

#[derive(Debug)]
pub(super) struct FailingRng;

pub(super) fn assert_future_pending<F>(mut future: Pin<&mut F>)
where
    F: Future,
{
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
}

impl TryRngCore for FailingRng {
    type Error = std::io::Error;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Err(std::io::Error::other("entropy unavailable"))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Err(std::io::Error::other("entropy unavailable"))
    }

    fn try_fill_bytes(&mut self, _destination: &mut [u8]) -> Result<(), Self::Error> {
        Err(std::io::Error::other("entropy unavailable"))
    }
}

#[cfg(unix)]
pub(super) struct ProcessWorkerFixture {
    pub(super) _temp: TempDir,
    pub(super) script: PathBuf,
    pub(super) starts: PathBuf,
    pub(super) secret: PathBuf,
    pub(super) endpoint: PathBuf,
    pub(super) exited: PathBuf,
}

#[cfg(unix)]
impl ProcessWorkerFixture {
    pub(super) fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let script = temp.path().join("worker-wrapper.sh");
        let starts = temp.path().join("starts");
        let secret = temp.path().join("secret");
        let endpoint = temp.path().join("endpoint");
        let exited = temp.path().join("exited");
        std::fs::write(
            &script,
            r#"umask 077
printf '%s\n' "$$" >> "$1"
secret_tmp="$2.tmp.$$"
printf '%s\n' "$VOOM_WORKER_SECRET" > "$secret_tmp"
/bin/mv "$secret_tmp" "$2"
while [ ! -s "$3" ]; do /bin/sleep 0.01; done
IFS= read -r endpoint < "$3"
printf 'BOUND addr=%s\n' "$endpoint"
while IFS= read -r line; do :; done
printf 'exited\n' > "$4"
"#,
        )
        .unwrap();
        Self {
            _temp: temp,
            script,
            starts,
            secret,
            endpoint,
            exited,
        }
    }

    pub(super) fn worker(&self, max_parallel: u32) -> WorkerConfig {
        WorkerConfig {
            name: "echo".to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec![
                self.script.display().to_string(),
                self.starts.display().to_string(),
                self.secret.display().to_string(),
                self.endpoint.display().to_string(),
                self.exited.display().to_string(),
            ],
            operations: vec![OperationKind::ProbeFile],
            artifact_access: vec![ArtifactAccessMode::SharedMount],
            dependencies: crate::config::WorkerDependencyPaths::default(),
            accelerator: None,
            max_parallel,
        }
    }

    pub(super) fn start_count(&self) -> usize {
        std::fs::read_to_string(&self.starts)
            .unwrap_or_default()
            .lines()
            .count()
    }

    pub(super) fn latest_pid(&self) -> u32 {
        std::fs::read_to_string(&self.starts)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .parse()
            .unwrap()
    }

    pub(super) fn process_is_alive(&self) -> bool {
        let pid = self.latest_pid().to_string();
        std::process::Command::new("/bin/kill")
            .args(["-0", pid.as_str()])
            .output()
            .unwrap()
            .status
            .success()
    }

    pub(super) fn has_exited(&self) -> bool {
        self.exited.exists()
    }

    pub(super) fn crash(&self) {
        let pid = self.latest_pid().to_string();
        let status = std::process::Command::new("/bin/kill")
            .args(["-KILL", pid.as_str()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    pub(super) async fn start_pending_server(&self) -> PendingWorkerServer {
        self.start_pending_server_with_id(WorkerId(14)).await
    }

    pub(super) async fn start_pending_server_with_id(
        &self,
        worker_id: WorkerId,
    ) -> PendingWorkerServer {
        let secret = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(secret) = std::fs::read_to_string(&self.secret) {
                    break secret.trim().to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let dispatches = Arc::new(AtomicUsize::new(0));
        let dispatched = Arc::new(Notify::new());
        let handler_dispatches = Arc::clone(&dispatches);
        let handler_dispatched = Arc::clone(&dispatched);
        let handler: OperationHandler = Arc::new(move |_| -> OperationFuture {
            handler_dispatches.fetch_add(1, Ordering::SeqCst);
            handler_dispatched.notify_waiters();
            Box::pin(std::future::pending())
        });
        let running = HttpServer::new(
            WorkerCredentials {
                worker_id,
                worker_epoch: 1,
                secret: SecretString::from(secret),
            },
            handler,
        )
        .serve("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
        let endpoint_tmp = self.endpoint.with_extension("tmp");
        std::fs::write(&endpoint_tmp, format!("{}\n", running.bound)).unwrap();
        std::fs::rename(endpoint_tmp, &self.endpoint).unwrap();
        PendingWorkerServer {
            running: Some(running),
            dispatches,
            dispatched,
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessWorkerFixture {
    fn drop(&mut self) {
        if self.start_count() == 0 || !self.process_is_alive() {
            return;
        }
        let pid = self.latest_pid().to_string();
        let _ = std::process::Command::new("/bin/kill")
            .args(["-KILL", pid.as_str()])
            .status();
    }
}

#[cfg(unix)]
pub(super) struct PendingWorkerServer {
    pub(super) running: Option<ServerRunning>,
    pub(super) dispatches: Arc<AtomicUsize>,
    pub(super) dispatched: Arc<Notify>,
}

#[cfg(unix)]
impl PendingWorkerServer {
    pub(super) async fn stop(mut self) {
        let running = self.running.take().unwrap();
        let _ = running.shutdown.send(());
        running.joined.await.unwrap();
    }
}

#[cfg(unix)]
impl Drop for PendingWorkerServer {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = running.shutdown.send(());
            running.joined.abort();
        }
    }
}

#[cfg(unix)]
pub(super) async fn wait_for_process_starts(fixture: &ProcessWorkerFixture, expected: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.start_count() < expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(unix)]
pub(super) async fn wait_for_event_count(control: &FakeControlPlane, event: &str, expected: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let count = control
                .events
                .lock()
                .await
                .iter()
                .filter(|recorded| recorded.as_str() == event)
                .count();
            if count >= expected {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

pub(super) async fn wait_for_count_bounded(notify: &Notify, count: &AtomicUsize, expected: usize) {
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_count(notify, count, expected),
    )
    .await
    .unwrap();
}

pub(super) fn loaded_config() -> LoadedAgentConfig {
    loaded_config_with_worker(worker())
}

pub(super) fn loaded_config_with_worker(worker: WorkerConfig) -> LoadedAgentConfig {
    LoadedAgentConfig {
        config: AgentConfig {
            control_plane_url: "http://127.0.0.1:1".to_owned(),
            ca_cert: None,
            node_id: NodeId(7),
            poll_interval_ms: 50,
            lease_ttl_seconds: 6,
            progress_idle_timeout_seconds: 5,
            shutdown_grace_seconds: 1,
            storage_roots: Vec::new(),
            node_token: TokenSource::Env {
                name: "VOOM_NODE_TOKEN".to_owned(),
            },
            probe_hash_reuse: false,
            max_parallel_jobs: 1,
            workers: vec![worker],
        },
        node_token: SecretString::from("node-secret"),
    }
}

pub(super) fn context(control: Arc<FakeControlPlane>) -> CoordinatorContext {
    CoordinatorContext {
        tool_runs: ToolRunQueue::start(control.clone(), NodeId(7)),
        client: control,
        scan_client: None,
        endpoints: ChildEndpointRegistry::new(&[]),
        node_id: NodeId(7),
        incarnation_id: incarnation(),
        worker_id: WorkerId(14),
        lease_ttl: Duration::from_secs(6),
        progress_timeout: Duration::from_secs(5),
        poll_interval: Duration::from_millis(50),
        shutdown_grace: Duration::from_secs(1),
        budgets: ShutdownBudgets::DEFAULT,
        worker: worker(),
        fatal_tx: mpsc::unbounded_channel().0,
        storage_roots: HashMap::new(),
        probe_hash_reuse: false,
    }
}

pub(super) fn worker() -> WorkerConfig {
    WorkerConfig {
        name: "echo".to_owned(),
        program: PathBuf::from("/bin/echo"),
        args: Vec::new(),
        operations: vec![OperationKind::ProbeFile],
        artifact_access: vec![ArtifactAccessMode::SharedMount],
        dependencies: crate::config::WorkerDependencyPaths::default(),
        accelerator: None,
        max_parallel: 2,
    }
}

pub(super) fn credentials() -> WorkerCredentials {
    WorkerCredentials {
        worker_id: WorkerId(14),
        worker_epoch: 1,
        secret: SecretString::from("worker-secret"),
    }
}

pub(super) async fn held_lease(permits: Arc<Semaphore>) -> HeldLeaseGuard {
    HeldLeaseGuard {
        dispatch: dispatch(json!({"path": "/media/a.mkv"})),
        _permit: permits.acquire_owned().await.unwrap(),
    }
}

pub(super) fn dispatch(payload: JsonValue) -> LeaseDispatch {
    dispatch_with_payload(11, payload)
}

pub(super) fn dispatch_with_lease(lease_id: u64) -> LeaseDispatch {
    dispatch_with_payload(lease_id, json!({"path": "/media/a.mkv"}))
}

pub(super) fn dispatch_with_payload(lease_id: u64, payload: JsonValue) -> LeaseDispatch {
    LeaseDispatch {
        lease_id: LeaseId(lease_id),
        scheduler_decision_id: 12,
        ticket_id: TicketId(13),
        worker_id: WorkerId(14),
        operation: "hash_file".to_owned(),
        dispatch_payload: payload,
        lease_ttl_seconds: 6,
        heartbeat_after_seconds: 1,
        artifact_access_plan: access_plan(),
    }
}

pub(super) fn access_plan() -> ArtifactAccessPlan {
    ArtifactAccessPlan {
        id: 15,
        owner_node_id: None,
        access_evidence: None,
    }
}

pub(super) fn idle() -> AcquireOutcome {
    AcquireOutcome::Idle(AcquireIdle {
        worker_id: WorkerId(14),
        scheduler_decision_id: 12,
    })
}

pub(super) fn lease_heartbeat_outcome(lease_id: LeaseId) -> LeaseHeartbeatOutcome {
    LeaseHeartbeatOutcome {
        lease_id,
        worker_id: WorkerId(14),
        ttl_seconds: 6,
    }
}

pub(super) fn incarnation() -> NodeIncarnationId {
    "0123456789abcdef0123456789abcdef".parse().unwrap()
}

pub(super) fn pending_heartbeat_handle() -> NodeHeartbeatHandle {
    let (stop_tx, _stop_rx) = watch::channel(false);
    let joined = tokio::spawn(std::future::pending());
    NodeHeartbeatHandle {
        stop_tx,
        joined,
        stop_observer: None,
    }
}

pub(super) fn observed_heartbeat_handle(
    observer: Arc<dyn Fn() + Send + Sync>,
) -> NodeHeartbeatHandle {
    let (stop_tx, _stop_rx) = watch::channel(false);
    let joined = tokio::spawn(std::future::pending());
    NodeHeartbeatHandle {
        stop_tx,
        joined,
        stop_observer: Some(observer),
    }
}

pub(super) struct CancellationBeforeDropTrace {
    pub(super) cancellation: watch::Receiver<LeaseCancellation>,
    pub(super) trace: Arc<StdMutex<Vec<&'static str>>>,
}

impl Drop for CancellationBeforeDropTrace {
    fn drop(&mut self) {
        if *self.cancellation.borrow() == LeaseCancellation::Fenced {
            self.trace.lock().unwrap().push("cancellation-fenced");
        }
        self.trace.lock().unwrap().push("task-drop");
    }
}

pub(super) async fn wait_for_count(notify: &Notify, count: &AtomicUsize, expected: usize) {
    loop {
        let notified = notify.notified();
        if count.load(Ordering::SeqCst) >= expected {
            return;
        }
        notified.await;
    }
}

pub(super) async fn advance_seconds(seconds: u64) {
    for _ in 0..seconds {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
}

/// A lease `JoinSet` whose one task never finishes, with its cancellation and
/// shutdown channels. The `Sender` halves are returned so a test can publish a
/// kind and keep the channels open.
pub(super) fn never_settling_leases() -> (
    watch::Sender<LeaseCancellation>,
    JoinSet<()>,
    watch::Sender<ShutdownKind>,
    watch::Receiver<ShutdownKind>,
) {
    leases_settling_after(None)
}

/// The same, with the one lease task finishing after `after` (or never, on `None`).
pub(super) fn leases_settling_after(
    after: Option<Duration>,
) -> (
    watch::Sender<LeaseCancellation>,
    JoinSet<()>,
    watch::Sender<ShutdownKind>,
    watch::Receiver<ShutdownKind>,
) {
    let (cancel_tx, _cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let mut leases = JoinSet::new();
    match after {
        Some(delay) => leases.spawn(async move { tokio::time::sleep(delay).await }),
        None => leases.spawn(std::future::pending()),
    };
    (cancel_tx, leases, shutdown_tx, shutdown_rx)
}

pub(super) struct DispatchDropGuard<'a>(pub(super) &'a AtomicBool);

impl Drop for DispatchDropGuard<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone, Default)]
pub(super) struct FenceCapture(pub(super) Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for FenceCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl FenceCapture {
    pub(super) fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + use<> {
        let capture = self.clone();
        tracing_subscriber::fmt()
            .without_time()
            .json()
            .with_writer(move || capture.clone())
            .finish()
    }

    pub(super) fn assert_local_fence(&self) {
        let bytes = self.0.lock().unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        let events: Vec<JsonValue> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events.len(),
            1,
            "expected one local-fence diagnostic: {text}"
        );
        assert_eq!(events[0]["level"], "WARN");
        assert_eq!(events[0]["fields"]["event"], "lease_local_fence");
        assert_eq!(events[0]["fields"]["lease_id"], "11");
        assert_eq!(events[0]["fields"]["ticket_id"], "13");
        assert_eq!(events[0]["fields"]["recovery_pending"], true);
        assert!(!text.contains("/media"));
        assert!(!text.contains("secret"));
    }
}
