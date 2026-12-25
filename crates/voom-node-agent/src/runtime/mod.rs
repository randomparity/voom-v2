use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use self::control_plane::set_worker_readiness;
use self::coordinator::{run_coordinator, validated_storage_roots};
use self::heartbeat::{
    NodeHeartbeatHandle, NodeHeartbeatTiming, heartbeat_interval, node_heartbeat_loop,
    send_node_heartbeat,
};
use self::schedule::{derive_schedule_rng, random_hex, schedule_rng_from};
use self::shutdown::{
    RuntimeExit, ShutdownProgress, ShutdownSignalPhase, coordinator_exit, forced_shutdown_error,
    forward_os_shutdowns, forward_shutdowns, run_shutdown_tail_within, shutdown_deadline_error,
    shutdown_kind_for_exit, signal_phase_for_exit, until_second_signal, wait_for_coordinators,
};
use crate::child::{ChildSpec, ChildSupervisor, RunningChild};
use crate::client::{
    ActivateOutcome, ActivateRequest, ActivatedWorker, ControlPlaneClient, DeactivateRequest,
    RetryRequest, WorkerDeclaration,
};
use crate::commit::{CommitCoordinatorContext, run_commit_coordinator};
use crate::config::{LoadedAgentConfig, WorkerConfig};
use crate::original_swap::run_original_swap_coordinator;
use crate::tool_runs::ToolRunQueue;
use rand::TryRngCore;
use rand::rngs::{OsRng, StdRng};
use secrecy::SecretString;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use voom_core::{
    NodeIncarnationEndReason, NodeIncarnationId, OperationKind, VoomError, WorkerReadiness,
};
use voom_worker_protocol::{ClientHandle, WorkerCredentials};

mod control_plane;
mod coordinator;
#[cfg(test)]
mod fakes_test_support;
#[cfg(test)]
mod fixtures_test_support;
mod heartbeat;
mod lease;
mod schedule;
mod shutdown;

pub(crate) use self::control_plane::{ControlPlaneApi, storage_root_bindings};
pub(crate) use self::coordinator::{CoordinatorContext, CoordinatorExit, until_shutdown};
pub use self::lease::HeldLeaseGuard;
pub(crate) use self::lease::{
    LeaseOutcome, consume_progress_stream, open_worker_stream, open_worker_stream_with_key,
    stream_failure_class,
};
pub(crate) use self::schedule::{centered_jitter, duration_millis_u32, new_key};
pub use self::shutdown::ShutdownBudgets;
pub(crate) use self::shutdown::{LeaseSettlement, RuntimeFatal, ShutdownForce, ShutdownKind};

/// How long an exiting agent waits for its last tool-run reports. Less than one shutdown call
/// budget, so sending them beside the last call adds nothing to the shutdown tail.
const TOOL_RUN_EXIT_LIMIT: Duration = Duration::from_secs(5);

/// One live child's dispatch surface, published by its coordinator so the
/// scan-session pump can reach workers it does not own (ADR 0077 plan-review
/// finding b: one coordinator owns exactly one child).
#[derive(Clone, Debug)]
pub(crate) struct ChildEndpoint {
    pub(crate) client: Arc<dyn ClientHandle>,
    pub(crate) credentials: WorkerCredentials,
    pub(crate) operations: Vec<OperationKind>,
}

/// Shared per-incarnation map of logical worker name to that worker's live
/// child endpoint. Coordinators publish on startup and after every restart;
/// consumers observe the live handle or `None` while the child is down.
#[derive(Clone, Debug, Default)]
pub(crate) struct ChildEndpointRegistry {
    entries: Arc<HashMap<String, watch::Sender<Option<ChildEndpoint>>>>,
}

impl ChildEndpointRegistry {
    pub(crate) fn new(workers: &[WorkerConfig]) -> Self {
        let entries = workers
            .iter()
            .map(|worker| (worker.name.clone(), watch::channel(None).0))
            .collect();
        Self {
            entries: Arc::new(entries),
        }
    }

    pub(crate) fn publish(&self, logical_name: &str, endpoint: ChildEndpoint) {
        if let Some(sender) = self.entries.get(logical_name) {
            sender.send_replace(Some(endpoint));
        }
    }

