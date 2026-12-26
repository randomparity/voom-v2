//! Root and node ticket creation, root-payload rendering for each operation
//! kind, and the small ticket/dependency helpers the expansion and spawn
//! children share.

use std::collections::HashSet;

use serde_json::Value;
use time::OffsetDateTime;
use voom_core::OperationKind;
use voom_core::{FailureClass, JobId, TicketOperation, VoomError, WORKFLOW_OPERATION_NAMESPACE};
use voom_store::repo::execution::tickets::{NewTicket, Ticket};

use crate::cases::commit_tx;
use crate::operation_source::{
    has_no_live_location, last_rooted_location, require_live_rooted, select_location,
};
use crate::workflow::execution::executor::{PlannedLineageGuard, WorkflowExecutor};
use crate::workflow::execution::timing::{EffectiveTiming, seeded_timing};
use crate::workflow::plan::access_declaration::{TicketStorageSource, declare};
use crate::workflow::plan::binding::media_dispatch::ticket_output_dir;
use crate::workflow::plan::binding::{
    BindingError, BranchContext, PolicyFileSource, render_default_payload,
    render_default_payload_with_fan_out, render_policy_extract_audio_payload,
    render_policy_remux_payload, render_policy_transcode_audio_payload,
    render_policy_transcode_payload, render_policy_verify_artifact_payload,
};
use crate::workflow::plan::envelope::{self, EnvelopeError};
use crate::workflow::plan::model::{OperationNode, WorkflowPlan};
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;
use voom_store::StoreTx;
use voom_store::tx::{begin_serialized_read, begin_write_first};

/// A ticket ready to insert, and why its operation can never run, if it cannot.
struct RenderedTicket {
    input: NewTicket,
    underivable: Option<String>,
}

impl WorkflowExecutor {
    pub(super) async fn create_root_tickets(
        &self,
        plan: &WorkflowPlan,
        workflow_id: &str,
        job_id: JobId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        for node in &plan.nodes {
            if !node.depends_on().is_empty() || !node.depends_on_selected().is_empty() {
                continue;
            }
            self.create_node_ticket(plan, node, workflow_id, job_id, now)
                .await?;
        }
        Ok(())
    }

    /// Create root tickets behind the planned-lineage staleness guard.
    ///
    /// The guard is a precondition on dispatch, so it runs FIRST: a prepared
    /// run whose active versions were superseded must be rejected with
    /// `STALE_IDENTITY_EVIDENCE` before any ticket work happens. Envelope
    /// rendering during `render_node_ticket` can fail with configuration
    /// errors of its own; letting it precede the guard would misreport a
    /// superseded run as `CONFIG_INVALID` and hide the replan-needed cause.
    pub(super) async fn create_guarded_root_tickets(
        &self,
        plan: &WorkflowPlan,
        workflow_id: &str,
        job_id: JobId,
        now: OffsetDateTime,
        lineage_guard: &PlannedLineageGuard,
    ) -> Result<(), VoomError> {
        // Serialized, not a plain read: the guard must see what an in-flight
        // promoter commits. A WAL reader that does not wait for it passes on
        // the pre-promotion snapshot and dispatches a superseded run.
        let mut guard_tx = begin_serialized_read(
            &self.control_plane.pool,
            "tickets: create_guarded_root_tickets",
        )
        .await?;
        self.control_plane
            .identity()
            .require_active_file_versions_in_tx(&mut guard_tx, lineage_guard.expectations())
            .await?;
        commit_tx(guard_tx).await?;

        let mut tickets = Vec::new();
        for node in &plan.nodes {
            if node.depends_on().is_empty() && node.depends_on_selected().is_empty() {
                tickets.push(
                    self.render_node_ticket(plan, node, workflow_id, job_id, now)
                        .await?,
                );
            }
        }

        let mut tx = begin_write_first(
            &self.control_plane.pool,
            "tickets: create_guarded_root_tickets",
        )
        .await?;
        for rendered in tickets {
            self.create_ready_ticket_in_tx(&mut tx, rendered, now)
                .await?;
        }
        commit_tx(tx).await
    }

    pub(super) async fn create_node_ticket(
        &self,
        plan: &WorkflowPlan,
        node: &OperationNode,
        workflow_id: &str,
        job_id: JobId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let rendered = self
            .render_node_ticket(plan, node, workflow_id, job_id, now)
            .await?;
        let mut tx =
            begin_write_first(&self.control_plane.pool, "tickets: create_node_ticket").await?;
        self.create_ready_ticket_in_tx(&mut tx, rendered, now)
            .await?;
        commit_tx(tx).await
    }

