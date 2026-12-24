use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use super::{
    LeaseCancellation, LeaseSettlement, RuntimeExit, RuntimeFatal, ShutdownBudgets, ShutdownForce,
    ShutdownKind, ShutdownSignalPhase, cancel_and_wait, forward_shutdowns,
    run_shutdown_tail_within, settle_leases_after_child_crash, settle_leases_for_shutdown,
    signal_phase_for_exit, wait_for_coordinators, wait_or_force,
};
use crate::child::{ChildSpec, ChildSupervisor};
use crate::runtime::coordinator::{
    CoordinatorEvent, CoordinatorExit, CrashBudget, restart_after_child_exit, until_shutdown,
    wait_for_acquisition_poll,
};
use crate::runtime::fakes_test_support::{
    FakeControlPlane, FakeWorker, HeartbeatAction, WorkerMode,
};
#[cfg(unix)]
use crate::runtime::fixtures_test_support::ProcessWorkerFixture;
use crate::runtime::fixtures_test_support::{
    CancellationBeforeDropTrace, advance_seconds, assert_future_pending, context, credentials,
    held_lease, leases_settling_after, never_settling_leases, wait_for_count,
};
use crate::runtime::heartbeat::lease_heartbeat_loop;
use crate::runtime::lease::run_lease;
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use voom_core::{FailureClass, LeaseId};

#[test]
fn shutdown_signal_phase_matches_original_exit() {
    assert_eq!(
        signal_phase_for_exit(&RuntimeExit::Graceful),
        ShutdownSignalPhase::ForceEnabled
    );
    assert_eq!(
        signal_phase_for_exit(&RuntimeExit::Fatal(RuntimeFatal::Internal(
            "fatal".to_owned()
        ))),
        ShutdownSignalPhase::AwaitingFirst
    );
    assert_eq!(
        signal_phase_for_exit(&RuntimeExit::RestartExhausted),
        ShutdownSignalPhase::AwaitingFirst
    );
}

#[tokio::test]
async fn fatal_reaping_requires_a_genuine_second_signal() {
    let (release_tx, release_rx) = oneshot::channel();
    let mut coordinators = JoinSet::new();
    coordinators.spawn(async move {
        let _ = release_rx.await;
        CoordinatorExit::Shutdown(LeaseSettlement::Completed)
    });
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Fenced);
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    signal_tx.send(()).unwrap();

    let reaping = wait_for_coordinators(
        &mut coordinators,
        &shutdown_tx,
        &mut signal_rx,
        ShutdownSignalPhase::AwaitingFirst,
    );
    tokio::pin!(reaping);

    assert!(
        tokio::time::timeout(Duration::from_millis(50), async {
            tokio::select! {
                result = &mut reaping => {
                    assert!(result.is_err(), "blocked coordinator reaped early: {result:?}");
                    Ok(())
                }
                changed = shutdown_rx.changed() => changed,
            }
        })
        .await
        .is_err(),
        "a buffered first signal must not force fatal settlement"
    );
    assert_eq!(*shutdown_rx.borrow(), ShutdownKind::Fenced);

    signal_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut reaping => {
                assert!(result.is_err(), "blocked coordinator reaped early: {result:?}");
                Ok(())
            }
            changed = shutdown_rx.changed() => changed,
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(*shutdown_rx.borrow(), ShutdownKind::Forced);
    release_tx.send(()).unwrap();

    let progress = reaping.await.unwrap();
    assert_eq!(progress.signal_phase, ShutdownSignalPhase::ForceEnabled);
    assert_eq!(progress.forced, Some(ShutdownForce::Signal));
}

#[tokio::test]
async fn graceful_reaping_forces_on_its_next_signal() {
    let (release_tx, release_rx) = oneshot::channel();
    let mut coordinators = JoinSet::new();
    coordinators.spawn(async move {
        let _ = release_rx.await;
        CoordinatorExit::Shutdown(LeaseSettlement::Completed)
    });
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::User);
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();

    let reaping = tokio::spawn(async move {
        wait_for_coordinators(
            &mut coordinators,
            &shutdown_tx,
            &mut signal_rx,
            ShutdownSignalPhase::ForceEnabled,
        )
        .await
    });
    signal_tx.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(5), shutdown_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*shutdown_rx.borrow(), ShutdownKind::Forced);
    release_tx.send(()).unwrap();

    let progress = reaping.await.unwrap().unwrap();
    assert_eq!(progress.signal_phase, ShutdownSignalPhase::ForceEnabled);
    assert_eq!(progress.forced, Some(ShutdownForce::Signal));
}

