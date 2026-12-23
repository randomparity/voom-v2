use std::future::Future;
use std::time::Duration;

use super::coordinator::CoordinatorExit;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use voom_core::VoomError;

/// Wall-clock budgets for the shutdown tail.
///
/// Threaded as values rather than read from constants at the point of use. Three
/// existing tests gate `deactivate` with a [`tokio::sync::Notify`] that is never
/// notified, so a real 10 s timer read in place would turn each of them into a
/// wall-clock race.
///
/// See `docs/adr/0088-bounded-node-agent-shutdown.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownBudgets {
    /// One control-plane wait in the shutdown tail.
    pub call: Duration,
    /// Collecting a killed child's exit status, after `SIGKILL`.
    pub reap_after_kill: Duration,
    /// Slack the tail backstop adds over the sum of the inner bounds.
    pub backstop_margin: Duration,
}

impl ShutdownBudgets {
    /// Production values.
    ///
    /// 10 s sits under the lifecycle suite's 30 s hang guard, so that guard stops
    /// being the first thing to fire, and under one `REQUEST_TIMEOUT`, so a
    /// shutdown blocked on a wedged control plane abandons rather than spending
    /// another attempt. The 5 s margin covers the tail costs that fall outside
    /// every inner bound — `wait_or_force`'s post-expiry lease drain, the
    /// `JoinSet` spawn before each child's grace starts, and stopping the node
    /// heartbeat — so that every inner bound expires before the backstop does.
    pub const DEFAULT: Self = Self {
        call: Duration::from_secs(10),
        reap_after_kill: Duration::from_secs(1),
        backstop_margin: Duration::from_secs(5),
    };

    /// Upper bound on the whole shutdown tail.
    ///
    /// This is the number `docs/runbooks/operator-node-agent.md` publishes, and
    /// the bound the tail backstop enforces.
    #[must_use]
    pub fn tail(&self, grace: Duration) -> Duration {
        self.call
            .saturating_mul(2)
            .saturating_add(grace)
            .saturating_add(self.reap_after_kill)
            .saturating_add(self.backstop_margin)
    }
}

/// Reap finished lease tasks. A cancelled task still releases its permit on drop, so a
/// join error needs no handling beyond being collected here.
pub(super) fn drain_finished_leases(leases: &mut JoinSet<()>) {
    while leases.try_join_next().is_some() {}
}

pub(super) async fn wait_for_leases(leases: &mut JoinSet<()>) {
    while leases.join_next().await.is_some() {}
}

pub(super) async fn cancel_and_wait(
    cancellation: &watch::Sender<LeaseCancellation>,
    reason: LeaseCancellation,
    leases: &mut JoinSet<()>,
    shutdown: &mut watch::Receiver<ShutdownKind>,
) -> Option<(ShutdownKind, Option<ShutdownForce>)> {
    let _ = cancellation.send(reason);
    // Deliberately unarmed: this is the one wait that runs in steady state.
    wait_or_force(leases, shutdown, true, None).await
}

/// Settle a crashed child's leases, returning the settlement once a shutdown is seen.
///
/// Takes `budget` as a `Duration`, not an `Instant`, and stamps the deadline **after**
/// the first wait. That first wait is `cancel_and_wait`, which is deliberately
/// unbounded and can run for the client's whole retry budget; a deadline computed by
/// the caller would reach the second wait already spent, so that wait's budget would be
/// zero rather than `budget`.
pub(super) async fn settle_leases_after_child_crash(
    cancellation: &watch::Sender<LeaseCancellation>,
    leases: &mut JoinSet<()>,
    shutdown: &mut watch::Receiver<ShutdownKind>,
    budget: Duration,
) -> Option<LeaseSettlement> {
    let observed = cancel_and_wait(cancellation, LeaseCancellation::Crash, leases, shutdown).await;
    let (observed, observed_force) = observed?;
    // Reached only with a shutdown already in flight, so this second wait is a
    // shutdown-tail wait and takes the budget.
    let deadline = Some(Instant::now() + budget);
    // Finish settling with the force escape, but do not re-send a cancellation: these
    // leases died with the child, and overwriting `Crash` would record a crashed worker's
    // ticket as user-cancelled.
    let final_observed = wait_or_force(leases, shutdown, false, deadline).await;
    Some(child_crash_lease_settlement(
        observed,
        observed_force,
        final_observed,
    ))
}

