use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use super::{AgentRuntime, TOOL_RUN_EXIT_LIMIT};
#[cfg(unix)]
use crate::runtime::coordinator::CRASH_LIMIT;
use crate::runtime::coordinator::RESTART_DELAY;
use crate::runtime::fakes_test_support::{AcquireMode, FakeControlPlane};
use crate::runtime::fixtures_test_support::{
    FailingRng, advance_seconds, dispatch_with_lease, incarnation, loaded_config,
    loaded_config_with_worker, observed_heartbeat_handle, pending_heartbeat_handle, wait_for_count,
    wait_for_count_bounded, worker,
};
#[cfg(unix)]
use crate::runtime::fixtures_test_support::{
    ProcessWorkerFixture, wait_for_event_count, wait_for_process_starts,
};
use crate::runtime::shutdown::{
    RuntimeExit, RuntimeFatal, ShutdownBudgets, ShutdownForce, ShutdownProgress,
    ShutdownSignalPhase,
};
use crate::tool_runs::ToolRunQueue;
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
#[cfg(unix)]
use voom_core::OperationKind;
use voom_core::{FailureClass, NodeId, NodeIncarnationEndReason, WorkerId};
use voom_worker_protocol::{
    ToolRunEnd, ToolRunReport, VaapiVideoAcceleratorDescriptor, VideoAcceleratorDescriptor,
};

