use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{
    CRASH_LIMIT, CRASH_WINDOW, CoordinatorEvent, CoordinatorExit, CrashBudget,
    acquisition_poll_event, restart_child, wait_for_acquisition_poll,
};
use crate::child::{ChildErrorKind, ChildSpec};
use crate::runtime::fakes_test_support::{AcquireMode, FakeControlPlane, FakeWorker, WorkerMode};
use crate::runtime::fixtures_test_support::{
    assert_future_pending, context, credentials, held_lease, wait_for_count, worker,
};
use crate::runtime::lease::{acquire_one, run_lease};
use crate::runtime::schedule::{acquisition_poll_delay, derive_schedule_rng};
use crate::runtime::shutdown::{
    LeaseCancellation, LeaseSettlement, RuntimeExit, RuntimeFatal, ShutdownKind, coordinator_exit,
    shutdown_kind_for_exit,
};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
#[cfg(unix)]
use tempfile::TempDir;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

#[test]
fn acquisition_poll_schedule_is_centered_across_full_duration_range() {
    let bases = [
        Duration::from_secs(20),
        Duration::from_secs(u64::MAX / 1_000_000_000 + 1),
    ];
    for base in bases {
        let mut rng = StdRng::seed_from_u64(459);
        let samples = (0..128)
            .map(|_| acquisition_poll_delay(base, &mut rng))
            .collect::<Vec<_>>();
        let lower = base / 2;
        let upper = base.saturating_add(lower);
        assert!(samples.iter().all(|delay| *delay >= lower));
        assert!(samples.iter().all(|delay| *delay <= upper));
        assert!(samples.iter().any(|delay| *delay < base));
        assert!(samples.iter().any(|delay| *delay > base));
    }
}

#[test]
fn acquisition_poll_task_streams_consume_distinct_parent_output() {
    let mut master = StdRng::seed_from_u64(459);
    let mut first = derive_schedule_rng(&mut master);
    let mut second = derive_schedule_rng(&mut master);

    let first = (0..128).map(|_| first.next_u64()).collect::<Vec<_>>();
    let second = (0..128).map(|_| second.next_u64()).collect::<Vec<_>>();

    assert_ne!(first, second);
}

#[tokio::test(start_paused = true)]
async fn acquisition_poll_resamples_each_production_wait() {
    let interval = Duration::from_secs(20);
    let mut expected_rng = StdRng::seed_from_u64(459);
    let first_delay = acquisition_poll_delay(interval, &mut expected_rng);
    let second_delay = acquisition_poll_delay(interval, &mut expected_rng);
    assert_ne!(first_delay, second_delay);

    let mut actual_rng = StdRng::seed_from_u64(459);
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    for expected in [first_delay, second_delay] {
        let started = tokio::time::Instant::now();
        let event = acquisition_poll_event(
            interval,
            &mut actual_rng,
            &mut shutdown_rx,
            std::future::pending::<Result<(), crate::child::ChildError>>(),
        );
        tokio::pin!(event);
        assert_future_pending(event.as_mut());
        let before_deadline = expected
            .checked_sub(Duration::from_nanos(1))
            .unwrap_or(Duration::ZERO);
        tokio::time::advance(before_deadline).await;
        assert_future_pending(event.as_mut());
        tokio::time::advance(Duration::from_nanos(1)).await;
        assert!(matches!(event.await, CoordinatorEvent::PollElapsed));
        assert!(started.elapsed() >= expected);
        assert!(started.elapsed() <= expected + Duration::from_millis(2));
    }
}

#[tokio::test(start_paused = true)]
async fn acquisition_poll_child_exit_interrupts_the_upper_bound() {
    let interval = Duration::from_secs(20);
    let upper = interval + interval / 2;
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(ShutdownKind::Running);
    let waiting = wait_for_acquisition_poll(upper, &mut shutdown_rx, std::future::ready(Ok(())));

    assert!(matches!(waiting.await, CoordinatorEvent::ChildExit(Ok(()))));
}

