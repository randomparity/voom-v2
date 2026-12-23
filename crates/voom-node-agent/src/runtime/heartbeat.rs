use std::sync::Arc;
use std::time::Duration;

use super::control_plane::{ControlPlaneApi, classify_control_plane_error};
use super::coordinator::CoordinatorContext;
use super::lease::granted_lease_ttl;
use super::schedule::{centered_jitter, duration_seconds_i64, new_key};
use super::shutdown::RuntimeFatal;
use crate::client::{LeaseHeartbeatRequest, NodeHeartbeatRequest, RetryRequest};
use rand::Rng;
use rand::rngs::StdRng;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use voom_core::{LeaseId, NodeIncarnationId, VoomError};

pub(super) const HEARTBEAT_DIVISOR: u32 = 3;

pub(super) struct NodeHeartbeatTiming {
    pub(super) interval: Duration,
    pub(super) ttl: Duration,
}

pub(super) async fn node_heartbeat_loop(
    client: Arc<dyn ControlPlaneApi>,
    node_id: voom_core::NodeId,
    incarnation_id: NodeIncarnationId,
    timing: NodeHeartbeatTiming,
    fatal_tx: mpsc::UnboundedSender<RuntimeFatal>,
    mut stop: watch::Receiver<bool>,
    mut schedule_rng: StdRng,
) {
    // The control plane expires the incarnation `ttl` after the last heartbeat it observed.
    // Self-fence at that deadline instead of retrying while children keep acquiring against a
    // dead incarnation.
    let mut last_success = Instant::now();
    loop {
        let delay = node_heartbeat_delay(timing.interval, &mut schedule_rng);
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
            () = tokio::time::sleep(delay) => {
                let Some(budget) = timing.ttl.checked_sub(last_success.elapsed()) else {
                    let _ = fatal_tx.send(node_heartbeat_expiry());
                    return;
                };
                match tokio::time::timeout(
                    budget,
                    send_node_heartbeat(client.as_ref(), node_id, incarnation_id),
                )
                .await
                {
                    Ok(Ok(())) => last_success = Instant::now(),
                    Ok(Err(error)) => {
                        let _ = fatal_tx.send(RuntimeFatal::ControlPlane(error));
                        return;
                    }
                    Err(_) => {
                        let _ = fatal_tx.send(node_heartbeat_expiry());
                        return;
                    }
                }
            }
        }
    }
}

pub(super) struct NodeHeartbeatHandle {
    pub(super) stop_tx: watch::Sender<bool>,
    pub(super) joined: tokio::task::JoinHandle<()>,
    #[cfg(test)]
    pub(super) stop_observer: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl NodeHeartbeatHandle {
    pub(super) fn stop(self) {
        #[cfg(test)]
        if let Some(observer) = &self.stop_observer {
            observer();
        }
        let _ = self.stop_tx.send(true);
        self.joined.abort();
    }
}

pub(super) async fn lease_heartbeat_loop(
    context: CoordinatorContext,
    lease_id: LeaseId,
    heartbeat_after_seconds: i64,
    lease_ttl_seconds: i64,
    mut stop: watch::Receiver<bool>,
    fence: mpsc::Sender<()>,
    mut schedule_rng: StdRng,
) {
    // Both the beat and the deadline come from the grant the control plane returned, not
    // from local config: the server expires the lease on its own granted TTL, so anything
    // longer here reopens the redispatch window this deadline exists to close. A grant whose
    // TTL is not longer than its beat is incoherent and fences almost immediately; that is
    // the honest outcome, since the server would expire such a lease just as fast.
    let seconds = u64::try_from(heartbeat_after_seconds).unwrap_or(1).max(1);
    let interval = Duration::from_secs(seconds);
    let ttl = granted_lease_ttl(lease_ttl_seconds);
    // The control plane expires the lease `ttl` after the last heartbeat it observed. Fence
    // locally at that same deadline so the child stops before the ticket is redispatched.
    let mut last_success = Instant::now();
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
            () = tokio::time::sleep(lease_heartbeat_delay(interval, ttl, &mut schedule_rng)) => {
                let Ok(request) = lease_heartbeat_request(
                    &context,
                    new_key("lease-heartbeat"),
                    ttl,
                ) else {
                    let _ = context.fatal_tx.send(RuntimeFatal::Internal(
                        "build lease heartbeat request".to_owned(),
                    ));
                    return;
                };
                let Some(budget) = ttl.checked_sub(last_success.elapsed()) else {
                    let _ = fence.send(()).await;
                    return;
                };
                match tokio::time::timeout(
                    budget,
                    context.client.lease_heartbeat(lease_id, &request),
                )
                .await
                {
                    Ok(Ok(_)) => last_success = Instant::now(),
                    Ok(Err(VoomError::Conflict(_) | VoomError::NotFound(_))) | Err(_) => {
                        let _ = fence.send(()).await;
                        return;
                    }
                    Ok(Err(error)) => {
                        let _ = context.fatal_tx.send(classify_control_plane_error(error));
                        return;
                    }
                }
            }
        }
    }
}

pub(super) fn lease_heartbeat_request(
    context: &CoordinatorContext,
    key: String,
    granted_ttl: Duration,
) -> Result<RetryRequest<LeaseHeartbeatRequest>, VoomError> {
    RetryRequest::new(
        key,
        &LeaseHeartbeatRequest {
            node_id: context.node_id,
            worker_id: context.worker_id(),
            incarnation_id: context.incarnation_id,
            lease_ttl_seconds: duration_seconds_i64(granted_ttl),
        },
    )
}

pub(super) async fn send_node_heartbeat(
    client: &dyn ControlPlaneApi,
    node_id: voom_core::NodeId,
    incarnation_id: NodeIncarnationId,
) -> Result<(), VoomError> {
    let request = RetryRequest::new(
        new_key("node-heartbeat"),
        &NodeHeartbeatRequest { incarnation_id },
    )?;
    client.node_heartbeat(node_id, &request).await?;
    Ok(())
}

pub(super) fn node_heartbeat_expiry() -> RuntimeFatal {
    RuntimeFatal::ControlPlane(VoomError::ExternalSystemUnavailable(
        "node heartbeat did not reach the control plane within the incarnation ttl".to_owned(),
    ))
}

pub(super) fn heartbeat_interval(ttl_seconds: u32) -> Duration {
    Duration::from_secs(u64::from((ttl_seconds / HEARTBEAT_DIVISOR).max(1)))
}

pub(super) fn node_heartbeat_delay(interval: Duration, rng: &mut impl Rng) -> Duration {
    centered_jitter(interval, rng)
}

pub(super) fn lease_heartbeat_delay(
    interval: Duration,
    ttl: Duration,
    rng: &mut impl Rng,
) -> Duration {
    let upper = interval.saturating_add(interval / 2);
    if upper < ttl {
        centered_jitter(interval, rng)
    } else {
        interval
    }
}

#[cfg(test)]
#[path = "heartbeat_test.rs"]
mod tests;
