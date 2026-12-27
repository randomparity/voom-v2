//! `voom original check`: compare a finished file with its original (ADR 0183).
//!
//! The node that owns the files reads them. The control plane creates one ticket without a job
//! and reads its result.

use serde::Serialize;
use serde_json::{Map, Value, json};
use voom_core::{
    FileVersionId, NodeId, OperationKind, PROTOCOL_VERSION, StorageRootId, TicketId,
    TicketOperation, VoomError, WORKFLOW_OPERATION_NAMESPACE,
};
use voom_store::StoreTx;
use voom_store::repo::execution::file_history::VersionRecord;
use voom_store::repo::execution::tickets::{NewTicket, Ticket, TicketState};
use voom_store::repo::media::identity::{FileLocation, FileVersion};
use voom_store::tx::{begin_read_only, begin_read_then_write};
use voom_worker_protocol::{
    CheckFinishedFileResult, MediaCheckFinishedFileDispatch, MediaDispatch, MediaSourceRef,
    VerifyArtifactExpectedFacts,
};

use super::explain::versions_at_path;
use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::operation_source::select_location_in_tx;
use crate::scan::RootBlockReason;
use crate::workflow::execution::timing::EffectiveTiming;
use crate::workflow::plan::access_declaration::{TicketStorageSource, declaration_for};
use crate::workflow::plan::binding::insert_storage_source;
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