#[tokio::test]
async fn acquisition_poll_entropy_failure_precedes_activation() {
    let control = Arc::new(FakeControlPlane::default());
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (_signal_tx, signal_rx) = mpsc::unbounded_channel();
    let mut source = FailingRng;

    let error = runtime
        .run_with_shutdowns_from_rng(signal_rx, &mut source)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("seed node-agent schedule RNG"));
    assert_eq!(control.activate_started_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn activation_forwards_the_configured_accelerator_descriptor() {
    let control = Arc::new(FakeControlPlane::default());
    let mut configured_worker = worker();
    configured_worker.accelerator = Some(VideoAcceleratorDescriptor::Vaapi(
        VaapiVideoAcceleratorDescriptor {
            pci_address: "0000:f4:00.0".to_owned(),
            device_name: "Radeon Pro".to_owned(),
            driver_version: "Mesa 26.1".to_owned(),
            encoders: vec!["hevc_vaapi".to_owned()],
            decoders: vec!["hevc".to_owned()],
            max_sessions: 2,
            encode_pixel_formats: vec!["nv12".to_owned()],
        },
    ));
    let runtime = AgentRuntime::with_client(
        loaded_config_with_worker(configured_worker),
        control.clone(),
    );

    runtime.activate(incarnation()).await.unwrap();

    let bodies = control.activation_bodies.lock().await;
    assert_eq!(bodies[0]["workers"][0]["accelerator"]["backend"], "vaapi");
    assert_eq!(
        bodies[0]["workers"][0]["accelerator"]["pci_address"],
        "0000:f4:00.0"
    );
}

// At one job the field stays off the wire, so an agent that never raised the
// limit still activates against a control plane that would reject it.
#[tokio::test]
async fn activation_sends_the_job_limit_only_when_it_is_raised() {
    for (limit, sent) in [(1, None), (3, Some(3))] {
        let control = Arc::new(FakeControlPlane::default());
        let mut config = loaded_config();
        config.config.max_parallel_jobs = limit;
        let runtime = AgentRuntime::with_client(config, control.clone());

        runtime.activate(incarnation()).await.unwrap();

        let bodies = control.activation_bodies.lock().await;
        assert_eq!(
            bodies[0]
                .get("max_parallel_jobs")
                .and_then(serde_json::Value::as_u64),
            sent
        );
    }
}

#[tokio::test(start_paused = true)]
async fn node_heartbeat_continues_during_delayed_child_startup() {
    let control = Arc::new(FakeControlPlane::default());
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (fatal_tx, mut fatal_rx) = mpsc::unbounded_channel();
    let heartbeat = runtime
        .start_node_heartbeat(incarnation(), 6, fatal_tx, StdRng::seed_from_u64(459))
        .await
        .unwrap();

    let delayed_startup = tokio::spawn(tokio::time::sleep(Duration::from_secs(20)));
    advance_seconds(7).await;

    assert!(!delayed_startup.is_finished());
    // The initial heartbeat plus two worst-case 3-second jittered intervals must land while
    // child startup remains blocked. Exact resampling timing is covered by the schedule test.
    assert!(control.node_heartbeats.load(Ordering::SeqCst) >= 3);
    assert!(fatal_rx.try_recv().is_err());
    delayed_startup.abort();
    heartbeat.stop();
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_media_startup_queues_stop_until_both_children_are_ready() {
    use voom_worker_protocol::startup::MediaToolProfile;

    let native = ProcessWorkerFixture::new();
    let container = ProcessWorkerFixture::new();
    let mut native_worker = native.worker(1);
    native_worker.dependencies.ffprobe_bin = Some(PathBuf::from("/bin/true"));
    let mut container_worker = container.worker(1);
    container_worker.name = "container-probe".to_owned();
    container_worker.dependencies.ffprobe_bin = Some(PathBuf::from("/bin/true"));
    container_worker.dependencies.ffprobe_profile = MediaToolProfile::Container;
    let mut config = loaded_config_with_worker(native_worker);
    config.config.workers.push(container_worker);
    let control = Arc::new(FakeControlPlane::default());
    let runtime = AgentRuntime::with_client(config, control.clone());
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let mut running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });
    wait_for_process_starts(&native, 1).await;
    wait_for_process_starts(&container, 1).await;
    signal_tx.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut running)
            .await
            .is_err(),
        "initial stop must remain queued while either child is starting"
    );
    assert!(native.process_is_alive() && container.process_is_alive());
    assert_eq!(control.deactivate_started_count.load(Ordering::SeqCst), 0);
    let native_server = native.start_pending_server().await;
    let container_server = container.start_pending_server_with_id(WorkerId(15)).await;
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        control
            .events
            .lock()
            .await
            .iter()
            .filter(|event| event.as_str() == "readiness:ready")
            .count(),
        2
    );
    assert_eq!(control.deactivate_started_count.load(Ordering::SeqCst), 1);
    assert!(native.has_exited() && container.has_exited());
    assert!(!native.process_is_alive() && !container.process_is_alive());
    native_server.stop().await;
    container_server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn child_crash_restarts_only_after_every_held_lease_settles() {
    let fixture = ProcessWorkerFixture::new();
    let control = Arc::new(FakeControlPlane::default());
    let fail_gate = Arc::new(Notify::new());
    *control.fail_gate.lock().await = Some(Arc::clone(&fail_gate));
    *control.acquire_mode.lock().await = AcquireMode::Leases(Arc::new(StdMutex::new(
        [dispatch_with_lease(11), dispatch_with_lease(12)].into(),
    )));
    let runtime = AgentRuntime::with_client(
        loaded_config_with_worker(fixture.worker(2)),
        control.clone(),
    );
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });

    let server = fixture.start_pending_server().await;
    wait_for_count_bounded(&server.dispatched, &server.dispatches, 2).await;
    assert_eq!(
        control.events.lock().await.first().map(String::as_str),
        Some("readiness:ready"),
        "the child accepted work before durable readiness"
    );
    fixture.crash();
    wait_for_count_bounded(&control.fail_started, &control.fail_started_count, 2).await;
    assert_eq!(
        control
            .events
            .lock()
            .await
            .iter()
            .filter(|event| event.as_str() == "readiness:not_ready")
            .count(),
        1,
        "the crashed child remained durably ready"
    );
    assert_eq!(fixture.start_count(), 1);
    assert!(
        tokio::time::timeout(RESTART_DELAY + Duration::from_millis(100), async {
            while fixture.start_count() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_err(),
        "replacement started while lease failures were unacknowledged"
    );
    *control.acquire_mode.lock().await = AcquireMode::Idle;
    fail_gate.notify_one();
    wait_for_event_count(control.as_ref(), "fail-ack", 1).await;
    assert_eq!(fixture.start_count(), 1);
    fail_gate.notify_one();
    wait_for_process_starts(&fixture, 2).await;
    wait_for_event_count(control.as_ref(), "readiness:ready", 2).await;
    assert_eq!(
        control.events.lock().await.as_slice(),
        [
            "readiness:ready",
            "readiness:not_ready",
            "fail-ack",
            "fail-ack",
            "readiness:ready",
        ],
        "restart lifecycle must bracket lease settlement and child startup with durable readiness"
    );

    assert_eq!(
        control.failures.lock().await.as_slice(),
        &[FailureClass::WorkerCrash, FailureClass::WorkerCrash]
    );

    signal_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_goes_on_without_a_scoring_worker_that_ends_too_often() {
    let fixture = ProcessWorkerFixture::new();
    let control = Arc::new(FakeControlPlane::default());
    let mut worker = fixture.worker(1);
    worker.operations = vec![OperationKind::ScoreQuality];
    let runtime = AgentRuntime::with_client(loaded_config_with_worker(worker), control.clone());
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });
    let server = fixture.start_pending_server().await;

    let starts = usize::try_from(CRASH_LIMIT).unwrap() + 1;
    for ended in 1..=starts {
        wait_for_event_count(control.as_ref(), "readiness:ready", ended).await;
        fixture.crash();
        wait_for_event_count(control.as_ref(), "readiness:not_ready", ended).await;
    }
    tokio::time::sleep(RESTART_DELAY * 2).await;

    assert!(!running.is_finished(), "the agent has ended");
    assert_eq!(fixture.start_count(), starts);
    signal_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.stop().await;
}

