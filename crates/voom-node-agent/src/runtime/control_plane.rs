use std::collections::HashMap;
use std::path::PathBuf;

use super::schedule::new_key;
use super::shutdown::RuntimeFatal;
use crate::client::{
    AcquireOutcome, AcquireRequest, ActivateOutcome, ActivateRequest, CommitApplyingOutcome,
    CommitApplyingRequest, CommitAuthorizeOutcome, CommitAuthorizeRequest, CommitCompleteOutcome,
    CommitCompleteRequest, CommitGroupCompleteRequest, CommitOpenOutcome, CommitOpenRequest,
    CommitOutcomeRequest, CommitReceiptOutcome, CompleteOutcome, CompleteRequest,
    ControlPlaneClient, DeactivateOutcome, DeactivateRequest, FailOutcome, FailRequest,
    LeaseHeartbeatOutcome, LeaseHeartbeatRequest, NodeHeartbeatOutcome, NodeHeartbeatRequest,
    RetryRequest, WorkerReadinessOutcome, WorkerReadinessRequest,
};
use crate::config::AgentConfig;
use crate::tool_runs::ToolRunReceiver;
use async_trait::async_trait;
use voom_core::ids::{ArtifactCommitIntentId, OriginalSwapId};
use voom_core::{LeaseId, NodeIncarnationId, VoomError, WorkerId, WorkerReadiness};
use voom_worker_protocol::{
    LocalWorkerBound, OriginalSwapReport, OriginalSwapReportOutcome, OriginalSwapsOpenOutcome,
    OriginalSwapsOpenRequest,
};

/// Reports a worker as ready with what it stated at its start, or as not ready without it.
pub(super) async fn set_worker_readiness(
    client: &dyn ControlPlaneApi,
    node_id: voom_core::NodeId,
    incarnation_id: NodeIncarnationId,
    worker_id: WorkerId,
    started: Option<&LocalWorkerBound>,
) -> Result<(), VoomError> {
    let readiness = match started {
        Some(_) => WorkerReadiness::Ready,
        None => WorkerReadiness::NotReady,
    };
    let request = RetryRequest::new(
        new_key("worker-readiness"),
        &WorkerReadinessRequest {
            incarnation_id,
            readiness,
            quality_metrics: started.map_or_else(Vec::new, |bound| bound.quality_metrics.clone()),
            scorers: started.map_or_else(Vec::new, |bound| bound.scorers.clone()),
        },
    )?;
    let outcome = client
        .worker_readiness(node_id, worker_id, &request)
        .await?;
    if outcome.node_id != node_id
        || outcome.incarnation_id != incarnation_id
        || outcome.worker_id != worker_id
        || outcome.readiness != readiness
    {
        return Err(VoomError::ExternalSystemUnavailable(
            "worker readiness response identity does not match the request".to_owned(),
        ));
    }
    Ok(())
}

#[async_trait]
pub(crate) trait ControlPlaneApi: ToolRunReceiver + std::fmt::Debug + Send + Sync {
    async fn activate(
        &self,
        node_id: voom_core::NodeId,
        request: &RetryRequest<ActivateRequest>,
    ) -> Result<ActivateOutcome, VoomError>;

    async fn worker_readiness(
        &self,
        node_id: voom_core::NodeId,
        worker_id: WorkerId,
        request: &RetryRequest<WorkerReadinessRequest>,
    ) -> Result<WorkerReadinessOutcome, VoomError>;

    async fn deactivate(
        &self,
        node_id: voom_core::NodeId,
        request: &RetryRequest<DeactivateRequest>,
    ) -> Result<DeactivateOutcome, VoomError>;

    async fn node_heartbeat(
        &self,
        node_id: voom_core::NodeId,
        request: &RetryRequest<NodeHeartbeatRequest>,
    ) -> Result<NodeHeartbeatOutcome, VoomError>;

    async fn acquire(
        &self,
        request: &RetryRequest<AcquireRequest>,
    ) -> Result<AcquireOutcome, VoomError>;

    async fn lease_heartbeat(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<LeaseHeartbeatRequest>,
    ) -> Result<LeaseHeartbeatOutcome, VoomError>;

    async fn complete(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<CompleteRequest>,
    ) -> Result<CompleteOutcome, VoomError>;

    async fn fail(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<FailRequest>,
    ) -> Result<FailOutcome, VoomError>;

    async fn commit_open(
        &self,
        request: &RetryRequest<CommitOpenRequest>,
    ) -> Result<CommitOpenOutcome, VoomError>;

    async fn authorize_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitAuthorizeRequest>,
    ) -> Result<CommitAuthorizeOutcome, VoomError>;

    async fn report_commit_applying(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitApplyingRequest>,
    ) -> Result<CommitApplyingOutcome, VoomError>;

    async fn report_commit_outcome(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitOutcomeRequest>,
    ) -> Result<CommitReceiptOutcome, VoomError>;

    async fn complete_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitCompleteRequest>,
    ) -> Result<CommitCompleteOutcome, VoomError>;

    async fn open_original_swaps(
        &self,
        _request: &RetryRequest<OriginalSwapsOpenRequest>,
    ) -> Result<OriginalSwapsOpenOutcome, VoomError> {
        Ok(OriginalSwapsOpenOutcome {
            swaps: Vec::new(),
            deletion: None,
        })
    }

    async fn report_original_swap(
        &self,
        swap_id: OriginalSwapId,
        _request: &RetryRequest<OriginalSwapReport>,
    ) -> Result<OriginalSwapReportOutcome, VoomError> {
        Ok(OriginalSwapReportOutcome { swap_id })
    }

    async fn complete_commit_group(
        &self,
        _operation_id: voom_core::AudioExtractOperationId,
        _request: &RetryRequest<CommitGroupCompleteRequest>,
    ) -> Result<voom_worker_protocol::CommitGroupCompleteOutcome, VoomError> {
        Err(VoomError::Config(
            "control-plane API does not support grouped completion".to_owned(),
        ))
    }
}