#[tokio::test(start_paused = true)]
async fn acquisition_poll_shutdown_interrupts_the_upper_bound() {
    let interval = Duration::from_secs(20);
    let upper = interval + interval / 2;
    let started = tokio::time::Instant::now();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let waiting = wait_for_acquisition_poll(
        upper,
        &mut shutdown_rx,
        std::future::pending::<Result<(), crate::child::ChildError>>(),
    );
    tokio::pin!(waiting);
    assert_future_pending(waiting.as_mut());

    shutdown_tx.send(ShutdownKind::User).unwrap();

    assert!(matches!(
        waiting.await,
        CoordinatorEvent::Shutdown(ShutdownKind::User)
    ));
    assert!(started.elapsed() < upper);
}

#[tokio::test(start_paused = true)]
async fn silent_dispatch_keeps_lease_heartbeat_until_progress_timeout_is_settled() {
    let control = Arc::new(FakeControlPlane::default());
    let worker = Arc::new(FakeWorker::new(WorkerMode::Silent));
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

    tokio::time::advance(Duration::from_secs(6)).await;
    task.await.unwrap();

    assert!(control.lease_heartbeats.load(Ordering::SeqCst) >= 4);
    let failures = control.failures.lock().await;
    assert_eq!(failures.as_slice(), &[FailureClass::ProgressTimeout]);
    assert!(permits.try_acquire_owned().is_ok());
}