/// #1261: every lease that a restarted worker got was dropped at once, and only expired.
#[cfg(unix)]
#[tokio::test]
async fn a_restarted_worker_gets_the_work_of_its_new_leases() {
    let fixture = ProcessWorkerFixture::new();
    let control = Arc::new(FakeControlPlane::default());
    let leases = Arc::new(StdMutex::new([dispatch_with_lease(11)].into()));
    *control.acquire_mode.lock().await = AcquireMode::Leases(Arc::clone(&leases));
    let runtime = AgentRuntime::with_client(
        loaded_config_with_worker(fixture.worker(2)),
        control.clone(),
    );
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });
    let server = fixture.start_pending_server().await;
    wait_for_count_bounded(&server.dispatched, &server.dispatches, 1).await;

    fixture.crash();
    wait_for_event_count(control.as_ref(), "readiness:ready", 2).await;
    leases.lock().unwrap().push_back(dispatch_with_lease(12));
    wait_for_count_bounded(&server.dispatched, &server.dispatches, 2).await;
    assert_eq!(
        control.failures.lock().await.as_slice(),
        &[FailureClass::WorkerCrash],
        "only the first lease has ended"
    );

    signal_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn graceful_shutdown_settles_before_child_reap_and_deactivation() {
    let fixture = ProcessWorkerFixture::new();
    let control = Arc::new(FakeControlPlane::default());
    let fail_gate = Arc::new(Notify::new());
    let deactivate_gate = Arc::new(Notify::new());
    *control.fail_gate.lock().await = Some(Arc::clone(&fail_gate));
    *control.deactivate_gate.lock().await = Some(Arc::clone(&deactivate_gate));
    *control.acquire_mode.lock().await =
        AcquireMode::Leases(Arc::new(StdMutex::new([dispatch_with_lease(11)].into())));
    let runtime = AgentRuntime::with_client(
        loaded_config_with_worker(fixture.worker(1)),
        control.clone(),
    );
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });

    let server = fixture.start_pending_server().await;
    wait_for_count_bounded(&server.dispatched, &server.dispatches, 1).await;
    signal_tx.send(()).unwrap();
    wait_for_count_bounded(&control.fail_started, &control.fail_started_count, 1).await;
    assert!(fixture.process_is_alive());
    assert!(!fixture.has_exited());
    assert_eq!(control.deactivate_started_count.load(Ordering::SeqCst), 0);

    fail_gate.notify_one();
    wait_for_count_bounded(
        &control.deactivate_started,
        &control.deactivate_started_count,
        1,
    )
    .await;
    assert!(fixture.has_exited());
    assert!(!fixture.process_is_alive());
    deactivate_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.stop().await;
    assert_eq!(
        control.failures.lock().await.as_slice(),
        &[FailureClass::UserCancellation]
    );
}

#[tokio::test]
async fn second_signal_interrupts_deactivation_only_after_reap() {
    let control = Arc::new(FakeControlPlane::default());
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    control.events.lock().await.push("reap".to_owned());
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    let deactivation = tokio::spawn(async move {
        let mut signal_phase = ShutdownSignalPhase::ForceEnabled;
        runtime
            .deactivate_or_second_signal(
                incarnation(),
                NodeIncarnationEndReason::GracefulShutdown,
                &mut signal_rx,
                &mut signal_phase,
                // Far future: these test the signal, not the budget.
                Instant::now() + Duration::from_hours(1),
                &ToolRunQueue::closed(),
            )
            .await
    });
    wait_for_count(
        &control.deactivate_started,
        &control.deactivate_started_count,
        1,
    )
    .await;

    signal_tx.send(()).unwrap();
    let error = deactivation.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("termination signal"));
    assert_eq!(control.events.lock().await.as_slice(), &["reap"]);
}

