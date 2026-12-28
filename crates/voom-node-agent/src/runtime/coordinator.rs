use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::control_plane::{ControlPlaneApi, root_filesystem_identity, set_worker_readiness};
use super::lease::{Acquired, acquire_one, run_lease};
use super::schedule::{acquisition_poll_delay, derive_schedule_rng};
use super::shutdown::{
    LeaseCancellation, LeaseSettlement, RuntimeFatal, ShutdownBudgets, ShutdownKind,
    drain_finished_leases, settle_leases_after_child_crash, settle_leases_for_shutdown,
};
use super::{ChildEndpoint, ChildEndpointRegistry};
use crate::child::{ChildErrorKind, ChildSpec, ChildSupervisor, RunningChild};
use crate::client::{ControlPlaneClient, StorageRootProof};
use crate::config::WorkerConfig;
use crate::tool_runs::ToolRunQueue;
use rand::Rng;
use rand::rngs::StdRng;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use voom_core::{NodeIncarnationId, VoomError, WorkerId};

pub(super) const RESTART_DELAY: Duration = Duration::from_millis(250);

pub(super) const CRASH_LIMIT: u32 = 3;
pub(super) const CRASH_WINDOW: Duration = Duration::from_mins(1);

#[derive(Clone)]
pub(crate) struct CoordinatorContext {
    pub(crate) client: Arc<dyn ControlPlaneApi>,
    /// Concrete HTTP transport for the scan-session pump; absent in tests.
    pub(crate) scan_client: Option<Arc<ControlPlaneClient>>,
    pub(crate) node_id: voom_core::NodeId,
    pub(crate) incarnation_id: NodeIncarnationId,
    pub(crate) worker_id: WorkerId,
    pub(crate) lease_ttl: Duration,
    pub(crate) progress_timeout: Duration,
    pub(crate) poll_interval: Duration,
    pub(crate) shutdown_grace: Duration,
    pub(crate) budgets: ShutdownBudgets,
    pub(crate) worker: WorkerConfig,
    pub(crate) endpoints: ChildEndpointRegistry,
    /// Configured storage-root provider locators by root id (spawn-time
    /// index shared with the commit coordinator); media dispatch resolves
    /// location handles against it.
    pub(crate) storage_roots: HashMap<u64, PathBuf>,
    /// Owner-node `probe_hash_reuse` setting, consumed by the scan pump.
    pub(crate) probe_hash_reuse: bool,
    pub(crate) tool_runs: ToolRunQueue,
    pub(crate) fatal_tx: mpsc::UnboundedSender<RuntimeFatal>,
}

#[derive(Debug)]
pub(crate) enum CoordinatorExit {
    Shutdown(LeaseSettlement),
    RestartExhausted,
    Fatal(RuntimeFatal),
}

/// Publishes one coordinator's live child into the shared endpoint registry.
pub(super) fn publish_child_endpoint(context: &CoordinatorContext, child: &RunningChild) {
    context.endpoints.publish(
        &context.worker.name,
        ChildEndpoint {
            client: child.client(),
            credentials: child.spec().credentials().clone(),
            operations: context.worker.operations.clone(),
        },
    );
}

