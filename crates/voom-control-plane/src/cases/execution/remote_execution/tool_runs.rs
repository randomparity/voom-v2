//! Records the media tools that workers ran (ADR 0167).

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use secrecy::SecretString;
use voom_core::{FileVersionId, LeaseId, NodeId, ScanSessionId, StorageRootId, VoomError};
use voom_store::StoreTx;
use voom_store::repo::execution::leases::LeaseState;
use voom_store::repo::execution::tool_runs::{
    NewToolRun, ToolCommand, ToolRunResult, ToolRunSubject,
};
use voom_worker_protocol::{
    MAX_TOOL_RUN_LOG_BYTES, NodeToolRun, ToolRunBatch, ToolRunBatchOutcome, ToolRunEnd,
    ToolRunReport, ToolRunStart,
};

use crate::ControlPlane;
use crate::cases::commit_tx;

const MAX_RUN_ID_BYTES: usize = 64;

/// What a lease tells about the runs made under it.
struct LeaseRuns {
    held: bool,
    subject: ToolRunSubject,
}

impl ControlPlane {
    /// Store reports of the tools a node's workers ran.
    ///
    /// The node need not be active and the lease need not be held: a report that arrives late is
    /// stored and marked. It never changes a job. A report that is already stored is skipped.
    ///
    /// # Errors
    /// Returns authentication errors, and a conflict when a worker or lease is not the node's.
    /// Nothing of the batch is stored then.
    pub async fn record_tool_runs(
        &self,
        token: &SecretString,
        batch: ToolRunBatch,
    ) -> Result<ToolRunBatchOutcome, VoomError> {
        let node_id = batch.node_id;
        let mut tx = self
            .begin_authenticated_remote_tx("tool_runs: record_tool_runs", node_id, token)
            .await?;
        self.verify_remote_node_token_in_tx(&mut tx, node_id, token)
            .await?;
        let mut leases = HashMap::new();
        let mut recorded = 0;
        for run in batch.runs {
            check_storable(&run.report)?;
            self.workers()
                .worker_of_node_in_tx(&mut tx, run.worker_id, node_id)
                .await?;
            let lease = match run.lease_id {
                None => None,
                Some(lease_id) => Some(match leases.entry(lease_id) {
                    Entry::Occupied(known) => &*known.into_mut(),
                    Entry::Vacant(new) => {
                        &*new.insert(self.lease_runs_in_tx(&mut tx, node_id, lease_id).await?)
                    }
                }),
            };
            recorded += usize::from(
                self.record_tool_run_in_tx(&mut tx, node_id, run, lease)
                    .await?,
            );
        }
        commit_tx(tx).await?;
        Ok(ToolRunBatchOutcome { recorded })
    }

    async fn record_tool_run_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node_id: NodeId,
        run: NodeToolRun,
        lease: Option<&LeaseRuns>,
    ) -> Result<bool, VoomError> {
        let late = lease.is_some_and(|lease| !lease.held);
        match run.report {
            ToolRunReport::Started(start) => {
                let mut subject = lease.map(|lease| lease.subject.clone()).unwrap_or_default();
                if run.scan_path.is_some() {
                    subject.relative_path = run.scan_path;
                }
                let run = NewToolRun {
                    run_id: start.run_id.clone(),
                    node_id,
                    worker_id: run.worker_id,
                    subject,
                    command: command(start),
                    late,
                };
                self.tool_runs().start_in_tx(tx, &run).await
            }
            ToolRunReport::Ended(end) => {
                let run_id = end.run_id.clone();
                let result = result(end);
                self.tool_runs()
                    .finish_in_tx(tx, &run_id, run.worker_id, &result, late)
                    .await
            }
        }
    }

    async fn lease_runs_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node_id: NodeId,
        lease_id: LeaseId,
    ) -> Result<LeaseRuns, VoomError> {
        let lease = self
            .leases()
            .get_in_tx(tx, lease_id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("lease {lease_id}")))?;
        self.workers()
            .worker_of_node_in_tx(tx, lease.worker_id, node_id)
            .await?;
        let ticket = self
            .tickets()
            .get_in_tx(tx, lease.ticket_id)
            .await?
            .ok_or_else(|| VoomError::database("a lease's ticket disappeared".to_owned()))?;
        let rendered = &ticket.payload["rendered_payload"];
        let source = &rendered["media_dispatch"]["source"];
        Ok(LeaseRuns {
            held: lease.state == LeaseState::Held,
            subject: ToolRunSubject {
                lease: Some((lease_id, lease.ticket_id)),
                scan_session_id: rendered["scan_session_id"]
                    .as_str()
                    .and_then(|session| session.parse().ok())
                    .map(ScanSessionId),
                storage_root_id: source["storage_root_id"]
                    .as_u64()
                    .or_else(|| rendered["source_storage_root_id"].as_u64())
                    .map(StorageRootId),
                relative_path: source["provider_relative_locator"]
                    .as_str()
                    .map(str::to_owned),
                file_version_id: rendered["source_file_version_id"]
                    .as_u64()
                    .map(FileVersionId),
            },
        })
    }
}

fn command(start: ToolRunStart) -> ToolCommand {
    ToolCommand {
        purpose: start.purpose.as_str().to_owned(),
        tool: start.tool.as_str().to_owned(),
        tool_version: start.tool_version,
        program: start.program,
        args: start.args,
        cuda_visible_devices: start.cuda_visible_devices,
        started_at: start.started_at,
    }
}

fn result(end: ToolRunEnd) -> ToolRunResult {
    ToolRunResult {
        duration_ms: end.duration_ms,
        exit_code: end.exit_code,
        signal: end.signal,
        failure: end.failure,
        log_tail: end.log_tail,
    }
}

/// Refuse what the table cannot hold. As a database error it would look like an outage, and the
/// agent would send it again and again.
fn check_storable(report: &ToolRunReport) -> Result<(), VoomError> {
    let run_id = report.run_id().len();
    let (duration_ms, texts) = match report {
        ToolRunReport::Started(_) => (0, [0, 0]),
        ToolRunReport::Ended(end) => (
            end.duration_ms,
            [
                end.log_tail.len(),
                end.failure.as_ref().map_or(0, String::len),
            ],
        ),
    };
    if run_id == 0
        || run_id > MAX_RUN_ID_BYTES
        || i64::try_from(duration_ms).is_err()
        || texts.iter().any(|length| *length > MAX_TOOL_RUN_LOG_BYTES)
    {
        return Err(VoomError::Config(format!(
            "a tool-run report is too large to store: run id {run_id} bytes, duration \
             {duration_ms} ms, log {} bytes, failure {} bytes",
            texts[0], texts[1]
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tool_runs_test.rs"]
mod tests;