const OPERATION: OperationKind = OperationKind::CheckFinishedFile;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OriginalCheckRequested {
    /// The number under which `voom file explain` shows the check.
    pub record: u64,
    pub original: CheckedFile,
    pub finished: CheckedFile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedFile {
    pub file_version_id: u64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginalCheckState {
    Unfinished,
    Finished(CheckFinishedFileResult),
    /// The files could not be compared.
    Failed(String),
}

/// A file version and where it is now.
pub(super) struct Located {
    pub(super) version: FileVersion,
    pub(super) location: FileLocation,
    pub(super) path: String,
}

impl ControlPlane {
    /// Ask the owner node to compare a finished file with its original. `path` names either.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when no such pair of files is there, [`VoomError::Config`]
    /// when no node can compare them, and database errors.
    pub async fn request_original_check(
        &self,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<OriginalCheckRequested, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "request original check").await?;
        let (original, finished) = self
            .original_and_finished_in_tx(&mut tx, path, root)
            .await?;
        let owner = self.owner_in_tx(&mut tx, finished.root()?).await?;
        if self.owner_in_tx(&mut tx, original.root()?).await? != owner {
            return Err(VoomError::Config(format!(
                "{} and {} belong to different nodes, so no node can compare them",
                original.path, finished.path
            )));
        }
        self.require_checker_in_tx(&mut tx, owner).await?;
        let now = self.clock().now();
        let ticket = NewTicket {
            job_id: None,
            kind: ticket_kind()?,
            priority: 0,
            payload: ticket_payload(owner, &original, &finished)?,
            max_attempts: 1,
            created_at: now,
        };
        let ticket = self.create_ticket_in_tx(&mut tx, ticket).await?;
        self.mark_ready_if_unblocked_in_tx(&mut tx, ticket.id, now)
            .await?;
        commit_tx(tx).await?;
        Ok(OriginalCheckRequested {
            record: ticket.id.0,
            original: original.into(),
            finished: finished.into(),
        })
    }

    /// How far a requested check is.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for a number that is not of a check, [`VoomError::Config`]
    /// when no worker is left to start it, and database errors.
    pub async fn original_check(&self, record: u64) -> Result<OriginalCheckState, VoomError> {
        let id = TicketId(record);
        let ticket = self
            .tickets()
            .get(id)
            .await?
            .filter(|ticket| ticket_kind().is_ok_and(|kind| ticket.kind == kind))
            .ok_or_else(|| VoomError::NotFound(format!("record {record} is not a check")))?;
        match ticket.state {
            TicketState::Pending | TicketState::Leased => Ok(OriginalCheckState::Unfinished),
            TicketState::Ready => {
                let mut tx = begin_read_only(&self.pool, "original checker").await?;
                self.require_checker_in_tx(&mut tx, checking_node(&ticket)?)
                    .await?;
                Ok(OriginalCheckState::Unfinished)
            }
            TicketState::Succeeded => {
                let result = ticket.result.as_ref().ok_or_else(|| {
                    VoomError::database(format!("finished check {record} has no result"))
                })?;
                stored_check(result).map(OriginalCheckState::Finished)
            }
            TicketState::Failed => {
                let mut tx = begin_read_then_write(&self.pool, "original check failure").await?;
                let failures = self.file_history().failures_in_tx(&mut tx, id).await?;
                commit_tx(tx).await?;
                let reason = failures
                    .into_iter()
                    .rev()
                    .find_map(|failure| failure.reason);
                Ok(OriginalCheckState::Failed(
                    reason.unwrap_or_else(|| "no reason was recorded".to_owned()),
                ))
            }
        }
    }

    pub(super) async fn original_and_finished_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<(Located, Located), VoomError> {
        let history = self.file_history();
        let found = history.files_at_path_in_tx(tx, path, root).await?;
        let seeds = versions_at_path(path, &found)?;
        let versions = history.versions_in_tx(tx, &seeds, true).await?;
        let named = versions
            .iter()
            .find(|version| {
                seeds.contains(&version.id) && live_paths(version).any(|live| live == path)
            })
            .ok_or_else(|| VoomError::NotFound(format!("the file at {path} is no longer there")))?;
        // Extracted audio is made from a file too, but is not a new version of it.
        let named = self.file_version_in_tx(tx, named.id).await?;
        let mut family = Vec::new();
        for record in &versions {
            let version = self.file_version_in_tx(tx, record.id).await?;
            // Undoing a replacement retires what was made from the original.
            if version.file_asset_id == named.file_asset_id
                && version.retired_at.is_none()
                && let Some(path) = live_paths(record).next()
            {
                family.push((version, path.to_owned()));
            }
        }
        let is_original = |version: &FileVersion| version.produced_from_version_id.is_none();
        let original = family.iter().position(|(version, _)| is_original(version));
        let original = original.map(|position| family.remove(position));
        let original = original.ok_or_else(|| {
            VoomError::NotFound(format!("the original of {path} is not known or not there"))
        })?;
        // The newest is first.
        let finished = family
            .into_iter()
            .find(|(version, _)| is_original(&named) || version.id == named.id);
        let Some(finished) = finished else {
            let last = self.original_swaps();
            let last = last.latest_in_tx(tx, named.file_asset_id).await?;
            let undone = last.filter(|swap| swap.undone_at.is_some());
            let undone = undone.map_or_else(String::new, |swap| {
                format!(
                    ": replacement {} was undone; to replace the file, convert it again in a run \
                     with `--retest`",
                    swap.id
                )
            });
            return Err(VoomError::NotFound(format!(
                "no file made from {path} is there{undone}"
            )));
        };
        Ok((
            self.located_in_tx(tx, original).await?,
            self.located_in_tx(tx, finished).await?,
        ))
    }

    pub(super) async fn file_version_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: FileVersionId,
    ) -> Result<FileVersion, VoomError> {
        self.identity()
            .get_file_version_in_tx(tx, id)
            .await?
            .ok_or_else(|| VoomError::database(format!("file_version {id} vanished")))
    }

    async fn located_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        (version, path): (FileVersion, String),
    ) -> Result<Located, VoomError> {
        let location = select_location_in_tx(self, tx, version.id).await?;
        Ok(Located {
            version,
            location,
            path,
        })
    }

    /// The owner of a storage root that can be used now.
    pub(super) async fn owner_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root_id: StorageRootId,
    ) -> Result<NodeId, VoomError> {
        let root = self
            .libraries()
            .effective_library_root_in_tx(tx, root_id)
            .await?
            .ok_or_else(|| VoomError::database(format!("library root {root_id} vanished")))?;
        if let Some(reason) = RootBlockReason::from_availability(root.reason) {
            return Err(VoomError::Config(format!(
                "library root {root_id} is not available ({})",
                reason.as_str()
            )));
        }
        root.root.owner_node_id.ok_or_else(|| {
            VoomError::database(format!("available library root {root_id} has no owner"))
        })
    }

    async fn require_checker_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node: NodeId,
    ) -> Result<(), VoomError> {
        let operation = TicketOperation::from(OPERATION);
        for candidate in self
            .workers()
            .operation_candidates_in_tx(tx, &operation)
            .await?
        {
            let worker = self.workers().get_in_tx(tx, candidate.worker_id).await?;
            if worker.is_some_and(|worker| worker.node_id == Some(node)) {
                return Ok(());
            }
        }
        Err(VoomError::Config(format!(
            "node {node} has no running worker that can compare files: start its agent, and add \
             check_finished_file to the operations of its FFmpeg worker if it is not there"
        )))
    }
}

