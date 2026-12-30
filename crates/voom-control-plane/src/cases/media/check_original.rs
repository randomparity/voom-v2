//! `voom original check`: compare a finished file with its original (ADR 0183).
//!
//! The node that owns the files reads them. The control plane creates one ticket without a job
//! and reads its result.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use voom_core::{
    FileAssetId, FileLocationId, FileVersionId, NodeId, OperationKind, PROTOCOL_VERSION,
    ProviderRelativeLocator, StorageRootId, TicketId, TicketOperation, VoomError,
    WORKFLOW_OPERATION_NAMESPACE,
};
use voom_store::StoreTx;
use voom_store::repo::execution::file_history::VersionRecord;
use voom_store::repo::execution::tickets::{NewTicket, Ticket, TicketState};
use voom_store::repo::media::identity::{FileLocation, FileVersion};
use voom_store::repo::media::original_swaps::OriginalSwapState;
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
    pub(super) root: StorageRootId,
    pub(super) locator: ProviderRelativeLocator,
    /// Absent for a held original.
    location: Option<FileLocationId>,
    pub(super) path: String,
}

/// Work that compares a finished file with its original.
pub(super) struct Comparison<'a> {
    pub(super) operation: OperationKind,
    /// The name of its workflow, for records.
    pub(super) name: &'a str,
    pub(super) owner: NodeId,
    pub(super) original: &'a Located,
    pub(super) finished: &'a Located,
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
            .original_and_finished_in_tx(&mut tx, path, root, false)
            .await?;
        let owner = self
            .owner_of_both_in_tx(&mut tx, &original, &finished)
            .await?;
        self.require_worker_in_tx(&mut tx, owner, OPERATION).await?;
        let encodes = self
            .file_history()
            .encode_profiles_in_tx(&mut tx, finished.version.id)
            .await?;
        let film_rebuilt = encodes.iter().any(|encode| encode["deinterlace"] == "film");
        let dispatch = MediaDispatch::CheckFinishedFile(MediaCheckFinishedFileDispatch {
            schema: PROTOCOL_VERSION,
            source: finished.source(),
            expected: finished.facts(),
            original: original.source(),
            original_expected: original.facts(),
            film_rebuilt,
        });
        let work = Comparison {
            operation: OPERATION,
            name: "original-check",
            owner,
            original: &original,
            finished: &finished,
        };
        let ticket = self
            .ticket_to_compare_in_tx(&mut tx, work, dispatch)
            .await?;
        commit_tx(tx).await?;
        Ok(OriginalCheckRequested {
            record: ticket.0,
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
            .filter(|ticket| ticket_kind(OPERATION).is_ok_and(|kind| ticket.kind == kind))
            .ok_or_else(|| VoomError::NotFound(format!("record {record} is not a check")))?;
        match ticket.state {
            TicketState::Pending | TicketState::Leased => Ok(OriginalCheckState::Unfinished),
            TicketState::Ready => {
                let mut tx = begin_read_only(&self.pool, "original checker").await?;
                self.require_worker_in_tx(&mut tx, checking_node(&ticket)?, OPERATION)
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
                let mut tx = begin_read_only(&self.pool, "original check failure").await?;
                let reason = self.why_failed_in_tx(&mut tx, id).await?;
                Ok(OriginalCheckState::Failed(reason))
            }
        }
    }

    pub(super) async fn why_failed_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
    ) -> Result<String, VoomError> {
        let failures = self.file_history().failures_in_tx(tx, ticket).await?;
        let mut reasons = failures.into_iter().rev();
        Ok(reasons
            .find_map(|failure| failure.reason)
            .unwrap_or_else(|| "no reason was recorded".to_owned()))
    }

    /// The node that has both files.
    pub(super) async fn owner_of_both_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        original: &Located,
        finished: &Located,
    ) -> Result<NodeId, VoomError> {
        let owner = self.owner_in_tx(tx, finished.root).await?;
        if self.owner_in_tx(tx, original.root).await? != owner {
            return Err(VoomError::Config(format!(
                "{} and {} belong to different nodes, so no node can compare them",
                original.path, finished.path
            )));
        }
        Ok(owner)
    }

    /// A ticket without a job, which the owner of both files can start at once.
    pub(super) async fn ticket_to_compare_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        work: Comparison<'_>,
        dispatch: MediaDispatch,
    ) -> Result<TicketId, VoomError> {
        let now = self.clock().now();
        let ticket = NewTicket {
            job_id: None,
            kind: ticket_kind(work.operation)?,
            priority: 0,
            payload: work.payload(dispatch)?,
            max_attempts: 1,
            created_at: now,
        };
        let ticket = self.create_ticket_in_tx(tx, ticket).await?;
        self.mark_ready_if_unblocked_in_tx(tx, ticket.id, now)
            .await?;
        Ok(ticket.id)
    }

    /// With `or_held`, the original can be one that the finished file replaced.
    pub(super) async fn original_and_finished_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        path: &str,
        root: Option<StorageRootId>,
        or_held: bool,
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
        let original = match original.map(|position| family.remove(position)) {
            Some(original) => Some(self.located_in_tx(tx, original).await?),
            None if or_held => self.held_original_in_tx(tx, named.file_asset_id).await?,
            None => None,
        };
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
        Ok((original, self.located_in_tx(tx, finished).await?))
    }

    pub(super) async fn held_original_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
    ) -> Result<Option<Located>, VoomError> {
        let swap = self.original_swaps().latest_in_tx(tx, asset).await?;
        let Some(swap) = swap.filter(|swap| swap.state == OriginalSwapState::Held) else {
            return Ok(None);
        };
        let (root, locator) = (swap.storage_root_id, swap.held_locator);
        let (path, _) = self.path_in_tx(tx, root, &locator).await?;
        Ok(Some(Located {
            version: self
                .file_version_in_tx(tx, swap.original_version_id)
                .await?,
            root,
            locator,
            location: None,
            path,
        }))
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
        Located::new(version, &location, path)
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

    /// Refuses when no running worker of the node can do this work with its `FFmpeg`.
    pub(super) async fn require_worker_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node: NodeId,
        kind: OperationKind,
    ) -> Result<(), VoomError> {
        let operation = TicketOperation::from(kind);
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
            "node {node} has no running worker with {0}: start its agent, and add {0} to the \
             operations of its FFmpeg worker if it is not there",
            kind.as_str()
        )))
    }
}