    /// Marks the named child down so consumers wait for the restart instead
    /// of dispatching into a dead handle.
    pub(crate) fn unpublish(&self, logical_name: &str) {
        if let Some(sender) = self.entries.get(logical_name) {
            sender.send_replace(None);
        }
    }

    /// Resolves the live endpoint whose declared operations include
    /// `operation`, or `None` while every matching child is down.
    pub(crate) fn resolve(&self, operation: OperationKind) -> Option<ChildEndpoint> {
        self.entries
            .values()
            .filter_map(|sender| sender.borrow().clone())
            .find(|endpoint| endpoint.operations.contains(&operation))
    }
}

/// Owns one node incarnation from activation through ordered deactivation.
#[derive(Debug)]
pub struct AgentRuntime {
    config: LoadedAgentConfig,
    client: Arc<dyn ControlPlaneApi>,
    /// Concrete HTTP transport for the scan-session pump; absent in tests
    /// that inject a fake [`ControlPlaneApi`], whose leases never route there.
    scan_client: Option<Arc<ControlPlaneClient>>,
    budgets: ShutdownBudgets,
}

impl AgentRuntime {
    /// Build an agent runtime from validated configuration.
    ///
    /// # Errors
    ///
    /// Returns a configuration error when the control-plane client cannot be built.
    pub fn new(config: LoadedAgentConfig) -> Result<Self, VoomError> {
        let client = ControlPlaneClient::from_config(&config)?;
        let client = Arc::new(client);
        Ok(Self {
            config,
            scan_client: Some(Arc::clone(&client)),
            client,
            budgets: ShutdownBudgets::DEFAULT,
        })
    }

    #[cfg(test)]
    fn with_client(config: LoadedAgentConfig, client: Arc<dyn ControlPlaneApi>) -> Self {
        Self::with_client_and_budgets(config, client, ShutdownBudgets::DEFAULT)
    }

    #[cfg(test)]
    fn with_client_and_budgets(
        config: LoadedAgentConfig,
        client: Arc<dyn ControlPlaneApi>,
        budgets: ShutdownBudgets,
    ) -> Self {
        Self {
            config,
            scan_client: None,
            client,
            budgets,
        }
    }

    /// Run until SIGINT or SIGTERM requests an orderly shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error when activation, child supervision, fencing, or deactivation fails.
    pub async fn run(self) -> Result<(), VoomError> {
        let (signal_tx, signal_rx) = mpsc::unbounded_channel();
        let runtime = self.run_with_shutdowns(signal_rx);
        let signals = forward_os_shutdowns(signal_tx);
        tokio::pin!(runtime, signals);
        tokio::select! {
            result = &mut runtime => result,
            () = &mut signals => Err(VoomError::Internal(
                "node-agent signal listener stopped unexpectedly".to_owned(),
            )),
        }
    }

    /// Run until the supplied shutdown future resolves.
    ///
    /// This seam lets black-box tests request shutdown without sending a process-wide signal.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::run`].
    pub async fn run_until<F>(self, shutdown: F) -> Result<(), VoomError>
    where
        F: Future<Output = ()> + Send,
    {
        self.run_until_signals(shutdown, std::future::pending())
            .await
    }

    async fn run_until_signals<F, S>(self, first: F, second: S) -> Result<(), VoomError>
    where
        F: Future<Output = ()> + Send,
        S: Future<Output = ()> + Send,
    {
        let (signal_tx, signal_rx) = mpsc::unbounded_channel();
        let runtime = self.run_with_shutdowns(signal_rx);
        let signals = async move {
            forward_shutdowns(first, second, signal_tx).await;
            std::future::pending::<()>().await;
        };
        tokio::pin!(runtime, signals);
        tokio::select! {
            result = &mut runtime => result,
            () = &mut signals => unreachable!("shutdown forwarder remains pending"),
        }
    }

    async fn run_with_shutdowns(
        self,
        signals: mpsc::UnboundedReceiver<()>,
    ) -> Result<(), VoomError> {
        self.run_with_shutdowns_from_rng(signals, &mut OsRng).await
    }