pub(super) fn child_crash_lease_settlement(
    observed: ShutdownKind,
    observed_force: Option<ShutdownForce>,
    final_observed: Option<(ShutdownKind, Option<ShutdownForce>)>,
) -> LeaseSettlement {
    if observed == ShutdownKind::Forced {
        return LeaseSettlement::Forced(observed_force.unwrap_or(ShutdownForce::Signal));
    }
    match final_observed {
        Some((ShutdownKind::Forced, cause)) => {
            LeaseSettlement::Forced(cause.unwrap_or(ShutdownForce::Signal))
        }
        _ => LeaseSettlement::Completed,
    }
}

/// Wait for every lease task to settle, abandoning settlement when a forced shutdown
/// arrives. Settlement calls the control plane, which retries an unreachable peer, so
/// every wait needs this escape.
///
/// Returns the shutdown observed while waiting, if any. Waiting here consumes the watch
/// notification, so the caller — not a later `changed()` — owns acting on it.
///
/// `report_any` separates the two callers. Shutdown settlement already knows its kind and
/// only escalates on `Forced`, so it ignores anything else and keeps waiting. Crash
/// settlement has observed no shutdown at all, so it must report the first one and let the
/// caller run the real settlement rather than restarting the child.
///
/// `deadline` bounds the wait. Only the two callers that run inside a shutdown supply
/// one; `cancel_and_wait`'s steady-state call passes `None`, because arming it would
/// terminate a healthy running agent after one slow worker-crash settlement. Expiry
/// does locally what observing [`ShutdownKind::Forced`] does, and deliberately does
/// **not** publish on the watch: a coordinator that is not overrunning is not forced.
///
/// The second tuple element is itself optional: with `report_any` a kind is reported
/// without anything having been forced, and there is no cause to name for that.
pub(super) async fn wait_or_force(
    leases: &mut JoinSet<()>,
    shutdown: &mut watch::Receiver<ShutdownKind>,
    report_any: bool,
    deadline: Option<Instant>,
) -> Option<(ShutdownKind, Option<ShutdownForce>)> {
    let observed = {
        let settlement = wait_for_leases(leases);
        tokio::pin!(settlement);
        loop {
            tokio::select! {
                () = &mut settlement => break None,
                () = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        // No deadline: never ready, so this arm never fires.
                        None => std::future::pending().await,
                    }
                } => break Some((ShutdownKind::Forced, Some(ShutdownForce::Deadline))),
                changed = shutdown.changed() => {
                    // A closed channel means the runtime is gone: treat it as forced rather
                    // than looping, since `changed()` then returns Err on every poll.
                    let Ok(()) = changed else {
                        break Some((ShutdownKind::Forced, Some(ShutdownForce::Signal)));
                    };
                    let kind = *shutdown.borrow();
                    if kind == ShutdownKind::Forced {
                        break Some((kind, Some(ShutdownForce::Signal)));
                    }
                    if report_any && kind != ShutdownKind::Running {
                        break Some((kind, None));
                    }
                }
            }
        }
    };
    if matches!(observed, Some((ShutdownKind::Forced, _))) {
        leases.abort_all();
        wait_for_leases(leases).await;
    }
    observed
}

/// Settle this coordinator's leases for a shutdown, within `deadline`.
///
/// This is the only hop that carries a [`ShutdownForce::Deadline`] out of a
/// coordinator. Collapsing either arm below to `Signal` would compile, pass, and make
/// the whole bound a no-op: [`ShutdownProgress::forced`] could then never hold
/// `Deadline`, and `finish_shutdown_lifecycle` would skip the deactivation the bound
/// exists to protect.
pub(super) async fn settle_leases_for_shutdown(
    cancellation: &watch::Sender<LeaseCancellation>,
    leases: &mut JoinSet<()>,
    shutdown: &mut watch::Receiver<ShutdownKind>,
    kind: ShutdownKind,
    deadline: Option<Instant>,
) -> LeaseSettlement {
    let reason = if kind == ShutdownKind::User {
        LeaseCancellation::User
    } else {
        LeaseCancellation::Fenced
    };
    let _ = cancellation.send(reason);
    if kind == ShutdownKind::Forced {
        leases.abort_all();
        wait_for_leases(leases).await;
        // A published Forced kind only ever comes from wait_for_coordinators' signal arm.
        return LeaseSettlement::Forced(ShutdownForce::Signal);
    }
    // Settlement calls the control plane on every path, not just the user-requested one, so
    // a fenced or restart-exhausted shutdown needs the same force escape. Without it a lease
    // stuck retrying an unreachable control plane hangs the coordinator with no way out.
    match wait_or_force(leases, shutdown, false, deadline).await {
        Some((ShutdownKind::Forced, cause)) => {
            LeaseSettlement::Forced(cause.unwrap_or(ShutdownForce::Signal))
        }
        _ => LeaseSettlement::Completed,
    }
}