pub(super) fn stored_check(result: &Value) -> Result<CheckFinishedFileResult, VoomError> {
    worker_result(result).map_err(|error| VoomError::database_context("result of a check", error))
}

/// A result as the worker sent it, without the evidence that the node agent and the control plane add
/// to every result.
pub(crate) fn worker_result<T: DeserializeOwned>(result: &Value) -> Result<T, serde_json::Error> {
    let mut result = result.clone();
    if let Some(fields) = result.as_object_mut() {
        fields.remove("agent_observed");
        fields.remove("artifact_access");
    }
    serde_json::from_value(result)
}

fn live_paths(version: &VersionRecord) -> impl Iterator<Item = &str> {
    let live = version
        .paths
        .iter()
        .filter(|path| path.retired_at.is_none());
    live.map(|path| path.path.as_str())
}

pub(super) fn ticket_kind(operation: OperationKind) -> Result<TicketOperation, VoomError> {
    TicketOperation::new(format!(
        "{WORKFLOW_OPERATION_NAMESPACE}{}",
        operation.as_str()
    ))
}

pub(super) fn checking_node(ticket: &Ticket) -> Result<NodeId, VoomError> {
    ticket.payload["node_id"]
        .as_str()
        .and_then(|node| node.parse().ok())
        .map(NodeId)
        .ok_or_else(|| VoomError::database(format!("check {} names no node", ticket.id)))
}

impl Comparison<'_> {
    fn payload(&self, dispatch: MediaDispatch) -> Result<Value, VoomError> {
        let Self {
            operation,
            name,
            original,
            finished,
            ..
        } = *self;
        let finished_location = finished
            .location
            .ok_or_else(|| VoomError::Internal("a finished file has no location".to_owned()))?;
        let source = TicketStorageSource::Pair {
            finished: (finished.root, finished_location),
            original: (original.root, original.location),
        };
        let dispatch = serde_json::to_value(dispatch)
            .map_err(|error| VoomError::Internal(format!("encode a comparison: {error}")))?;
        let mut rendered = Map::from_iter([
            ("operation".to_owned(), json!(operation.as_str())),
            (
                "source_file_version_id".to_owned(),
                json!(finished.version.id),
            ),
            (
                "original_file_version_id".to_owned(),
                json!(original.version.id),
            ),
            ("media_dispatch".to_owned(), dispatch),
        ]);
        insert_storage_source(&mut rendered, &source);
        WorkflowTicketPayload {
            workflow_id: name.to_owned(),
            plan_id: format!("{name}-{}", finished.version.id),
            node_id: self.owner.0.to_string(),
            branch_id: format!("{name}-{}", finished.version.id),
            operation,
            rendered_payload: Value::Object(rendered),
            timing: EffectiveTiming {
                duration_ms: 1_000,
                progress_interval_ms: 1_000,
            },
            source_file: None,
            declared_artifact_access: declaration_for(operation, Some(&source), None)?,
        }
        .to_ticket_payload()
        .map_err(|error| VoomError::Config(error.to_string()))
    }
}

impl Located {
    pub(super) fn new(
        version: FileVersion,
        location: &FileLocation,
        path: String,
    ) -> Result<Self, VoomError> {
        let (root, locator) = location.rooted_address()?;
        Ok(Self {
            version,
            root,
            locator: locator.clone(),
            location: Some(location.id),
            path,
        })
    }

    pub(super) fn source(&self) -> MediaSourceRef {
        MediaSourceRef {
            storage_root_id: self.root,
            provider_relative_locator: self.locator.clone(),
        }
    }

    pub(super) fn facts(&self) -> VerifyArtifactExpectedFacts {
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