    async fn run_with_shutdowns_from_rng<R>(
        self,
        signals: mpsc::UnboundedReceiver<()>,
        source: &mut R,
    ) -> Result<(), VoomError>
    where
        R: TryRngCore,
    {
        let schedule_rng = schedule_rng_from(source)?;
        self.run_with_seeded_shutdowns(signals, schedule_rng).await
    }

    async fn run_with_seeded_shutdowns(
        self,
        signals: mpsc::UnboundedReceiver<()>,
        schedule_rng: StdRng,
    ) -> Result<(), VoomError> {
        let tool_runs = ToolRunQueue::start(self.client.clone(), self.config.config.node_id);
        self.run_incarnation(signals, schedule_rng, &tool_runs)
            .await
    }

    async fn run_incarnation(
        self,
        mut signals: mpsc::UnboundedReceiver<()>,
        mut schedule_rng: StdRng,
        tool_runs: &ToolRunQueue,
    ) -> Result<(), VoomError> {
        let incarnation_id = NodeIncarnationId::generate()?;
        let activation = tokio::select! {
            result = self.activate(incarnation_id) => result?,
            _ = signals.recv() => return Ok(()),
        };
        let (fatal_tx, mut fatal_rx) = mpsc::unbounded_channel();
        let node_heartbeat_rng = derive_schedule_rng(&mut schedule_rng);
        let node_heartbeat = self
            .start_node_heartbeat(
                incarnation_id,
                activation.heartbeat_ttl_seconds,
                fatal_tx.clone(),
                node_heartbeat_rng,
            )
            .await?;

        crate::quality_folders::remove_after_crash(&storage_root_bindings(&self.config.config)?)
            .await;
        let specs = self.child_specs(&activation)?;
        let startup_supervisor =
            ChildSupervisor::new(self.shutdown_grace(), self.budgets.reap_after_kill)
                .with_tool_runs(tool_runs.clone());
        let children = match startup_supervisor.start_all(specs).await {
            Ok(children) => children,
            Err(error) => {
                node_heartbeat.stop();
                self.deactivate_after_startup_failure(incarnation_id, &mut signals, tool_runs)
                    .await?;
                return Err(VoomError::ExternalSystemUnavailable(format!(
                    "start node-agent children: {error}"
                )));
            }
        };
        if let Err(error) = self
            .mark_started_children_ready(incarnation_id, &children)
            .await
        {
            node_heartbeat.stop();
            let shutdown = startup_supervisor.shutdown_all(children).await;
            self.deactivate_after_startup_failure(incarnation_id, &mut signals, tool_runs)
                .await?;
            if let Err(shutdown_error) = shutdown {
                return Err(VoomError::ExternalSystemUnavailable(format!(
                    "mark node-agent children ready: {error}; shut down children: {shutdown_error}"
                )));
            }
            return Err(VoomError::ExternalSystemUnavailable(format!(
                "mark node-agent children ready: {error}"
            )));
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownKind::Running);
        let mut coordinators = self.spawn_coordinators(
            children,
            incarnation_id,
            &shutdown_rx,
            &fatal_tx,
            tool_runs,
            &mut schedule_rng,
        )?;
        let exit = tokio::select! {
            signal = signals.recv() => {
                if signal.is_some() {
                    RuntimeExit::Graceful
                } else {
                    RuntimeExit::Fatal(RuntimeFatal::Internal(
                        "node-agent shutdown signal source closed".to_owned(),
                    ))
                }
            },
            Some(fatal) = fatal_rx.recv() => RuntimeExit::Fatal(fatal),
            joined = coordinators.join_next() => coordinator_exit(joined),
        };

        let shutdown_kind = shutdown_kind_for_exit(&exit);
        let signal_phase = signal_phase_for_exit(&exit);
        let _ = shutdown_tx.send(shutdown_kind);
        let bound = self.budgets.tail(self.shutdown_grace());
        let tail = async {
            let settled =
                wait_for_coordinators(&mut coordinators, &shutdown_tx, &mut signals, signal_phase)
                    .await;
            self.finish_shutdown_lifecycle(
                incarnation_id,
                exit,
                settled,
                node_heartbeat,
                &mut signals,
                tool_runs,
            )
            .await
        };
        run_shutdown_tail_within(bound, tail).await
    }

