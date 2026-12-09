use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::{
    NodeHeartbeatTiming, lease_heartbeat_delay, lease_heartbeat_loop, node_heartbeat_delay,
    node_heartbeat_loop,
};
use crate::runtime::control_plane::ControlPlaneApi;
use crate::runtime::fakes_test_support::FakeControlPlane;
use crate::runtime::fixtures_test_support::{
    advance_seconds, assert_future_pending, context, incarnation, wait_for_count,
};
use crate::runtime::schedule::centered_jitter;
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::{mpsc, watch};
use voom_core::{LeaseId, NodeId};

#[test]
fn node_heartbeat_schedule_stays_centered_inside_the_effective_ttl() {
    let interval = Duration::from_secs(20);
    let ttl = Duration::from_mins(1);
    let mut rng = StdRng::seed_from_u64(459);
    let samples = (0..128)
        .map(|_| node_heartbeat_delay(interval, &mut rng))
        .collect::<Vec<_>>();

    assert!(samples.iter().all(|delay| *delay >= interval / 2));
    assert!(
        samples
            .iter()
            .all(|delay| *delay <= interval + interval / 2)
    );
    assert!(samples.iter().all(|delay| *delay < ttl));
}

#[tokio::test(start_paused = true)]
async fn node_heartbeat_schedule_resamples_the_production_loop() {
    let control = Arc::new(FakeControlPlane::default());
    let client: Arc<dyn ControlPlaneApi> = control.clone();
    let interval = Duration::from_secs(20);
    let ttl = Duration::from_mins(1);
    let mut expected_rng = StdRng::seed_from_u64(459);
    let expected = [
        node_heartbeat_delay(interval, &mut expected_rng),
        node_heartbeat_delay(interval, &mut expected_rng),
    ];
    assert_ne!(expected[0], expected[1]);
    let (stop_tx, stop_rx) = watch::channel(false);
    let (fatal_tx, mut fatal_rx) = mpsc::unbounded_channel();
    let running = node_heartbeat_loop(
        client,
        NodeId(7),
        incarnation(),
        NodeHeartbeatTiming { interval, ttl },
        fatal_tx,
        stop_rx,
        StdRng::seed_from_u64(459),
    );
    tokio::pin!(running);
    assert_future_pending(running.as_mut());

    for (index, delay) in expected.into_iter().enumerate() {
        let before_deadline = delay
            .checked_sub(Duration::from_millis(2))
            .unwrap_or(Duration::ZERO);
        tokio::time::advance(before_deadline).await;
        assert_future_pending(running.as_mut());
        assert_eq!(control.node_heartbeats.load(Ordering::SeqCst), index);
        tokio::time::advance(Duration::from_millis(4)).await;
        assert_future_pending(running.as_mut());
        assert_eq!(control.node_heartbeats.load(Ordering::SeqCst), index + 1);
    }

    stop_tx.send(true).unwrap();
    running.await;
    assert!(fatal_rx.try_recv().is_err());
}

#[test]
fn lease_heartbeat_schedule_preserves_coherent_and_incoherent_grants() {
    let interval = Duration::from_secs(3);
    let ttl = Duration::from_secs(10);
    let mut rng = StdRng::seed_from_u64(459);
    let samples = (0..128)
        .map(|_| lease_heartbeat_delay(interval, ttl, &mut rng))
        .collect::<Vec<_>>();

    assert!(samples.iter().all(|delay| *delay >= interval / 2));
    assert!(
        samples
            .iter()
            .all(|delay| *delay <= interval + interval / 2)
    );
    assert!(samples.iter().all(|delay| *delay < ttl));

    let boundary_interval = Duration::from_secs(4);
    let boundary_ttl = Duration::from_secs(6);
    let mut boundary_rng = StdRng::seed_from_u64(459);
    let mut untouched_rng = boundary_rng.clone();
    assert_eq!(
        lease_heartbeat_delay(boundary_interval, boundary_ttl, &mut boundary_rng),
        boundary_interval
    );
    assert_eq!(
        centered_jitter(interval, &mut boundary_rng),
        centered_jitter(interval, &mut untouched_rng),
        "an equality-boundary grant must not consume schedule entropy"
    );

    let incoherent = Duration::from_secs(8);
    assert_eq!(
        lease_heartbeat_delay(incoherent, Duration::from_secs(6), &mut rng),
        incoherent
    );
}

#[tokio::test(start_paused = true)]
async fn lease_heartbeat_schedule_resamples_the_production_loop() {
    let control = Arc::new(FakeControlPlane::default());
    let interval = Duration::from_secs(3);
    let ttl = Duration::from_secs(10);
    let mut expected_rng = StdRng::seed_from_u64(459);
    let expected = [
        lease_heartbeat_delay(interval, ttl, &mut expected_rng),
        lease_heartbeat_delay(interval, ttl, &mut expected_rng),
    ];
    assert_ne!(expected[0], expected[1]);
    let (stop_tx, stop_rx) = watch::channel(false);
    let (fence_tx, mut fence_rx) = mpsc::channel(1);
    let running = lease_heartbeat_loop(
        context(control.clone()),
        LeaseId(1),
        3,
        10,
        stop_rx,
        fence_tx,
        StdRng::seed_from_u64(459),
    );
    tokio::pin!(running);
    assert_future_pending(running.as_mut());

    for (index, delay) in expected.into_iter().enumerate() {
        let before_deadline = delay
            .checked_sub(Duration::from_millis(2))
            .unwrap_or(Duration::ZERO);
        tokio::time::advance(before_deadline).await;
        assert_future_pending(running.as_mut());
        assert_eq!(control.lease_heartbeats.load(Ordering::SeqCst), index);
        tokio::time::advance(Duration::from_millis(4)).await;
        assert_future_pending(running.as_mut());
        assert_eq!(control.lease_heartbeats.load(Ordering::SeqCst), index + 1);
    }

    stop_tx.send(true).unwrap();
    running.await;
    assert!(fence_rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn ongoing_heartbeat_uses_granted_ttl_not_local_configuration() {
    let control = Arc::new(FakeControlPlane::default());
    let (fence_tx, mut fence_rx) = mpsc::channel(1);
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut loop_context = context(control.clone());
    loop_context.lease_ttl = Duration::from_secs(20);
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

    advance_seconds(1).await;
    wait_for_count(
        &control.lease_heartbeat_started,
        &control.lease_heartbeats,
        1,
    )
    .await;

    assert_eq!(control.heartbeat_ttls.lock().await.as_slice(), &[6]);
    assert!(fence_rx.try_recv().is_err());
    stop_tx.send(true).unwrap();
    running.await.unwrap();
}