#[tokio::test]
async fn restart_exhausted_deactivation_requires_a_genuine_second_signal() {
    let control = Arc::new(FakeControlPlane::default());
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    // Far-future call budget: this test gates deactivate with a Notify that is
    // never notified, so the production 10s budget would be a wall-clock race.
    let runtime = AgentRuntime::with_client_and_budgets(
        loaded_config(),
        control.clone(),
        ShutdownBudgets {
            call: Duration::from_hours(1),
            ..ShutdownBudgets::DEFAULT
        },
    );
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    let no_reports = ToolRunQueue::closed();
    let finishing = runtime.finish_shutdown_lifecycle(
        incarnation(),
        RuntimeExit::RestartExhausted,
        Ok(ShutdownProgress {
            signal_phase: ShutdownSignalPhase::AwaitingFirst,
            forced: None,
        }),
        pending_heartbeat_handle(),
        &mut signal_rx,
        &no_reports,
    );
    tokio::pin!(finishing);
    let early = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut finishing => Some(result),
            () = wait_for_count(
                &control.deactivate_started,
                &control.deactivate_started_count,
                1,
            ) => None,
        }
    })
    .await
    .unwrap();
    assert!(early.is_none(), "finished before deactivation: {early:?}");

    signal_tx.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut finishing)
            .await
            .is_err(),
        "the first signal must leave restart-exhausted deactivation pending"
    );

    signal_tx.send(()).unwrap();
    let error = finishing.await.unwrap_err();
    assert!(error.to_string().contains("termination signal"));
}

#[tokio::test]
async fn child_startup_failure_deactivation_requires_a_genuine_second_signal() {
    let control = Arc::new(FakeControlPlane::default());
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    // Far-future call budget: this test gates deactivate with a Notify that is
    // never notified, so the production 10s budget would be a wall-clock race.
    let runtime = AgentRuntime::with_client_and_budgets(
        loaded_config(),
        control.clone(),
        ShutdownBudgets {
            call: Duration::from_hours(1),
            ..ShutdownBudgets::DEFAULT
        },
    );
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = runtime.run_with_shutdowns(signal_rx);
    tokio::pin!(running);
    let early = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut running => Some(result),
            () = wait_for_count(
                &control.deactivate_started,
                &control.deactivate_started_count,
                1,
            ) => None,
        }
    })
    .await
    .unwrap();
    assert!(early.is_none(), "finished before deactivation: {early:?}");

    signal_tx.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut running)
            .await
            .is_err(),
        "the first signal must not replace the child-startup failure"
    );

    signal_tx.send(()).unwrap();
    let error = running.await.unwrap_err();
    assert!(error.to_string().contains("termination signal"));
}