    /// Insert one ticket and make it ready. A ticket whose operation can never
    /// run is failed in the same transaction, so no worker can take it; the run
    /// loop then settles it like any other failed media ticket.
    async fn create_ready_ticket_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        rendered: RenderedTicket,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let ticket = self
            .control_plane
            .create_ticket_in_tx(tx, rendered.input)
            .await?;
        let promoted = self
            .control_plane
            .mark_ready_if_unblocked_in_tx(tx, ticket.id, now)
            .await?;
        let [ready] = promoted.as_slice() else {
            return Err(VoomError::Internal(format!(
                "workflow ticket {} was not promoted to ready",
                ticket.id
            )));
        };
        if let Some(reason) = rendered.underivable {
            self.control_plane
                .fail_new_ready_ticket_in_tx(
                    tx,
                    ready,
                    FailureClass::PolicyValidationError,
                    &reason,
                    now,
                )
                .await?;
        }
        Ok(())
    }

    async fn render_node_ticket(
        &self,
        plan: &WorkflowPlan,
        node: &OperationNode,
        workflow_id: &str,
        job_id: JobId,
        now: OffsetDateTime,
    ) -> Result<RenderedTicket, VoomError> {
        let operation = node.operation();
        // Resolved once, here, and handed to every renderer. Two independent
        // resolutions of the same target within one render could disagree if a
        // rescan landed between them, leaving the declaration and
        // `source_location_id` naming different locations. Unconditional on
        // byte-touching: a non-byte-touching node's payload is what its
        // byte-touching children thread from.
        let mut underivable = None;
        let policy_source = match node.policy_target() {
            Some(target) => {
                let (source, gone) = self
                    .resolve_policy_file_source(target, operation.as_str())
                    .await?;
                underivable = gone;
                Some(source)
            }
            None => None,
        };
        let branch = BranchContext {
            branch_id: "root".to_owned(),
            path: "/library/root.mkv".to_owned(),
            probe_codec: Some("h264".to_owned()),
            source_file: None,
            storage_source: policy_source.map(|source| TicketStorageSource::Location {
                storage_root_id: source.storage_root_id,
                file_location_id: source.location_id,
            }),
        };
        let timing = seeded_timing(
            plan.seed,
            node.id(),
            &branch.branch_id,
            plan.timing.base_duration_ms,
            plan.timing.jitter_ms,
        );
        let mut rendered_payload =
            Self::render_root_payload(plan, node, &branch, policy_source, timing)?;
        // Resolved once (ADR 0147) and handed to both the envelope and the
        // declaration, so the two cannot name different roots.
        let destination = match branch.storage_source {
            Some(source) => {
                envelope::ticket_destination(
                    &self.control_plane,
                    operation,
                    source.storage_root_id(),
                )
                .await?
            }
            None => None,
        };
        // ADR 0075 flip: byte-touching media tickets whose planning inputs are
        // fully derivable carry a handle-shaped dispatch envelope and route to
        // their storage owner's agent instead of the bundled adapters.
        if underivable.is_none()
            && operation.is_node_local_media_dispatch()
            && let Some(source) = policy_source.as_ref()
        {
            let envelope = envelope::policy_envelope(
                &self.control_plane,
                &ticket_output_dir(workflow_id, node.id(), &branch.branch_id),
                operation,
                source,
                node.operation_payload(),
                destination,
            )
            .await;
            match envelope {
                Ok(Some(media_dispatch)) => {
                    if let Some(object) = rendered_payload.as_object_mut() {
                        object.insert("media_dispatch".to_owned(), media_dispatch);
                    }
                }
                Ok(None) => {}
                Err(EnvelopeError::Underivable(reason)) => underivable = Some(reason),
                Err(EnvelopeError::Fatal(error)) => return Err(error),
            }
        }
        let declared_artifact_access = declare(
            operation,
            branch.storage_source.as_ref(),
            destination,
            &mut rendered_payload,
        )?;
        let payload = WorkflowTicketPayload {
            workflow_id: workflow_id.to_owned(),
            plan_id: plan.id.clone(),
            node_id: node.id().to_owned(),
            branch_id: branch.branch_id.clone(),
            operation,
            rendered_payload,
            timing,
            source_file: None,
            declared_artifact_access,
        }
        .to_ticket_payload()
        .map_err(|e| VoomError::Config(format!("workflow ticket payload encode: {e}")))?;
        Ok(RenderedTicket {
            input: NewTicket {
                job_id: Some(job_id),
                kind: ticket_kind(operation)?,
                priority: 0,
                payload,
                max_attempts: self.options.queue.max_attempts,
                created_at: now,
            },
            underivable,
        })
    }

    fn render_root_payload(
        plan: &WorkflowPlan,
        node: &OperationNode,
        branch: &BranchContext,
        policy_source: Option<PolicyFileSource>,
        timing: EffectiveTiming,
    ) -> Result<Value, VoomError> {
        let operation = node.operation();
        match (operation, policy_source) {
            (OperationKind::ScanLibrary, _) => {
                root_payload_result(render_default_payload_with_fan_out(
                    operation,
                    branch,
                    timing,
                    plan.fan_out.max_files,
                ))
            }
            (OperationKind::TranscodeVideo, Some(source)) => root_payload_result(
                render_policy_transcode_payload(source, node.operation_payload(), timing),
            ),
            (OperationKind::Remux, Some(source)) => root_payload_result(
                render_policy_remux_payload(source, node.operation_payload(), timing),
            ),
            (OperationKind::TranscodeAudio, Some(source)) => root_payload_result(
                render_policy_transcode_audio_payload(source, node.operation_payload(), timing),
            ),
            (OperationKind::ExtractAudio, Some(source)) => root_payload_result(
                render_policy_extract_audio_payload(source, node.operation_payload(), timing),
            ),
            (OperationKind::VerifyArtifact, Some(source)) => {
                root_payload_result(render_policy_verify_artifact_payload(source, timing))
            }
            _ => root_payload_result(render_default_payload(operation, branch, timing)),
        }
    }

    /// Resolve a node's policy target to the one live rooted location it names.
    ///
    /// A `FileVersion` routes through `select_location`, which picks its single
    /// live rooted location. A `FileLocation` names the row directly, so it is
    /// read once and checked in place: routing it back through `select_location`
    /// would re-read the same row to compare its `file_version_id` against a value
    /// taken from that row.
    /// The second value says why no operation can read the file: a scan found it gone or changed.
    async fn resolve_policy_file_source(
        &self,
        target: &voom_plan::TargetRef,
        operation_name: &str,
    ) -> Result<(PolicyFileSource, Option<String>), VoomError> {
        let mut gone = None;
        let location = match target {
            voom_plan::TargetRef::FileVersion { id }
                if has_no_live_location(&self.control_plane, *id).await? =>
            {
                let location = last_rooted_location(&self.control_plane, *id).await?;
                let (root, locator) = location.rooted_address()?;
                gone = Some(format!(
                    "the file {} in library root {root} is gone or has changed since this input \
                     set was made",
                    locator.as_str()
                ));
                location
            }
            voom_plan::TargetRef::FileVersion { id } => {
                select_location(&self.control_plane, *id, None).await?
            }
            voom_plan::TargetRef::FileLocation { id } => {
                let location = self
                    .control_plane
                    .identity()
                    .get_file_location(*id)
                    .await?
                    .ok_or_else(|| VoomError::NotFound(format!("file_location {id}")))?;
                require_live_rooted(&location)?;
                location
            }
            other => {
                return Err(VoomError::Config(format!(
                    "{operation_name} requires file_version or file_location target, got {other:?}"
                )));
            }
        };
        // Both arms have already rejected a non-rooted address, so this arm is
        // unreachable — propagated rather than expected, because that is an
        // argument about callers, not a type-level guarantee.
        let (storage_root_id, _) = location.rooted_address()?;
        let source = PolicyFileSource {
            file_version_id: location.file_version_id,
            storage_root_id,
            location_id: location.id,
        };
        Ok((source, gone))
    }
}