pub(super) async fn run_coordinator(
    mut child: RunningChild,
    context: CoordinatorContext,
    mut shutdown: watch::Receiver<ShutdownKind>,
    mut schedule_rng: StdRng,
) -> CoordinatorExit {
    let permits = Arc::new(Semaphore::new(context.worker.max_parallel as usize));
    let mut leases = JoinSet::new();
    let mut crashes = CrashBudget::new();
    let (cancel_tx, _) = watch::channel(LeaseCancellation::Running);
    let mut poll_before_acquire = false;
    publish_child_endpoint(&context, &child);
    loop {
        drain_finished_leases(&mut leases);
        let event = if poll_before_acquire {
            poll_before_acquire = false;
            acquisition_poll_event(
                context.poll_interval,
                &mut schedule_rng,
                &mut shutdown,
                child.wait_for_exit(),
            )
            .await
        } else {
            let acquire = acquire_one(&context, Arc::clone(&permits));
            tokio::pin!(acquire);
            tokio::select! {
                changed = shutdown.changed() => {
                    let kind = if changed.is_err() {
                        ShutdownKind::Fenced
                    } else {
                        *shutdown.borrow()
                    };
                    CoordinatorEvent::Shutdown(kind)
                }
                status = child.wait_for_exit() => CoordinatorEvent::ChildExit(status.map(|_| ())),
                result = &mut acquire => CoordinatorEvent::Acquire(result),
            }
        };
        match event {
            CoordinatorEvent::Acquire(Ok(Acquired::Idle)) => {
                poll_before_acquire = true;
            }
            CoordinatorEvent::Acquire(Ok(Acquired::Lease(lease))) => {
                let lease_context = context.clone();
                let client = child.client();
                let credentials = child.spec().credentials().clone();
                let lease_rng = derive_schedule_rng(&mut schedule_rng);
                leases.spawn(run_lease(
                    *lease,
                    client,
                    credentials,
                    lease_context,
                    // A new receiver, so that a cancellation from before a restart of the
                    // worker does not end this lease.
                    cancel_tx.subscribe(),
                    shutdown.clone(),
                    lease_rng,
                ));
            }
            CoordinatorEvent::Acquire(Ok(Acquired::Terminal)) => {
                // A lease that validated as terminal yields nothing to run. Without this the
                // coordinator spins acquire/heartbeat pairs at full rate.
                poll_before_acquire = true;
            }
            CoordinatorEvent::Acquire(Err(error)) => return CoordinatorExit::Fatal(error),
            CoordinatorEvent::Shutdown(kind) => {
                let settlement = settle_leases_for_shutdown(
                    &cancel_tx,
                    &mut leases,
                    &mut shutdown,
                    kind,
                    Some(Instant::now() + context.budgets.call),
                )
                .await;
                let supervisor =
                    ChildSupervisor::new(context.shutdown_grace, context.budgets.reap_after_kill);
                let _ = supervisor.shutdown_all(vec![child]).await;
                return CoordinatorExit::Shutdown(settlement);
            }
            CoordinatorEvent::ChildExit(Ok(())) => {
                match restart_after_child_exit(
                    child,
                    &context,
                    &cancel_tx,
                    &mut leases,
                    &mut shutdown,
                    &mut crashes,
                )
                .await
                {
                    Ok(restarted) => child = restarted,
                    Err(CoordinatorExit::RestartExhausted) if context.worker.only_scores() => {
                        return without_scorer(&context, &mut shutdown).await;
                    }
                    Err(exit) => return exit,
                }
            }
            CoordinatorEvent::ChildExit(Err(error)) => {
                return CoordinatorExit::Fatal(RuntimeFatal::Internal(error.to_string()));
            }
            CoordinatorEvent::PollElapsed => {}
        }
    }
}

/// Waits for the end of the agent, whose other workers go on. The control plane already has this
/// worker as not ready.
async fn without_scorer(
    context: &CoordinatorContext,
    shutdown: &mut watch::Receiver<ShutdownKind>,
) -> CoordinatorExit {
    tracing::error!(
        event = "scorer_worker_given_up",
        worker = context.worker.name,
        "a worker that only scores quality ended too often; the node agent goes on without it \
         until it is started again"
    );
    // An error means that the agent has ended.
    let _ = shutdown
        .wait_for(|kind| *kind != ShutdownKind::Running)
        .await;
    CoordinatorExit::Shutdown(LeaseSettlement::Completed)
}

/// Await `work`, abandoning it once a shutdown is in flight.
///
/// The predicate runs on a **clone** of the receiver. `changed()` on the original
/// would mark the value seen, and that value is sent exactly once; the
/// `cancel_and_wait` wait immediately below is deliberately unbounded and
/// `shutdown.changed()` is its only escape, so consuming the notification here would
/// strand it against the same unresponsive control plane. A clone tracks its own seen
/// version, and `wait_for` checks the current value first.
pub(crate) async fn until_shutdown<F, T>(
    shutdown: &watch::Receiver<ShutdownKind>,
    work: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    let mut watcher = shutdown.clone();
    tokio::select! {
        value = work => Some(value),
        _ = watcher.wait_for(|kind| *kind != ShutdownKind::Running) => None,
    }
}

