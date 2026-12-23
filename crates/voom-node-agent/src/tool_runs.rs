//! Sends the workers' tool-run reports to the control plane in order (ADR 0167).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use voom_core::{LeaseId, NodeId, VoomError, WorkerId};
use voom_worker_protocol::{NodeToolRun, ToolRunBatch, ToolRunBatchOutcome, ToolRunReport};

use crate::client::ControlPlaneClient;
use crate::client::RetryRequest;
use crate::runtime::new_key;

/// One report is at most about 64 KiB; the control plane accepts bodies up to about 1 MiB.
const BATCH_REPORTS: usize = 12;
const RESEND_DELAY: Duration = Duration::from_secs(5);

#[async_trait]
pub(crate) trait ToolRunReceiver: std::fmt::Debug + Send + Sync {
    async fn record_tool_runs(
        &self,
        request: &RetryRequest<ToolRunBatch>,
    ) -> Result<ToolRunBatchOutcome, VoomError>;
}

#[async_trait]
impl ToolRunReceiver for ControlPlaneClient {
    async fn record_tool_runs(
        &self,
        request: &RetryRequest<ToolRunBatch>,
    ) -> Result<ToolRunBatchOutcome, VoomError> {
        Self::record_tool_runs(self, request).await
    }
}

enum Item {
    Run(NodeToolRun),
    Flush(oneshot::Sender<()>),
}

/// The agent's queue of reports. Clones share it.
#[derive(Clone, Debug)]
pub(crate) struct ToolRunQueue(mpsc::UnboundedSender<Item>);

impl ToolRunQueue {
    pub(crate) fn start(api: Arc<dyn ToolRunReceiver>, node_id: NodeId) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        drop(tokio::spawn(send_in_order(api, node_id, receiver)));
        Self(sender)
    }

    /// A queue nothing reads.
    #[cfg(test)]
    pub(crate) fn closed() -> Self {
        Self(mpsc::unbounded_channel().0)
    }

    /// Reports of `worker_id`, for `lease_id` when it works on a job.
    pub(crate) const fn scope(
        self,
        worker_id: WorkerId,
        lease_id: Option<LeaseId>,
    ) -> ToolRunScope {
        ToolRunScope {
            queue: self,
            worker_id,
            lease_id,
            scan_path: None,
        }
    }

    /// Wait until every report queued so far has been answered, for at most `limit`.
    pub(crate) async fn flush(&self, limit: Duration) {
        let (sent, answered) = oneshot::channel();
        if self.0.send(Item::Flush(sent)).is_ok()
            && tokio::time::timeout(limit, answered).await.is_err()
        {
            tracing::warn!(?limit, "tool-run reports are still waiting to be sent");
        }
    }
}

/// What the agent knows about the runs of one dispatch.
#[derive(Clone, Debug)]
pub(crate) struct ToolRunScope {
    queue: ToolRunQueue,
    worker_id: WorkerId,
    lease_id: Option<LeaseId>,
    scan_path: Option<String>,
}

impl ToolRunScope {
    /// The file under the scanned root these runs read.
    pub(crate) fn for_scan_path(mut self, relative_path: &str) -> Self {
        self.scan_path = Some(relative_path.to_owned());
        self
    }

    pub(crate) fn report(&self, report: ToolRunReport) {
        // The queue ends only with the agent.
        drop(self.queue.0.send(Item::Run(NodeToolRun {
            worker_id: self.worker_id,
            lease_id: self.lease_id,
            scan_path: self.scan_path.clone(),
            report,
        })));
    }
}

async fn send_in_order(
    api: Arc<dyn ToolRunReceiver>,
    node_id: NodeId,
    mut queue: mpsc::UnboundedReceiver<Item>,
) {
    while let Some(first) = queue.recv().await {
        let mut runs = Vec::new();
        let mut waiting = Vec::new();
        let mut next = Some(first);
        while let Some(item) = next {
            match item {
                Item::Run(run) => runs.push(run),
                Item::Flush(sent) => waiting.push(sent),
            }
            next = (runs.len() < BATCH_REPORTS)
                .then(|| queue.try_recv().ok())
                .flatten();
        }
        if !runs.is_empty() {
            send(api.as_ref(), node_id, runs).await;
        }
        for sent in waiting {
            // The waiter may have stopped at its limit.
            let _ = sent.send(());
        }
    }
}

/// Sends until the control plane answers. When it refuses a batch, each report is sent alone, so
/// one bad report does not take the others with it.
async fn send(api: &dyn ToolRunReceiver, node_id: NodeId, runs: Vec<NodeToolRun>) {
    let Err(error) = send_batch(api, node_id, runs.clone()).await else {
        return;
    };
    if runs.len() == 1 {
        log_refused(&runs[0], &error);
        return;
    }
    for run in runs {
        if let Err(error) = send_batch(api, node_id, vec![run.clone()]).await {
            log_refused(&run, &error);
        }
    }
}

fn log_refused(run: &NodeToolRun, error: &VoomError) {
    tracing::error!(
        run_id = run.report.run_id(),
        worker_id = %run.worker_id,
        %error,
        "control plane refused a tool-run report"
    );
}

async fn send_batch(
    api: &dyn ToolRunReceiver,
    node_id: NodeId,
    runs: Vec<NodeToolRun>,
) -> Result<(), VoomError> {
    let request = RetryRequest::new(new_key("tool-runs"), &ToolRunBatch { node_id, runs })?;
    loop {
        match api.record_tool_runs(&request).await {
            Ok(_) => return Ok(()),
            Err(
                error @ (VoomError::ExternalSystemUnavailable(_)
                | VoomError::ExternalSystemRateLimited(_)),
            ) => {
                tracing::warn!(%error, "tool-run reports not sent; trying again");
                tokio::time::sleep(RESEND_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
#[path = "tool_runs_test.rs"]
mod tests;