fn root_payload_result(result: Result<Value, BindingError>) -> Result<Value, VoomError> {
    result.map_err(|error| root_payload_error(&error))
}

fn root_payload_error(error: &BindingError) -> VoomError {
    VoomError::Config(format!("workflow root payload binding: {error}"))
}

pub(super) fn parse_payload(ticket: &Ticket) -> Result<WorkflowTicketPayload, VoomError> {
    WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone())
        .map_err(|e| VoomError::Config(format!("workflow ticket payload decode: {e}")))
}

fn ticket_kind(operation: OperationKind) -> Result<TicketOperation, VoomError> {
    TicketOperation::new(format!(
        "{WORKFLOW_OPERATION_NAMESPACE}{}",
        operation.as_str()
    ))
}

/// Reports whether `node` lists `parent_id` among its direct dependencies.
///
/// Only `depends_on` (node ids) is consulted. `depends_on_selected` holds
/// dependency-*group* names resolved through [`OperationNode::provides_selected`],
/// not node ids, and no policy plan currently emits selected dependencies; their
/// completion gating is therefore left undefined here rather than guessed.
pub(super) fn depends_on_node(node: &OperationNode, parent_id: &str) -> bool {
    node.depends_on().iter().any(|id| id == parent_id)
}

/// Reports whether every direct dependency of `node` has a succeeded ticket. A
/// join node is created only once all of its parents are present in `succeeded`,
/// so the last parent to finish triggers creation exactly once.
pub(super) fn all_dependencies_succeeded(
    node: &OperationNode,
    succeeded: &HashSet<String>,
) -> bool {
    node.depends_on()
        .iter()
        .all(|dependency| succeeded.contains(dependency))
}

#[cfg(test)]
#[path = "tickets_test.rs"]
mod tests;