#[tokio::test(start_paused = true)]
async fn incarnation_conflict_fences_inflight_child_without_terminal_mutation() {
    let control = Arc::new(FakeControlPlane::default());
    *control.acquire_mode.lock().await = AcquireMode::Conflict;
    let exit = match acquire_one(&context(control.clone()), Arc::new(Semaphore::new(1))).await {
        Err(fatal) => RuntimeExit::Fatal(fatal),
        Ok(_) => RuntimeExit::Graceful,
    };
    assert_eq!(shutdown_kind_for_exit(&exit), ShutdownKind::Fenced);

    let worker = Arc::new(FakeWorker::new(WorkerMode::Silent));
    let permits = Arc::new(Semaphore::new(1));
    let (_cancel_tx, cancel_rx) = watch::channel(LeaseCancellation::Running);
    let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownKind::Running);
    let task = tokio::spawn(run_lease(
        held_lease(Arc::clone(&permits)).await,
        worker.clone(),
        credentials(),
        context(control.clone()),
        cancel_rx,
        shutdown_rx,
        StdRng::seed_from_u64(459),
    ));
    wait_for_count(&worker.dispatched, &worker.dispatches, 1).await;
    shutdown_tx.send(ShutdownKind::Fenced).unwrap();
    task.await.unwrap();
    assert!(control.failures.lock().await.is_empty());
    assert!(permits.try_acquire_owned().is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn restart_child_reports_exhausted_startup_budget() {
    let temp = TempDir::new().unwrap();
    let script = temp.path().join("failing-worker.sh");
    let starts = temp.path().join("starts");
    std::fs::write(&script, "printf '%s\\n' \"$$\" >> \"$1\"\nexit 1\n").unwrap();
    let mut failing_worker = worker();
    failing_worker.program = PathBuf::from("/bin/sh");
    failing_worker.args = vec![script.display().to_string(), starts.display().to_string()];
    let spec = ChildSpec::from_worker(&failing_worker, credentials(), 1);

    let error = restart_child(&context(Arc::new(FakeControlPlane::default())), spec)
        .await
        .unwrap_err();

    assert_eq!(error, ChildErrorKind::RestartExhausted);
    assert_eq!(std::fs::read_to_string(starts).unwrap().lines().count(), 3);
}

#[tokio::test]
async fn coordinator_exit_maps_coordinator_results() {
    let mut coordinators = JoinSet::new();
    coordinators.spawn(async { CoordinatorExit::RestartExhausted });
    let restart = coordinator_exit(coordinators.join_next().await);
    assert_eq!(
        shutdown_kind_for_exit(&restart),
        ShutdownKind::RestartExhausted
    );

    coordinators
        .spawn(async { CoordinatorExit::Fatal(RuntimeFatal::Internal("fatal".to_owned())) });
    let fatal = coordinator_exit(coordinators.join_next().await);
    assert_eq!(fatal.into_error().to_string(), "internal error: fatal");

    coordinators.spawn(async { CoordinatorExit::Shutdown(LeaseSettlement::Completed) });
    let stopped = coordinator_exit(coordinators.join_next().await);
    assert_eq!(
        stopped.into_error().to_string(),
        "internal error: worker coordinator stopped before shutdown"
    );

    let absent = coordinator_exit(None);
    assert_eq!(
        absent.into_error().to_string(),
        "internal error: worker coordinator stopped before shutdown"
    );
}

#[tokio::test]
async fn coordinator_exit_maps_join_failure() {
    let mut coordinators = JoinSet::new();
    coordinators.spawn(std::future::pending());
    coordinators.abort_all();

    let failed = coordinator_exit(coordinators.join_next().await);

    assert!(
        failed
            .into_error()
            .to_string()
            .starts_with("internal error: worker coordinator task failed:")
    );
}

#[tokio::test(start_paused = true)]
async fn crash_after_a_clean_start_exhausts_the_budget_instead_of_respawning_forever() {
    let mut budget = CrashBudget::new();

    // A child that starts cleanly and then dies still spends the budget: ChildSupervisor
    // resets its own counter on every successful launch, so it can never bound this.
    for _ in 0..CRASH_LIMIT {
        assert!(!budget.record_and_exhausted());
    }
    assert!(budget.record_and_exhausted());
}

#[tokio::test(start_paused = true)]
async fn crash_budget_recovers_after_a_quiet_window() {
    let mut budget = CrashBudget::new();
    for _ in 0..CRASH_LIMIT {
        assert!(!budget.record_and_exhausted());
    }

    tokio::time::advance(CRASH_WINDOW + Duration::from_secs(1)).await;

    assert!(
        !budget.record_and_exhausted(),
        "an isolated later crash must not inherit a stale window"
    );
}