    /// Deactivate after a child-startup failure, within one call budget.
    ///
    /// Both startup-failure paths run this identically; they precede any shutdown tail,
    /// so each takes its own budget from now rather than sharing the tail's.
    async fn deactivate_after_startup_failure(
        &self,
        incarnation_id: NodeIncarnationId,
        signals: &mut mpsc::UnboundedReceiver<()>,
        tool_runs: &ToolRunQueue,
    ) -> Result<(), VoomError> {
        let mut signal_phase = ShutdownSignalPhase::AwaitingFirst;
        self.deactivate_or_second_signal(
            incarnation_id,
            NodeIncarnationEndReason::ChildStartupFailed,
            signals,
            &mut signal_phase,
            Instant::now() + self.budgets.call,
            tool_runs,
        )
        .await
    }

    async fn finish_shutdown_lifecycle(
        &self,
        incarnation_id: NodeIncarnationId,
        exit: RuntimeExit,
        settled: Result<ShutdownProgress, VoomError>,
        node_heartbeat: NodeHeartbeatHandle,
        signals: &mut mpsc::UnboundedReceiver<()>,
        tool_runs: &ToolRunQueue,
    ) -> Result<(), VoomError> {
        // Stop the heartbeat before propagating a coordinator join failure, or the task
        // keeps heartbeating an incarnation this runtime has already abandoned.
        node_heartbeat.stop();
        let progress = settled?;
        let mut signal_phase = progress.signal_phase;
        let reason = match &exit {
            RuntimeExit::Graceful => NodeIncarnationEndReason::GracefulShutdown,
            RuntimeExit::Fatal(_) => {
                if progress.forced != Some(ShutdownForce::Signal) {
                    let reports = async {
                        tool_runs.flush(TOOL_RUN_EXIT_LIMIT).await;
                        Ok(())
                    };
                    let deadline = Instant::now() + self.budgets.call;
                    // The fatal error is the one to return, however this wait ends.
                    let _ =
                        until_second_signal(reports, signals, &mut signal_phase, deadline).await;
                }
                return Err(exit.into_error());
            }
            RuntimeExit::RestartExhausted => NodeIncarnationEndReason::ChildRestartExhausted,
        };
        // A signal force is the operator saying stop, and skips the write as it always
        // has. A deadline expiring is not that instruction: the write is what this whole
        // bound exists to protect, and attempting it costs one more bounded call.
        if progress.forced == Some(ShutdownForce::Signal) {
            return Err(forced_shutdown_error());
        }
        self.deactivate_or_second_signal(
            incarnation_id,
            reason,
            signals,
            &mut signal_phase,
            Instant::now() + self.budgets.call,
            tool_runs,
        )
        .await?;
        if progress.forced == Some(ShutdownForce::Deadline) {
            // The write may have landed; the settlement that preceded it did not, so the
            // agent still exits unsuccessfully and names the budget rather than a signal.
            return Err(shutdown_deadline_error());
        }
        match exit {
            RuntimeExit::Graceful => Ok(()),
            RuntimeExit::RestartExhausted => Err(VoomError::ExternalSystemUnavailable(
                "node-agent child restart budget exhausted".to_owned(),
            )),
            RuntimeExit::Fatal(_) => unreachable!("fatal exits return before deactivation"),
        }
    }

    async fn activate(
        &self,
        incarnation_id: NodeIncarnationId,
    ) -> Result<ActivateOutcome, VoomError> {
        let workers = self
            .config
            .config
            .workers
            .iter()
            .map(|worker| WorkerDeclaration {
                logical_name: worker.name.clone(),
                operations: worker.operations.clone(),
                artifact_access: worker.artifact_access.clone(),
                accelerator: worker.accelerator.clone(),
                max_parallel: worker.max_parallel,
            })
            .collect();
        let request = RetryRequest::new(
            new_key("activate"),
            &ActivateRequest {
                storage_roots: validated_storage_roots(&self.config.config.storage_roots).await?,
                max_parallel_jobs: self.config.config.max_parallel_jobs,
                incarnation_id,
                workers,
            },
        )?;
        let outcome = self
            .client
            .activate(self.config.config.node_id, &request)
            .await?;
        if outcome.node_id != self.config.config.node_id || outcome.incarnation_id != incarnation_id
        {
            return Err(VoomError::ExternalSystemUnavailable(
                "activation response identity does not match the request".to_owned(),
            ));
        }
        validate_activated_workers(&self.config.config.workers, &outcome.workers)?;
        Ok(outcome)
    }