#[tokio::test]
async fn fatal_exit_stops_heartbeat_before_return_and_skips_deactivation() {
    let control = Arc::new(FakeControlPlane::default());
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let trace = Arc::new(StdMutex::new(vec!["reap"]));
    let heartbeat = observed_heartbeat_handle({
        let trace = Arc::clone(&trace);
        Arc::new(move || trace.lock().unwrap().push("heartbeat-stop"))
    });
    let (_signal_tx, mut signal_rx) = mpsc::unbounded_channel();

    let error = runtime
        .finish_shutdown_lifecycle(
            incarnation(),
            RuntimeExit::Fatal(RuntimeFatal::Internal("fatal".to_owned())),
            Ok(ShutdownProgress {
                signal_phase: ShutdownSignalPhase::ForceEnabled,
                forced: Some(ShutdownForce::Signal),
            }),
            heartbeat,
            &mut signal_rx,
            &ToolRunQueue::closed(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "internal error: fatal");
    assert_eq!(
        trace.lock().unwrap().as_slice(),
        &["reap", "heartbeat-stop"]
    );
    assert_eq!(control.deactivate_started_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn second_signal_interrupts_a_non_graceful_deactivation() {
    let control = Arc::new(FakeControlPlane::default());
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    let deactivation = tokio::spawn(async move {
        let mut signal_phase = ShutdownSignalPhase::ForceEnabled;
        runtime
            .deactivate_or_second_signal(
                incarnation(),
                NodeIncarnationEndReason::ChildRestartExhausted,
                &mut signal_rx,
                &mut signal_phase,
                // Far future: these test the signal, not the budget.
                Instant::now() + Duration::from_hours(1),
                &ToolRunQueue::closed(),
            )
            .await
    });
    wait_for_count(
        &control.deactivate_started,
        &control.deactivate_started_count,
        1,
    )
    .await;

    signal_tx.send(()).unwrap();

    let error = deactivation.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("termination signal"));
}

#[tokio::test(start_paused = true)]
async fn unreachable_control_plane_fails_the_node_at_the_incarnation_ttl() {
    let control = Arc::new(FakeControlPlane::default());
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (fatal_tx, mut fatal_rx) = mpsc::unbounded_channel();
    let heartbeat = runtime
        .start_node_heartbeat(incarnation(), 6, fatal_tx, StdRng::seed_from_u64(459))
        .await
        .unwrap();
    control.node_heartbeat_hangs.store(true, Ordering::SeqCst);

    advance_seconds(10).await;

    let fatal = fatal_rx.try_recv().unwrap();
    assert!(
        format!("{fatal:?}").contains("incarnation ttl"),
        "{fatal:?}"
    );
    heartbeat.stop();
}

#[tokio::test]
async fn shutdown_signal_interrupts_activation_before_children_start() {
    let control = Arc::new(FakeControlPlane::default());
    *control.activate_gate.lock().await = Some(Arc::new(Notify::new()));
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });
    wait_for_count(
        &control.activate_started,
        &control.activate_started_count,
        1,
    )
    .await;

    signal_tx.send(()).unwrap();

    running.await.unwrap().unwrap();
    assert!(control.events.lock().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_deadline_forced_settlement_still_deactivates() {
    let control = Arc::new(FakeControlPlane::default());
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (_signal_tx, mut signal_rx) = mpsc::unbounded_channel();

    let error = runtime
        .finish_shutdown_lifecycle(
            incarnation(),
            RuntimeExit::Graceful,
            Ok(ShutdownProgress {
                signal_phase: ShutdownSignalPhase::ForceEnabled,
                forced: Some(ShutdownForce::Deadline),
            }),
            pending_heartbeat_handle(),
            &mut signal_rx,
            &ToolRunQueue::closed(),
        )
        .await
        .unwrap_err();

    assert!(
        error.to_string().contains("shutdown budget"),
        "must name the budget, not a signal nobody sent: {error}"
    );
    assert_eq!(
        control.events.lock().await.as_slice(),
        &["deactivate"],
        "the Retired write is what the bound exists to protect"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_deadline_abandons_a_blocked_deactivation() {
    let control = Arc::new(FakeControlPlane::default());
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (_signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    let mut signal_phase = ShutdownSignalPhase::ForceEnabled;
    let deadline = Instant::now() + Duration::from_secs(10);

    // The outer timeout is what makes this a regression rather than a hang: without the
    // deadline arm the inner call never returns and this fails on Elapsed.
    let error = tokio::time::timeout(
        Duration::from_mins(10),
        runtime.deactivate_or_second_signal(
            incarnation(),
            NodeIncarnationEndReason::GracefulShutdown,
            &mut signal_rx,
            &mut signal_phase,
            deadline,
            &ToolRunQueue::closed(),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();

    assert!(
        error.to_string().contains("shutdown budget"),
        "a blocked deactivation must report its budget: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_queued_signal_still_forces_after_a_deadline_force() {
    // R4's ratified OUTCOME, one layer up from the guard. The layer above records
    // Deadline and lets the queued signal through to deactivate_or_second_signal, where
    // it must still force: forced_shutdown_error(), Retired write skipped. Only the
    // latency changed. Asserting progress.forced alone would prove the signal was
    // ignored, which is the opposite of what criterion 4 protects.
    let control = Arc::new(FakeControlPlane::default());
    // Never notified, so the signal is what resolves the call.
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    signal_tx.send(()).unwrap();

    let error = runtime
        .finish_shutdown_lifecycle(
            incarnation(),
            RuntimeExit::Graceful,
            Ok(ShutdownProgress {
                signal_phase: ShutdownSignalPhase::ForceEnabled,
                forced: Some(ShutdownForce::Deadline),
            }),
            pending_heartbeat_handle(),
            &mut signal_rx,
            &ToolRunQueue::closed(),
        )
        .await
        .unwrap_err();

    assert!(
        error.to_string().contains("termination signal"),
        "the operator's second signal must still be the cause: {error}"
    );
    assert!(
        !control
            .events
            .lock()
            .await
            .iter()
            .any(|e| e == "deactivate"),
        "and a signal force still skips the Retired write"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_sigterm_exits_the_agent_when_the_control_plane_never_answers() {
    // The charter's scenario end to end: one shutdown request, a control plane that
    // never answers the deactivation, and an agent that must still exit.
    //
    // Deliberately built from names that predate this change — with_client,
    // run_with_shutdowns, deactivate_gate — so it compiles against the pre-change tree
    // and fails there on Elapsed. That is what makes it R5 evidence rather than
    // coverage, and it is why it takes the default budgets and costs about 10s.
    let fixture = ProcessWorkerFixture::new();
    let control = Arc::new(FakeControlPlane::default());
    // Never notified: the control plane does not answer.
    *control.deactivate_gate.lock().await = Some(Arc::new(Notify::new()));
    let runtime = AgentRuntime::with_client(
        loaded_config_with_worker(fixture.worker(1)),
        control.clone(),
    );
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let running = tokio::spawn(async move { runtime.run_with_shutdowns(signal_rx).await });

    let server = fixture.start_pending_server().await;
    // Wait until the worker is ready, so the signal reaches the coordinator loop rather
    // than the activation-retry path, which exits successfully by design.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if control
                .events
                .lock()
                .await
                .iter()
                .any(|event| event == "readiness:ready")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    signal_tx.send(()).unwrap();

    // Far above the 86s tail, so pre-change this fails on Elapsed rather than hanging
    // the suite; post-change it returns at about one call budget.
    let error = tokio::time::timeout(Duration::from_mins(2), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();

    assert!(
        error.to_string().contains("shutdown budget"),
        "the agent must exit naming the budget it gave up at: {error}"
    );
    assert_eq!(
        control.deactivate_started_count.load(Ordering::SeqCst),
        1,
        "and it must have tried to retire the incarnation"
    );
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn root_activation_forwards_owner_filesystem_identity_and_configured_locator() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let directory = tempfile::tempdir().unwrap();
    let actual = directory.path().join("actual");
    std::fs::create_dir(&actual).unwrap();
    let locator = directory.path().join("alias");
    symlink(&actual, &locator).unwrap();
    let metadata = std::fs::metadata(&actual).unwrap();
    let control = Arc::new(FakeControlPlane::default());
    let mut config = loaded_config();
    config.config.storage_roots = vec![crate::config::StorageRootBinding {
        storage_root_id: 7,
        provider_locator: locator.clone(),
    }];
    let runtime = AgentRuntime::with_client(config, control.clone());
    runtime.activate(incarnation()).await.unwrap();
    let bodies = control.activation_bodies.lock().await;
    assert_eq!(
        bodies[0]["storage_roots"],
        serde_json::json!([{
            "storage_root_id": 7,
            "provider_locator": locator.to_str().unwrap(),
            "activation_identity": format!("dev={};ino={}", metadata.dev(), metadata.ino()),
        }])
    );
}

#[tokio::test]
async fn an_agent_start_removes_what_a_crash_left_of_a_quality_target() {
    let directory = tempfile::tempdir().unwrap();
    let left = directory
        .path()
        .join("workflow-1/step/root/voom-quality-a1b2c3");
    std::fs::create_dir_all(&left).unwrap();
    let mut config = loaded_config();
    config.config.storage_roots = vec![crate::config::StorageRootBinding {
        storage_root_id: 7,
        provider_locator: directory.path().to_path_buf(),
    }];
    let runtime = AgentRuntime::with_client(config, Arc::new(FakeControlPlane::default()));

    let (_signal_tx, signal_rx) = mpsc::unbounded_channel();
    // The configured worker program does not exist, so the start ends after the cleanup.
    let started = runtime.run_with_shutdowns(signal_rx).await;

    assert!(started.is_err());
    assert!(!left.exists());
}

#[tokio::test]
async fn root_activation_missing_or_non_directory_binding_prevents_remote_activation() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("file");
    std::fs::write(&file, b"not a directory").unwrap();
    for locator in [directory.path().join("missing"), file] {
        let control = Arc::new(FakeControlPlane::default());
        let mut config = loaded_config();
        config.config.storage_roots = vec![crate::config::StorageRootBinding {
            storage_root_id: 7,
            provider_locator: locator,
        }];
        let runtime = AgentRuntime::with_client(config, control.clone());
        assert!(runtime.activate(incarnation()).await.is_err());
        assert_eq!(control.activate_started_count.load(Ordering::SeqCst), 0);
    }
}

/// A queue holding one report that still has to be sent.
fn queue_with_a_report(control: &Arc<FakeControlPlane>) -> ToolRunQueue {
    let queue = ToolRunQueue::start(control.clone(), NodeId(7));
    queue
        .clone()
        .scope(WorkerId(14), None)
        .report(ToolRunReport::Ended(ToolRunEnd {
            run_id: "last".to_owned(),
            duration_ms: 4,
            exit_code: Some(0),
            signal: None,
            failure: None,
            log_tail: String::new(),
        }));
    queue
}

fn unforced(signal_phase: ShutdownSignalPhase) -> ShutdownProgress {
    ShutdownProgress {
        signal_phase,
        forced: None,
    }
}

fn fatal_exit() -> RuntimeExit {
    RuntimeExit::Fatal(RuntimeFatal::Internal("fatal".to_owned()))
}

#[tokio::test(start_paused = true)]
async fn unanswered_tool_runs_stay_within_one_shutdown_call() {
    for (exit, expected) in [
        (RuntimeExit::Graceful, None),
        (fatal_exit(), Some("internal error: fatal")),
    ] {
        let control = Arc::new(FakeControlPlane::default());
        control.ignore_tool_runs.store(true, Ordering::SeqCst);
        let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
        let (_signal_tx, mut signal_rx) = mpsc::unbounded_channel();
        let began = Instant::now();

        let result = runtime
            .finish_shutdown_lifecycle(
                incarnation(),
                exit,
                Ok(unforced(ShutdownSignalPhase::ForceEnabled)),
                pending_heartbeat_handle(),
                &mut signal_rx,
                &queue_with_a_report(&control),
            )
            .await;

        assert_eq!(result.err().map(|e| e.to_string()).as_deref(), expected);
        assert_eq!(began.elapsed().as_secs(), TOOL_RUN_EXIT_LIMIT.as_secs());
        assert!(TOOL_RUN_EXIT_LIMIT < ShutdownBudgets::DEFAULT.call);
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_signal_ends_the_wait_for_unanswered_tool_runs() {
    for (exit, expected) in [
        (RuntimeExit::Graceful, "termination signal"),
        (fatal_exit(), "internal error: fatal"),
    ] {
        let control = Arc::new(FakeControlPlane::default());
        control.ignore_tool_runs.store(true, Ordering::SeqCst);
        let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
        let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
        let began = Instant::now();
        let second_signal = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            signal_tx.send(()).unwrap();
        };

        let queue = queue_with_a_report(&control);
        let (result, ()) = tokio::join!(
            runtime.finish_shutdown_lifecycle(
                incarnation(),
                exit,
                Ok(unforced(ShutdownSignalPhase::ForceEnabled)),
                pending_heartbeat_handle(),
                &mut signal_rx,
                &queue,
            ),
            second_signal
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert_eq!(began.elapsed().as_secs(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn the_last_tool_runs_are_sent_before_the_agent_exits() {
    for startup_failed in [true, false] {
        let control = Arc::new(FakeControlPlane::default());
        let runtime = AgentRuntime::with_client(loaded_config(), control.clone());
        let (_signal_tx, mut signal_rx) = mpsc::unbounded_channel();
        let queue = queue_with_a_report(&control);

        if startup_failed {
            runtime
                .deactivate_after_startup_failure(incarnation(), &mut signal_rx, &queue)
                .await
                .unwrap();
        } else {
            runtime
                .finish_shutdown_lifecycle(
                    incarnation(),
                    fatal_exit(),
                    Ok(unforced(ShutdownSignalPhase::AwaitingFirst)),
                    pending_heartbeat_handle(),
                    &mut signal_rx,
                    &queue,
                )
                .await
                .unwrap_err();
        }

        assert_eq!(control.tool_runs.lock().await.len(), 1);
    }
}