/// The result of a check as the worker sent it, without the evidence that the node agent and the
/// control plane add to every result.
pub(super) fn stored_check(result: &Value) -> Result<CheckFinishedFileResult, VoomError> {
    let mut result = result.clone();
    if let Some(fields) = result.as_object_mut() {
        fields.remove("agent_observed");
        fields.remove("artifact_access");
    }
    serde_json::from_value(result)
        .map_err(|error| VoomError::database_context("result of a check", error))
}

fn live_paths(version: &VersionRecord) -> impl Iterator<Item = &str> {
    let live = version
        .paths
        .iter()
        .filter(|path| path.retired_at.is_none());
    live.map(|path| path.path.as_str())
}

pub(super) fn ticket_kind() -> Result<TicketOperation, VoomError> {
    TicketOperation::new(format!(
        "{WORKFLOW_OPERATION_NAMESPACE}{}",
        OPERATION.as_str()
    ))
}

fn checking_node(ticket: &Ticket) -> Result<NodeId, VoomError> {
    ticket.payload["node_id"]
        .as_str()
        .and_then(|node| node.parse().ok())
        .map(NodeId)
        .ok_or_else(|| VoomError::database(format!("check {} names no node", ticket.id)))
}

fn ticket_payload(
    owner: NodeId,
    original: &Located,
    finished: &Located,
) -> Result<Value, VoomError> {
    let source = TicketStorageSource::Pair {
        finished: (finished.location.rooted_address()?.0, finished.location.id),
        original: (original.location.rooted_address()?.0, original.location.id),
    };
    let dispatch = MediaDispatch::CheckFinishedFile(MediaCheckFinishedFileDispatch {
        schema: PROTOCOL_VERSION,
        source: finished.source()?,
        expected: finished.facts(),
        original: original.source()?,
        original_expected: original.facts(),
    });
    let mut rendered = Map::from_iter([
        ("operation".to_owned(), json!(OPERATION.as_str())),
        (
            "source_file_version_id".to_owned(),
            json!(finished.version.id),
        ),
        (
            "original_file_version_id".to_owned(),
            json!(original.version.id),
        ),
        (
            "media_dispatch".to_owned(),
            serde_json::to_value(dispatch).map_err(|error| {
                VoomError::Internal(format!("encode the check of a file: {error}"))
            })?,
        ),
    ]);
    insert_storage_source(&mut rendered, &source);
    WorkflowTicketPayload {
        workflow_id: "original-check".to_owned(),
        plan_id: format!("original-check-{}", finished.version.id),
        node_id: owner.0.to_string(),
        branch_id: format!("original-check-{}", finished.version.id),
        operation: OPERATION,
        rendered_payload: Value::Object(rendered),
        timing: EffectiveTiming {
            duration_ms: 1_000,
            progress_interval_ms: 1_000,
        },
        source_file: None,
        declared_artifact_access: declaration_for(OPERATION, Some(&source), None)?,
    }
    .to_ticket_payload()
    .map_err(|error| VoomError::Config(error.to_string()))
}

impl Located {
    fn root(&self) -> Result<StorageRootId, VoomError> {
        Ok(self.location.rooted_address()?.0)
    }

    fn source(&self) -> Result<MediaSourceRef, VoomError> {
        let (storage_root_id, locator) = self.location.rooted_address()?;
        Ok(MediaSourceRef {
            storage_root_id,
            provider_relative_locator: locator.clone(),
        })
    }

    fn facts(&self) -> VerifyArtifactExpectedFacts {
        VerifyArtifactExpectedFacts {
            size_bytes: self.version.size_bytes,
            content_hash: self.version.content_hash.clone(),
            modified_at: None,
            local_file_key: None,
        }
    }
}

impl From<Located> for CheckedFile {
    fn from(file: Located) -> Self {
        Self {
            file_version_id: file.version.id.0,
            path: file.path,
        }
    }
}

#[cfg(test)]
#[path = "check_original_test.rs"]
pub(crate) mod tests;