    async fn mark_started_children_ready(
        &self,
        incarnation_id: NodeIncarnationId,
        children: &[RunningChild],
    ) -> Result<(), VoomError> {
        for child in children {
            set_worker_readiness(
                self.client.as_ref(),
                self.config.config.node_id,
                incarnation_id,
                child.spec().credentials().worker_id,
                WorkerReadiness::Ready,
                child.quality_metrics(),
            )
            .await?;
        }
        Ok(())
    }

    async fn start_node_heartbeat(
        &self,
        incarnation_id: NodeIncarnationId,
        ttl_seconds: u32,
        fatal_tx: mpsc::UnboundedSender<RuntimeFatal>,
        schedule_rng: StdRng,
    ) -> Result<NodeHeartbeatHandle, VoomError> {
        send_node_heartbeat(
            self.client.as_ref(),
            self.config.config.node_id,
            incarnation_id,
        )
        .await?;
        let interval = heartbeat_interval(ttl_seconds);
        // Keep the deadline at least one interval beyond the beat. An advertised TTL of 0 or
        // 1 would otherwise be spent by the very first sleep and self-fence every start.
        let ttl = Duration::from_secs(u64::from(ttl_seconds)).max(interval.saturating_mul(2));
        let client = Arc::clone(&self.client);
        let node_id = self.config.config.node_id;
        let (stop_tx, stop_rx) = watch::channel(false);
        let joined = tokio::spawn(async move {
            node_heartbeat_loop(
                client,
                node_id,
                incarnation_id,
                NodeHeartbeatTiming { interval, ttl },
                fatal_tx,
                stop_rx,
                schedule_rng,
            )
            .await;
        });
        Ok(NodeHeartbeatHandle {
            stop_tx,
            joined,
            #[cfg(test)]
            stop_observer: None,
        })
    }

    fn child_specs(&self, activation: &ActivateOutcome) -> Result<Vec<ChildSpec>, VoomError> {
        let activated = activation
            .workers
            .iter()
            .map(|worker| (worker.logical_name.as_str(), worker))
            .collect::<HashMap<_, _>>();
        self.config
            .config
            .workers
            .iter()
            .map(|worker| {
                let descriptor = activated.get(worker.name.as_str()).ok_or_else(|| {
                    VoomError::ExternalSystemUnavailable(format!(
                        "activation omitted worker {:?}",
                        worker.name
                    ))
                })?;
                let credentials = WorkerCredentials {
                    worker_id: descriptor.worker_id,
                    worker_epoch: descriptor.worker_epoch,
                    secret: SecretString::from(random_hex(32)),
                };
                Ok(ChildSpec::from_worker(
                    worker,
                    credentials,
                    self.config.config.max_parallel_jobs,
                ))
            })
            .collect()
    }