#[async_trait]
impl ControlPlaneApi for ControlPlaneClient {
    async fn open_original_swaps(
        &self,
        request: &RetryRequest<OriginalSwapsOpenRequest>,
    ) -> Result<OriginalSwapsOpenOutcome, VoomError> {
        ControlPlaneClient::open_original_swaps(self, request).await
    }

    async fn report_original_swap(
        &self,
        swap_id: OriginalSwapId,
        request: &RetryRequest<OriginalSwapReport>,
    ) -> Result<OriginalSwapReportOutcome, VoomError> {
        ControlPlaneClient::report_original_swap(self, swap_id, request).await
    }

    async fn complete_commit_group(
        &self,
        operation_id: voom_core::AudioExtractOperationId,
        request: &RetryRequest<CommitGroupCompleteRequest>,
    ) -> Result<voom_worker_protocol::CommitGroupCompleteOutcome, VoomError> {
        Self::complete_commit_group(self, operation_id, request).await
    }
    async fn activate(
        &self,
        node_id: voom_core::NodeId,
        request: &RetryRequest<ActivateRequest>,
    ) -> Result<ActivateOutcome, VoomError> {
        Self::activate(self, node_id, request).await
    }

    async fn worker_readiness(
        &self,
        node_id: voom_core::NodeId,
        worker_id: WorkerId,
        request: &RetryRequest<WorkerReadinessRequest>,
    ) -> Result<WorkerReadinessOutcome, VoomError> {
        Self::worker_readiness(self, node_id, worker_id, request).await
    }

    async fn deactivate(
        &self,
        node_id: voom_core::NodeId,
        request: &RetryRequest<DeactivateRequest>,
    ) -> Result<DeactivateOutcome, VoomError> {
        Self::deactivate(self, node_id, request).await
    }

    async fn node_heartbeat(
        &self,
        node_id: voom_core::NodeId,
        request: &RetryRequest<NodeHeartbeatRequest>,
    ) -> Result<NodeHeartbeatOutcome, VoomError> {
        Self::node_heartbeat(self, node_id, request).await
    }

    async fn acquire(
        &self,
        request: &RetryRequest<AcquireRequest>,
    ) -> Result<AcquireOutcome, VoomError> {
        Self::acquire(self, request).await
    }

    async fn lease_heartbeat(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<LeaseHeartbeatRequest>,
    ) -> Result<LeaseHeartbeatOutcome, VoomError> {
        Self::lease_heartbeat(self, lease_id, request).await
    }

    async fn complete(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<CompleteRequest>,
    ) -> Result<CompleteOutcome, VoomError> {
        Self::complete(self, lease_id, request).await
    }

    async fn fail(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<FailRequest>,
    ) -> Result<FailOutcome, VoomError> {
        Self::fail(self, lease_id, request).await
    }

    async fn commit_open(
        &self,
        request: &RetryRequest<CommitOpenRequest>,
    ) -> Result<CommitOpenOutcome, VoomError> {
        Self::commit_open(self, request).await
    }

    async fn authorize_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitAuthorizeRequest>,
    ) -> Result<CommitAuthorizeOutcome, VoomError> {
        Self::authorize_commit_intent(self, intent_id, request).await
    }

    async fn report_commit_applying(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitApplyingRequest>,
    ) -> Result<CommitApplyingOutcome, VoomError> {
        Self::report_commit_applying(self, intent_id, request).await
    }

    async fn report_commit_outcome(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitOutcomeRequest>,
    ) -> Result<CommitReceiptOutcome, VoomError> {
        Self::report_commit_outcome(self, intent_id, request).await
    }

    async fn complete_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitCompleteRequest>,
    ) -> Result<CommitCompleteOutcome, VoomError> {
        Self::complete_commit_intent(self, intent_id, request).await
    }
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "non-Unix platforms cannot provide this identity"
)]
pub(super) fn root_filesystem_identity(metadata: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("dev={};ino={}", metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
pub(super) fn root_filesystem_identity(_metadata: &std::fs::Metadata) -> Option<String> {
    None
}

pub(crate) fn storage_root_bindings(
    config: &AgentConfig,
) -> Result<HashMap<u64, PathBuf>, VoomError> {
    let mut bindings = HashMap::with_capacity(config.storage_roots.len());
    for root in &config.storage_roots {
        if bindings
            .insert(root.storage_root_id, root.provider_locator.clone())
            .is_some()
        {
            return Err(VoomError::Config(format!(
                "storage root {} is bound more than once",
                root.storage_root_id
            )));
        }
    }
    Ok(bindings)
}

pub(crate) fn classify_control_plane_error(error: VoomError) -> RuntimeFatal {
    RuntimeFatal::ControlPlane(error)
}