/// Reap `child` and report the shutdown that interrupted a restart.
pub(super) async fn shutdown_during_restart(
    context: &CoordinatorContext,
    child: RunningChild,
) -> CoordinatorExit {
    // Mirrors the shutdown branch above: closed and reaped through the supervisor
    // rather than left to `Drop`, which `SIGKILL`s. That matters most at the `Ready`
    // call site, where the child is a freshly launched replacement that has not run
    // and would otherwise lose its `shutdown_grace_seconds`; at the `restart_child`
    // site the child has already exited and this only collects its status.
    let supervisor = ChildSupervisor::new(context.shutdown_grace, context.budgets.reap_after_kill);
    let _ = supervisor.shutdown_all(vec![child]).await;
    CoordinatorExit::Shutdown(LeaseSettlement::Completed)
}

pub(super) async fn restart_after_child_exit(
    child: RunningChild,
    context: &CoordinatorContext,
    cancel_tx: &watch::Sender<LeaseCancellation>,
    leases: &mut JoinSet<()>,
    shutdown: &mut watch::Receiver<ShutdownKind>,
    crashes: &mut CrashBudget,
) -> Result<RunningChild, CoordinatorExit> {
    context.endpoints.unpublish(&context.worker.name);
    // A readiness update for a worker that is going away is not worth waiting on, and
    // this call reaches the retrying client. Left unraced, a coordinator blocked here
    // holds up the whole shutdown tail for the client's full retry budget.
    let readiness = until_shutdown(
        shutdown,
        set_worker_readiness(
            context.client.as_ref(),
            context.node_id,
            context.incarnation_id,
            context.worker_id,
            None,
        ),
    )
    .await;
    if let Some(Err(error)) = readiness {
        return Err(CoordinatorExit::Fatal(RuntimeFatal::ControlPlane(error)));
    }
    // Settling consumes any shutdown notification, so it must be returned
    // instead of falling through to a restart waiting on an observed change.
    if let Some(settlement) =
        settle_leases_after_child_crash(cancel_tx, leases, shutdown, context.budgets.call).await
    {
        let supervisor =
            ChildSupervisor::new(context.shutdown_grace, context.budgets.reap_after_kill);
        let _ = supervisor.shutdown_all(vec![child]).await;
        return Err(CoordinatorExit::Shutdown(settlement));
    }
    if crashes.record_and_exhausted() {
        return Err(CoordinatorExit::RestartExhausted);
    }
    tokio::time::sleep(RESTART_DELAY).await;
    let spec = child.spec().clone();
    // Restarting a worker the agent is shutting down is wasted work, and an accelerator
    // launch can take three NVIDIA startup timeouts — minutes the tail cannot absorb.
    let Some(restarted) = until_shutdown(shutdown, restart_child(context, spec)).await else {
        return Err(shutdown_during_restart(context, child).await);
    };
    let restarted = restarted.map_err(|_| CoordinatorExit::RestartExhausted)?;
    let readiness = until_shutdown(
        shutdown,
        set_worker_readiness(
            context.client.as_ref(),
            context.node_id,
            context.incarnation_id,
            context.worker_id,
            Some(restarted.bound()),
        ),
    )
    .await;
    let Some(readiness) = readiness else {
        return Err(shutdown_during_restart(context, restarted).await);
    };
    readiness.map_err(|error| CoordinatorExit::Fatal(RuntimeFatal::ControlPlane(error)))?;
    publish_child_endpoint(context, &restarted);
    Ok(restarted)
}

/// Bounds children that start cleanly and then crash. [`ChildSupervisor`] only counts
/// consecutive *launch* failures and resets that count on a successful launch, so without
/// this a worker that serves handshake and then dies on every dispatch respawns forever.
pub(super) struct CrashBudget {
    pub(super) window_started: Instant,
    pub(super) crashes: u32,
}

impl CrashBudget {
    pub(super) fn new() -> Self {
        Self {
            window_started: Instant::now(),
            crashes: 0,
        }
    }