    fn spawn_coordinators(
        &self,
        children: Vec<RunningChild>,
        incarnation_id: NodeIncarnationId,
        shutdown: &watch::Receiver<ShutdownKind>,
        fatal_tx: &mpsc::UnboundedSender<RuntimeFatal>,
        tool_runs: &ToolRunQueue,
        schedule_rng: &mut StdRng,
    ) -> Result<JoinSet<CoordinatorExit>, VoomError> {
        let workers = self
            .config
            .config
            .workers
            .iter()
            .map(|worker| (worker.name.as_str(), worker))
            .collect::<HashMap<_, _>>();
        let endpoints = ChildEndpointRegistry::new(&self.config.config.workers);
        let storage_roots = storage_root_bindings(&self.config.config)?;
        let mut coordinators = JoinSet::new();
        for child in children {
            let worker = workers.get(child.spec().logical_name()).ok_or_else(|| {
                VoomError::Internal("started child has no configuration".to_owned())
            })?;
            let context = CoordinatorContext {
                client: Arc::clone(&self.client),
                scan_client: self.scan_client.clone(),
                endpoints: endpoints.clone(),
                node_id: self.config.config.node_id,
                incarnation_id,
                worker_id: child.spec().credentials().worker_id,
                lease_ttl: Duration::from_secs(u64::from(self.config.config.lease_ttl_seconds)),
                progress_timeout: Duration::from_secs(u64::from(
                    self.config.config.progress_idle_timeout_seconds,
                )),
                poll_interval: Duration::from_millis(self.config.config.poll_interval_ms),
                shutdown_grace: self.shutdown_grace(),
                budgets: self.budgets,
                worker: (*worker).clone(),
                storage_roots: storage_roots.clone(),
                probe_hash_reuse: self.config.config.probe_hash_reuse,
                tool_runs: tool_runs.clone(),
                fatal_tx: fatal_tx.clone(),
            };
            let coordinator_rng = derive_schedule_rng(schedule_rng);
            coordinators.spawn(run_coordinator(
                child,
                context,
                shutdown.clone(),
                coordinator_rng,
            ));
        }

        let commit_rng = derive_schedule_rng(schedule_rng);
        let commit_context = CommitCoordinatorContext {
            api: Arc::clone(&self.client),
            node_id: self.config.config.node_id,
            incarnation_id,
            poll_interval: Duration::from_millis(self.config.config.poll_interval_ms),
            storage_roots,
        };
        coordinators.spawn(run_original_swap_coordinator(
            commit_context.clone(),
            shutdown.clone(),
            derive_schedule_rng(schedule_rng),
        ));
        coordinators.spawn(run_commit_coordinator(
            commit_context,
            shutdown.clone(),
            commit_rng,
        ));
        Ok(coordinators)
    }

    async fn deactivate(
        &self,
        incarnation_id: NodeIncarnationId,
        reason: NodeIncarnationEndReason,
    ) -> Result<(), VoomError> {
        let request = RetryRequest::new(
            new_key("deactivate"),
            &DeactivateRequest {
                incarnation_id,
                reason,
            },
        )?;
        self.client
            .deactivate(self.config.config.node_id, &request)
            .await?;
        Ok(())
    }

    /// Deactivate and send the last tool-run reports, letting a further termination signal
    /// abandon a wait that the control plane is not answering. Every deactivation path uses
    /// this: the runbook promises a second signal cancels blocked deactivation, without
    /// qualifying which reason ended the incarnation.
    ///
    /// `deadline` is a parameter rather than a constant read here, because three
    /// existing tests gate `deactivate` with a `Notify` that is never notified: a real
    /// timer read in place would turn each of them into a wall-clock race.
    async fn deactivate_or_second_signal(
        &self,
        incarnation_id: NodeIncarnationId,
        reason: NodeIncarnationEndReason,
        signals: &mut mpsc::UnboundedReceiver<()>,
        signal_phase: &mut ShutdownSignalPhase,
        deadline: Instant,
        tool_runs: &ToolRunQueue,
    ) -> Result<(), VoomError> {
        let deactivation = async {
            let (deactivated, ()) = tokio::join!(
                self.deactivate(incarnation_id, reason),
                tool_runs.flush(TOOL_RUN_EXIT_LIMIT)
            );
            deactivated
        };
        until_second_signal(deactivation, signals, signal_phase, deadline).await
    }

    fn shutdown_grace(&self) -> Duration {
        Duration::from_secs(u64::from(self.config.config.shutdown_grace_seconds))
    }
}

fn validate_activated_workers(
    configured: &[WorkerConfig],
    activated: &[ActivatedWorker],
) -> Result<(), VoomError> {
    if configured.len() != activated.len() {
        return Err(VoomError::ExternalSystemUnavailable(format!(
            "activation returned {} workers for {} declarations",
            activated.len(),
            configured.len()
        )));
    }
    let mut names = activated
        .iter()
        .map(|worker| worker.logical_name.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    let mut expected = configured
        .iter()
        .map(|worker| worker.name.as_str())
        .collect::<Vec<_>>();
    expected.sort_unstable();
    if names != expected {
        return Err(VoomError::ExternalSystemUnavailable(
            "activation worker names do not match the declarations".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