/// Wait for coordinators to finish, letting a termination signal force settlement.
///
/// Forcing is available on every exit, not just the user-requested one. A fenced or
/// restart-exhausted exit settles against the same control plane, so gating the escape on a
/// graceful exit left an unreachable control plane hanging the process with no recovery.
pub(super) async fn wait_for_coordinators(
    coordinators: &mut JoinSet<CoordinatorExit>,
    shutdown: &watch::Sender<ShutdownKind>,
    signals: &mut mpsc::UnboundedReceiver<()>,
    mut signal_phase: ShutdownSignalPhase,
) -> Result<ShutdownProgress, VoomError> {
    let mut forced: Option<ShutdownForce> = None;
    let mut signals_open = true;
    while !coordinators.is_empty() {
        tokio::select! {
            joined = coordinators.join_next() => {
                match joined {
                    Some(Ok(CoordinatorExit::Shutdown(LeaseSettlement::Forced(cause)))) => {
                        forced.get_or_insert(cause);
                    }
                    Some(Ok(
                        CoordinatorExit::Shutdown(LeaseSettlement::Completed)
                        | CoordinatorExit::RestartExhausted
                        | CoordinatorExit::Fatal(_),
                    ))
                    | None => {}
                    Some(Err(error)) => {
                        return Err(VoomError::Internal(format!(
                            "join node-agent worker coordinator: {error}"
                        )));
                    }
                }
            }
            signal = signals.recv(), if signals_open && forced.is_none() => {
                let Some(()) = signal else {
                    signals_open = false;
                    continue;
                };
                if signal_phase.signal_forces() {
                    forced = Some(ShutdownForce::Signal);
                    let _ = shutdown.send(ShutdownKind::Forced);
                }
            }
        }
    }
    Ok(ShutdownProgress {
        signal_phase,
        forced,
    })
}

pub(super) fn shutdown_kind_for_exit(exit: &RuntimeExit) -> ShutdownKind {
    match exit {
        RuntimeExit::Graceful => ShutdownKind::User,
        RuntimeExit::Fatal(_) => ShutdownKind::Fenced,
        RuntimeExit::RestartExhausted => ShutdownKind::RestartExhausted,
    }
}

pub(super) fn signal_phase_for_exit(exit: &RuntimeExit) -> ShutdownSignalPhase {
    match exit {
        RuntimeExit::Graceful => ShutdownSignalPhase::ForceEnabled,
        RuntimeExit::Fatal(_) | RuntimeExit::RestartExhausted => ShutdownSignalPhase::AwaitingFirst,
    }
}

pub(super) fn coordinator_exit(
    joined: Option<Result<CoordinatorExit, tokio::task::JoinError>>,
) -> RuntimeExit {
    match joined {
        Some(Ok(CoordinatorExit::RestartExhausted)) => RuntimeExit::RestartExhausted,
        Some(Ok(CoordinatorExit::Fatal(fatal))) => RuntimeExit::Fatal(fatal),
        Some(Ok(CoordinatorExit::Shutdown(_))) | None => RuntimeExit::Fatal(
            RuntimeFatal::Internal("worker coordinator stopped before shutdown".to_owned()),
        ),
        Some(Err(error)) => RuntimeExit::Fatal(RuntimeFatal::Internal(format!(
            "worker coordinator task failed: {error}"
        ))),
    }
}

#[derive(Debug)]
pub(super) enum RuntimeExit {
    Graceful,
    Fatal(RuntimeFatal),
    RestartExhausted,
}