    /// Record one crash episode and report whether this window's budget is spent.
    pub(super) fn record_and_exhausted(&mut self) -> bool {
        if self.window_started.elapsed() >= CRASH_WINDOW {
            self.window_started = Instant::now();
            self.crashes = 0;
        }
        self.crashes += 1;
        self.crashes > CRASH_LIMIT
    }
}

pub(super) async fn restart_child(
    context: &CoordinatorContext,
    spec: ChildSpec,
) -> Result<RunningChild, ChildErrorKind> {
    let mut supervisor =
        ChildSupervisor::new(context.shutdown_grace, context.budgets.reap_after_kill)
            .with_tool_runs(context.tool_runs.clone());
    loop {
        match supervisor.restart(&spec).await {
            Ok(child) => return Ok(child),
            Err(error) if error.kind() == ChildErrorKind::RestartExhausted => {
                return Err(ChildErrorKind::RestartExhausted);
            }
            Err(_) => tokio::time::sleep(RESTART_DELAY).await,
        }
    }
}

pub(super) enum CoordinatorEvent {
    Acquire(Result<Acquired, RuntimeFatal>),
    ChildExit(Result<(), crate::child::ChildError>),
    PollElapsed,
    Shutdown(ShutdownKind),
}

pub(super) async fn acquisition_poll_event<F, T>(
    interval: Duration,
    rng: &mut impl Rng,
    shutdown: &mut watch::Receiver<ShutdownKind>,
    child_exit: F,
) -> CoordinatorEvent
where
    F: Future<Output = Result<T, crate::child::ChildError>>,
{
    let delay = acquisition_poll_delay(interval, rng);
    wait_for_acquisition_poll(delay, shutdown, child_exit).await
}

pub(super) async fn wait_for_acquisition_poll<F, T>(
    delay: Duration,
    shutdown: &mut watch::Receiver<ShutdownKind>,
    child_exit: F,
) -> CoordinatorEvent
where
    F: Future<Output = Result<T, crate::child::ChildError>>,
{
    tokio::select! {
        changed = shutdown.changed() => {
            let kind = if changed.is_err() {
                ShutdownKind::Fenced
            } else {
                *shutdown.borrow()
            };
            CoordinatorEvent::Shutdown(kind)
        }
        status = child_exit => CoordinatorEvent::ChildExit(status.map(|_| ())),
        () = tokio::time::sleep(delay) => CoordinatorEvent::PollElapsed,
    }
}

impl CoordinatorContext {
    pub(super) fn worker_id(&self) -> WorkerId {
        self.worker_id
    }
}
/// Index the configured storage-root provider locators by root id, rejecting
/// duplicate bindings at spawn time.
pub(super) async fn validated_storage_roots(
    bindings: &[crate::config::StorageRootBinding],
) -> Result<Vec<StorageRootProof>, VoomError> {
    let mut proofs = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let invalid = |error| {
            VoomError::Config(format!(
                "validate storage root {} at {}: {error}",
                binding.storage_root_id,
                binding.provider_locator.display()
            ))
        };
        let canonical = tokio::fs::canonicalize(&binding.provider_locator)
            .await
            .map_err(invalid)?;
        let metadata = tokio::fs::metadata(&canonical).await.map_err(invalid)?;
        if !metadata.is_dir() {
            return Err(VoomError::Config(format!(
                "storage root {} must resolve to a directory",
                binding.storage_root_id
            )));
        }
        // Opening the directory proves access without touching media or creating a probe file.
        let _directory = tokio::fs::read_dir(&canonical).await.map_err(invalid)?;
        let activation_identity = root_filesystem_identity(&metadata).ok_or_else(|| {
            VoomError::Config(
                "storage root activation requires Unix filesystem identity".to_owned(),
            )
        })?;
        let locator = binding.provider_locator.to_str().ok_or_else(|| {
            VoomError::Config(format!(
                "storage root {} provider locator must be UTF-8",
                binding.storage_root_id
            ))
        })?;
        proofs.push(StorageRootProof {
            storage_root_id: voom_core::StorageRootId(binding.storage_root_id),
            provider_locator: voom_core::ProviderLocator::new(locator.to_owned())?,
            activation_identity,
        });
    }
    Ok(proofs)
}

#[cfg(test)]
#[path = "coordinator_test.rs"]
mod tests;