#[tokio::test]
async fn synthetic_shutdown_sequence_delivers_first_and_second_signals_in_order() {
    let (first_tx, first_rx) = oneshot::channel();
    let (second_tx, second_rx) = oneshot::channel();
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    let forwarder = tokio::spawn(forward_shutdowns(
        async move {
            let _ = first_rx.await;
        },
        async move {
            let _ = second_rx.await;
        },
        signal_tx,
    ));

    assert!(signal_rx.try_recv().is_err());
    first_tx.send(()).unwrap();
    signal_rx.recv().await.unwrap();
    assert!(signal_rx.try_recv().is_err());
    second_tx.send(()).unwrap();
    signal_rx.recv().await.unwrap();
    forwarder.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn second_signal_interrupts_blocked_settlement_then_reap_completes() {
    let control = Arc::new(FakeControlPlane::default());
    *control.fail_gate.lock().await = Some(Arc::new(Notify::new()));
    let worker = Arc::new(FakeWorker::new(WorkerMode::Error));
    let permits = Arc::new(Semaphore::new(1));
    let (cancel_tx, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let mut leases = JoinSet::new();
    leases.spawn(run_lease(
        held_lease(Arc::clone(&permits)).await,
        worker,
        credentials(),
        context(control.clone()),
        cancel_rx,
        shutdown_rx.clone(),
        StdRng::seed_from_u64(459),
    ));
    shutdown_tx.send(ShutdownKind::User).unwrap();

    let coordinator_control = control.clone();
    let coordinator = tokio::spawn(async move {
        let forced = settle_leases_for_shutdown(
            &cancel_tx,
            &mut leases,
            &mut shutdown_rx,
            ShutdownKind::User,
            None,
        )
        .await;
        coordinator_control
            .events
            .lock()
            .await
            .push("reap".to_owned());
        forced
    });
    wait_for_count(&control.fail_started, &control.fail_started_count, 1).await;
    assert!(Arc::clone(&permits).try_acquire_owned().is_err());

    shutdown_tx.send(ShutdownKind::Forced).unwrap();
    assert_eq!(
        coordinator.await.unwrap(),
        LeaseSettlement::Forced(ShutdownForce::Signal)
    );
    assert_eq!(control.events.lock().await.as_slice(), &["reap"]);
    assert!(permits.try_acquire_owned().is_ok());
}

#[tokio::test]
async fn child_crash_shutdown_preserves_forced_final_wait() {
    let (cancel_tx, _cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let mut leases = JoinSet::new();
    leases.spawn(std::future::pending());

    shutdown_tx.send(ShutdownKind::User).unwrap();
    let settling = settle_leases_after_child_crash(
        &cancel_tx,
        &mut leases,
        &mut shutdown_rx,
        Duration::from_hours(1),
    );
    tokio::pin!(settling);
    tokio::select! {
        biased;
        result = &mut settling => {
            assert!(result.is_none(), "settled before force: {result:?}");
        }
        () = tokio::task::yield_now() => {}
    }

    shutdown_tx.send(ShutdownKind::Forced).unwrap();
    assert_eq!(
        settling.await,
        Some(LeaseSettlement::Forced(ShutdownForce::Signal)),
        "the production crash-settlement handoff must preserve final force"
    );
}

#[tokio::test]
async fn coordinator_reaping_aggregates_forced_settlement() {
    let mut coordinators = JoinSet::new();
    coordinators
        .spawn(async { CoordinatorExit::Shutdown(LeaseSettlement::Forced(ShutdownForce::Signal)) });
    let (shutdown_tx, _shutdown_rx) = watch::channel(ShutdownKind::Fenced);
    let (_signal_tx, mut signal_rx) = mpsc::unbounded_channel();

    let progress = wait_for_coordinators(
        &mut coordinators,
        &shutdown_tx,
        &mut signal_rx,
        ShutdownSignalPhase::AwaitingFirst,
    )
    .await
    .unwrap();

    assert_eq!(progress.signal_phase, ShutdownSignalPhase::AwaitingFirst);
    assert_eq!(progress.forced, Some(ShutdownForce::Signal));
}

#[tokio::test]
async fn coalesced_forced_shutdown_cancels_before_aborting_leases() {
    let trace = Arc::new(StdMutex::new(Vec::new()));
    let (cancel_tx, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let (started_tx, started_rx) = oneshot::channel();
    let mut leases = JoinSet::new();
    leases.spawn({
        let trace = Arc::clone(&trace);
        async move {
            let _guard = CancellationBeforeDropTrace {
                cancellation: cancel_rx,
                trace,
            };
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        }
    });
    started_rx.await.unwrap();

    shutdown_tx.send(ShutdownKind::User).unwrap();
    shutdown_tx.send(ShutdownKind::Forced).unwrap();
    let kind = *shutdown_rx.borrow_and_update();
    let settlement = tokio::time::timeout(
        Duration::from_secs(5),
        settle_leases_for_shutdown(&cancel_tx, &mut leases, &mut shutdown_rx, kind, None),
    )
    .await
    .unwrap();

    assert_eq!(settlement, LeaseSettlement::Forced(ShutdownForce::Signal));
    assert_eq!(
        trace.lock().unwrap().as_slice(),
        &["cancellation-fenced", "task-drop"]
    );
}

#[tokio::test]
async fn settling_a_crash_reports_a_shutdown_it_consumed() {
    let control = Arc::new(FakeControlPlane::default());
    let (cancel_tx, _cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let mut leases = JoinSet::new();
    let _ = control;
    // Hold settlement open so the shutdown branch is the only ready one; an empty JoinSet
    // would make the select a coin flip between the two.
    let blocked = Arc::new(Notify::new());
    leases.spawn({
        let blocked = Arc::clone(&blocked);
        async move { blocked.notified().await }
    });

    // A single (non-forced) shutdown during crash settlement must be reported back. The
    // wait consumes the watch notification, so if this returned None the coordinator would
    // restart the child and then block forever on a `changed()` that has already fired.
    shutdown_tx.send(ShutdownKind::User).unwrap();
    // Bounded: swallowing the shutdown makes this wait forever, and a hanging test would
    // burn the CI timeout instead of reporting the defect.
    let settled = tokio::time::timeout(
        Duration::from_secs(5),
        cancel_and_wait(
            &cancel_tx,
            LeaseCancellation::Crash,
            &mut leases,
            &mut shutdown_rx,
        ),
    )
    .await;

    assert!(
        settled.is_ok(),
        "crash settlement swallowed the shutdown instead of reporting it"
    );
    assert_eq!(settled.unwrap(), Some((ShutdownKind::User, None)));
    leases.abort_all();
}

#[tokio::test(start_paused = true)]
async fn unreachable_control_plane_fences_the_lease_at_the_ttl_deadline() {
    let control = Arc::new(FakeControlPlane::default());
    control
        .heartbeat_actions
        .lock()
        .await
        .push_back(HeartbeatAction::Hang);
    let (fence_tx, mut fence_rx) = mpsc::channel(1);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let loop_context = context(control.clone());
    let running = tokio::spawn(async move {
        lease_heartbeat_loop(
            loop_context,
            LeaseId(1),
            1,
            6,
            stop_rx,
            fence_tx,
            StdRng::seed_from_u64(459),
        )
        .await;
    });

    // lease_ttl is 6s. The first beat fires at 1s and hangs, so the remaining budget is 5s
    // and the fence must land at 6s -- not merely "eventually". try_recv keeps paused time
    // from auto-advancing to a later deadline and passing this by accident.
    advance_seconds(5).await;
    assert!(
        fence_rx.try_recv().is_err(),
        "fenced before the lease ttl elapsed"
    );

    advance_seconds(2).await;
    assert_eq!(
        fence_rx.try_recv(),
        Ok(()),
        "did not fence once the lease ttl elapsed"
    );
    running.await.unwrap();
}

#[test]
fn the_published_tail_bound_is_the_sum_of_every_inner_bound_plus_margin() {
    let budgets = ShutdownBudgets::DEFAULT;
    // docs/runbooks/operator-node-agent.md publishes the tail as
    // `shutdown_grace_seconds + 26`. If this changes, that runbook is wrong.
    assert_eq!(
        budgets.tail(Duration::from_secs(10)),
        Duration::from_secs(36)
    );
    // config.rs caps shutdown_grace_seconds at 18, and the worst case must finish before
    // the supported 45-second supervisor stop timeout. See ADR 0090.
    assert_eq!(
        budgets.tail(Duration::from_secs(18)),
        Duration::from_secs(44)
    );
    assert!(budgets.tail(Duration::from_secs(18)) < Duration::from_secs(45));
}

#[tokio::test(start_paused = true)]
async fn shutdown_deadline_forces_blocked_lease_settlement() {
    let (_cancel_tx, mut leases, _shutdown_tx, mut shutdown_rx) = never_settling_leases();
    let deadline = Instant::now() + Duration::from_secs(10);

    let observed = wait_or_force(&mut leases, &mut shutdown_rx, false, Some(deadline)).await;

    assert_eq!(
        observed,
        Some((ShutdownKind::Forced, Some(ShutdownForce::Deadline))),
        "an overrunning settlement must be abandoned at its own budget, and say so"
    );
}

#[tokio::test(start_paused = true)]
async fn the_crash_settlement_path_is_not_armed() {
    // An unarmed wait must settle whatever the clock does. Arming the steady-state
    // crash path would terminate a healthy running agent after one slow settlement.
    let (_cancel_tx, mut leases, _shutdown_tx, mut shutdown_rx) =
        leases_settling_after(Some(Duration::from_mins(1)));

    let observed = wait_or_force(&mut leases, &mut shutdown_rx, false, None).await;

    assert_eq!(observed, None, "an unarmed wait must settle, not force");
}

#[tokio::test(start_paused = true)]
async fn the_crash_settlement_budget_starts_when_its_own_wait_does() {
    // Regression for a deadline stamped too early. settle_leases_after_child_crash
    // waits twice: the first wait is unbounded and can run long, and only the second
    // takes the budget. A budget stamped before the first wait arrives at the second
    // already spent. Here the first wait runs 20s and the leases settle 20s after
    // that, so a 30s budget measured from the second wait is ample — and a 30s budget
    // measured from the call is already gone.
    let (cancel_tx, mut leases, shutdown_tx, mut shutdown_rx) =
        leases_settling_after(Some(Duration::from_secs(40)));

    // The sender stays in scope: dropping it would close the watch, which
    // `wait_or_force` treats as forced, and the test would pass for the wrong reason.
    let settling = settle_leases_after_child_crash(
        &cancel_tx,
        &mut leases,
        &mut shutdown_rx,
        Duration::from_secs(30),
    );
    tokio::pin!(settling);
    tokio::select! {
        settlement = &mut settling => panic!("settled before any shutdown: {settlement:?}"),
        () = tokio::time::sleep(Duration::from_secs(20)) => {}
    }
    shutdown_tx.send(ShutdownKind::User).unwrap();
    let settlement = settling.await;

    assert_eq!(
        settlement,
        Some(LeaseSettlement::Completed),
        "a 30s budget must still be 30s when the second wait starts, not zero"
    );
}

#[tokio::test(start_paused = true)]
async fn a_deadline_forced_settlement_reports_deadline() {
    // Obtained from the code under test, not hand-constructed. The feature is
    // nullified if settle_leases_for_shutdown collapses every force to Signal, and a
    // hand-built ShutdownProgress cannot see that.
    let (cancel_tx, mut leases, _shutdown_tx, mut shutdown_rx) = never_settling_leases();
    let deadline = Instant::now() + Duration::from_secs(10);

    let settlement = settle_leases_for_shutdown(
        &cancel_tx,
        &mut leases,
        &mut shutdown_rx,
        ShutdownKind::User,
        Some(deadline),
    )
    .await;

    assert_eq!(
        settlement,
        LeaseSettlement::Forced(ShutdownForce::Deadline),
        "a settlement abandoned at its budget must not report itself as a signal force"
    );
}

#[tokio::test]
async fn until_shutdown_returns_the_work_when_no_shutdown_arrives() {
    let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let value = until_shutdown(&shutdown_rx, std::future::ready(7)).await;
    assert_eq!(value, Some(7), "steady state must not disturb the work");
}

#[tokio::test]
async fn until_shutdown_abandons_the_work_once_a_shutdown_is_in_flight() {
    let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownKind::Running);
    shutdown_tx.send(ShutdownKind::User).unwrap();
    let value = until_shutdown(&shutdown_rx, std::future::pending::<u8>()).await;
    assert_eq!(
        value, None,
        "a blocked call must be released by the shutdown"
    );
}

#[tokio::test]
async fn until_shutdown_leaves_the_original_receivers_notification_unconsumed() {
    // The load-bearing property. The shutdown value is sent exactly once, and
    // cancel_and_wait's wait_or_force is deliberately unbounded with
    // `shutdown.changed()` as its only escape. If until_shutdown marked the value seen
    // on the caller's receiver, that wait would be stranded for the client's whole
    // retry budget. It races a clone instead.
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    shutdown_tx.send(ShutdownKind::User).unwrap();

    assert_eq!(
        until_shutdown(&shutdown_rx, std::future::pending::<u8>()).await,
        None
    );

    // The original receiver must still observe the change.
    let still_observable = tokio::time::timeout(Duration::from_secs(1), shutdown_rx.changed())
        .await
        .unwrap();
    assert!(still_observable.is_ok());
    assert_eq!(*shutdown_rx.borrow(), ShutdownKind::User);
}

#[tokio::test(start_paused = true)]
async fn the_tail_backstop_bounds_a_wait_no_inner_budget_covers() {
    // `pending()` stands in for a wait nobody raced. After the inner bounds land, no
    // reachable wait is like that — which is the design working — so the backstop is
    // tested at the function that implements it rather than through fault injection.
    let error = run_shutdown_tail_within(Duration::from_secs(30), std::future::pending())
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("please report this if no commit was in flight"),
        "the backstop must name itself, not reuse the deadline message: {error}"
    );
    assert!(
        message.contains("voom artifact recover-commit"),
        "the backstop is the only channel that names the commit-slot action: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn wait_for_coordinators_does_not_time_the_reap() {
    // R2's regression. Nothing may put a wall clock over the coordinator join: a
    // coordinator does not return until its child reap has finished, so a deadline here
    // would mark a routine stop forced whenever a worker used its grace — and since
    // main returns Result, that stop would exit FAILURE and leave the unit in `failed`.
    // This is why the settlement budget lives in wait_or_force. See ADR 0088.
    let mut coordinators = JoinSet::new();
    coordinators.spawn(async {
        tokio::time::sleep(Duration::from_mins(5)).await;
        CoordinatorExit::Shutdown(LeaseSettlement::Completed)
    });
    let (shutdown_tx, _shutdown_rx) = watch::channel(ShutdownKind::User);
    let (_signal_tx, mut signals) = mpsc::unbounded_channel();

    let progress = wait_for_coordinators(
        &mut coordinators,
        &shutdown_tx,
        &mut signals,
        ShutdownSignalPhase::ForceEnabled,
    )
    .await
    .unwrap();

    assert_eq!(
        progress.forced, None,
        "a slow reap must not be a forced shutdown"
    );
}

#[tokio::test(start_paused = true)]
async fn a_second_signal_after_a_deadline_force_still_forces() {
    // R4 is the one criterion this change narrows: ratified as unchanged in outcome,
    // explicitly changed in latency. A deadline force is recorded first, so the signal
    // arm's existing guard holds the first force — the operator's signal is consumed
    // later, in deactivate_or_second_signal, rather than here.
    let mut coordinators = JoinSet::new();
    // One coordinator forces on its own budget straight away; a second is still
    // reaping. The signal arrives only after the first has been recorded, which is the
    // ordering this test is about — queueing both up front would race the select arms.
    coordinators.spawn(async {
        CoordinatorExit::Shutdown(LeaseSettlement::Forced(ShutdownForce::Deadline))
    });
    coordinators.spawn(async {
        tokio::time::sleep(Duration::from_secs(10)).await;
        CoordinatorExit::Shutdown(LeaseSettlement::Completed)
    });
    let (shutdown_tx, _shutdown_rx) = watch::channel(ShutdownKind::User);
    let (signal_tx, mut signals) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = signal_tx.send(());
    });

    let progress = wait_for_coordinators(
        &mut coordinators,
        &shutdown_tx,
        &mut signals,
        ShutdownSignalPhase::ForceEnabled,
    )
    .await
    .unwrap();

    assert_eq!(
        progress.forced,
        Some(ShutdownForce::Deadline),
        "first force recorded wins, exactly as before this change"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_crashed_worker_release_does_not_wait_out_the_retry_budget() {
    // The wiring point, not the helper. restart_after_child_exit holds three waits that
    // reach the retrying client or a five-minute accelerator startup; without the
    // until_shutdown wrappings a coordinator parked in one holds the whole shutdown tail
    // open for production_request_budget(). Deleting any wrapping must fail this.
    let fixture = ProcessWorkerFixture::new();
    let control = Arc::new(FakeControlPlane::default());
    // Never notified: the control plane does not answer the readiness update.
    *control.readiness_gate.lock().await = Some(Arc::new(Notify::new()));
    let supervisor = ChildSupervisor::new(Duration::from_millis(50), Duration::from_millis(50));
    // The child binds and registers while the fixture's server is coming up, so these
    // run together the way the runtime starts them.
    let (children, server) = tokio::join!(
        supervisor.start_all(vec![ChildSpec::from_worker(
            &fixture.worker(1),
            credentials(),
            1,
        )]),
        fixture.start_pending_server(),
    );
    let child = children.unwrap().pop().unwrap();

    let (cancel_tx, _cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let mut leases = JoinSet::new();
    let mut crashes = CrashBudget::new();
    let context = context(control.clone());

    let restarting = restart_after_child_exit(
        child,
        &context,
        &cancel_tx,
        &mut leases,
        &mut shutdown_rx,
        &mut crashes,
    );
    tokio::pin!(restarting);
    // The future is lazy, so it has to be polled while waiting for its readiness call
    // to reach the fake.
    tokio::select! {
        exit = &mut restarting => panic!("returned before the readiness call: {exit:?}"),
        result = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_count(&control.readiness_started, &control.readiness_started_count, 1),
        ) => result.unwrap(),
    }
    shutdown_tx.send(ShutdownKind::User).unwrap();

    // Well under production_request_budget() = 153.75s, which is what this would take
    // if the readiness call were not raced against the shutdown.
    let exit = tokio::time::timeout(Duration::from_secs(10), restarting)
        .await
        .unwrap();

    assert!(
        matches!(exit, Err(CoordinatorExit::Shutdown(_))),
        "a shutdown must release the readiness call and settle, not drain the retry budget"
    );
    server.stop().await;
}