impl RuntimeExit {
    pub(super) fn into_error(self) -> VoomError {
        match self {
            Self::Fatal(RuntimeFatal::ControlPlane(error)) => error,
            Self::Fatal(RuntimeFatal::Internal(message)) => VoomError::Internal(message),
            Self::Graceful | Self::RestartExhausted => {
                VoomError::Internal("invalid runtime exit conversion".to_owned())
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum RuntimeFatal {
    ControlPlane(VoomError),
    Internal(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShutdownSignalPhase {
    AwaitingFirst,
    ForceEnabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseSettlement {
    Completed,
    Forced(ShutdownForce),
}

/// What abandoned a shutdown wait.
///
/// Reporting a deadline expiry as "interrupted by a termination signal" would send
/// an operator looking for a signal nobody sent, so the two travel separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownForce {
    Signal,
    Deadline,
}

impl ShutdownSignalPhase {
    pub(super) fn signal_forces(&mut self) -> bool {
        match self {
            Self::AwaitingFirst => {
                *self = Self::ForceEnabled;
                false
            }
            Self::ForceEnabled => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ShutdownProgress {
    pub(super) signal_phase: ShutdownSignalPhase,
    pub(super) forced: Option<ShutdownForce>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownKind {
    Running,
    User,
    Forced,
    Fenced,
    RestartExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeaseCancellation {
    Running,
    Crash,
    User,
    Fenced,
}

/// Wait for `work` until `deadline`, or until a termination signal that forces the exit.
pub(super) async fn until_second_signal<F>(
    work: F,
    signals: &mut mpsc::UnboundedReceiver<()>,
    signal_phase: &mut ShutdownSignalPhase,
    deadline: Instant,
) -> Result<(), VoomError>
where
    F: Future<Output = Result<(), VoomError>>,
{
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            () = tokio::time::sleep_until(deadline) => {
                return Err(shutdown_deadline_error());
            }
            signal = signals.recv() => {
                let Some(()) = signal else {
                    return Err(forced_shutdown_error());
                };
                if signal_phase.signal_forces() {
                    return Err(forced_shutdown_error());
                }
            }
        }
    }
}

/// Run the shutdown tail, giving up after `bound`.
///
/// The inner budgets bound the waits this design enumerated; this bounds the ones it
/// did not. Dropping `tail` drops the coordinator [`JoinSet`], aborting its tasks — a
/// child mid-reap is still `SIGKILL`ed, by `.kill_on_drop(true)` in `launch`, not by
/// `RunningChild`'s `Drop`, which early-returns once `shutdown` has moved the handle
/// out. Sized above the sum of the inner bounds, so each of those expires first and an
/// ordinary overrun is still attributed to the wait that caused it.
pub(super) async fn run_shutdown_tail_within<F>(bound: Duration, tail: F) -> Result<(), VoomError>
where
    F: Future<Output = Result<(), VoomError>>,
{
    match tokio::time::timeout(bound, tail).await {
        Ok(result) => result,
        Err(_) => Err(shutdown_backstop_error(bound)),
    }
}

/// The whole shutdown tail overran its published bound.
///
/// Deliberately distinct from [`shutdown_deadline_error`]: that one is an ordinary,
/// documented abandon at a named budget. This one has exactly two causes, and neither
/// is inferable from the other, so the message names both. One is enumerated and by
/// design — a commit drive past its `applying` receipt, which nothing races and nothing
/// bounds; the operator's action there is `voom artifact recover-commit`, and this error
/// is the only channel that will tell them, since the crate logs nothing. The other is a
/// wait nobody bounded, which is a defect.
pub(super) fn shutdown_backstop_error(bound: Duration) -> VoomError {
    VoomError::ExternalSystemUnavailable(format!(
        "node-agent shutdown exceeded its {bound:?} tail bound; a commit drive past its \
         applying receipt, or a wait outside the shutdown budgets, did not complete — \
         check for artifacts needing `voom artifact recover-commit`, and please report \
         this if no commit was in flight"
    ))
}

/// A shutdown-tail control-plane wait was abandoned at its own budget.
///
/// Distinct from [`forced_shutdown_error`] because no signal arrived: an operator
/// told to look for one would be looking for something nobody sent.
pub(super) fn shutdown_deadline_error() -> VoomError {
    VoomError::ExternalSystemUnavailable(
        "node-agent shutdown abandoned a control-plane call at its shutdown budget; \
         the control plane did not answer"
            .to_owned(),
    )
}

pub(super) fn forced_shutdown_error() -> VoomError {
    VoomError::ExternalSystemUnavailable(
        "node-agent shutdown interrupted by a termination signal".to_owned(),
    )
}

pub(super) async fn forward_shutdowns<F, S>(first: F, second: S, signals: mpsc::UnboundedSender<()>)
where
    F: Future<Output = ()>,
    S: Future<Output = ()>,
{
    first.await;
    if signals.send(()).is_err() {
        return;
    }
    second.await;
    let _ = signals.send(());
}

#[cfg(unix)]
pub(super) async fn forward_os_shutdowns(signals: mpsc::UnboundedSender<()>) {
    let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    let Ok(mut terminate) = terminate else {
        forward_ctrl_c(signals).await;
        return;
    };
    loop {
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if result.is_err() || signals.send(()).is_err() {
                    return;
                }
            }
            signal = terminate.recv() => {
                if signal.is_none() || signals.send(()).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(not(unix))]
pub(super) async fn forward_os_shutdowns(signals: mpsc::UnboundedSender<()>) {
    forward_ctrl_c(signals).await;
}

pub(super) async fn forward_ctrl_c(signals: mpsc::UnboundedSender<()>) {
    loop {
        if tokio::signal::ctrl_c().await.is_err() || signals.send(()).is_err() {
            return;
        }
    }
}

#[cfg(test)]
#[path = "shutdown_test.rs"]
mod tests;
