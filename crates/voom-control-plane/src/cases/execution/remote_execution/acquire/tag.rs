//! The conversion tag, added when a job is handed out (ADR 0168).

use serde_json::Value;
use voom_core::{FileVersionId, NormalizedTicketOperation, OperationKind, VoomError};
use voom_store::StoreTx;
use voom_store::repo::execution::tickets::Ticket;
use voom_worker_protocol::ConversionTag;
use voom_worker_protocol::conversion_tag::CONVERSION_TAG_KEY;

use crate::ControlPlane;

impl ControlPlane {
    /// Only the dispatch carries the tag. The stored ticket stays as planned.
    pub(super) async fn add_conversion_tag_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: &Ticket,
        dispatch_payload: &mut Value,
    ) -> Result<(), VoomError> {
        let converts = matches!(
            ticket.kind.normalize(),
            NormalizedTicketOperation::Known {
                kind: OperationKind::Remux
                    | OperationKind::TranscodeVideo
                    | OperationKind::TranscodeAudio
                    | OperationKind::ExtractAudio,
                ..
            }
        );
        if !converts
            || dispatch_payload
                .pointer("/rendered_payload/media_dispatch")
                .is_none()
        {
            return Ok(());
        }
        let decisions = self.policy_decisions();
        let policy = match ticket.job_id {
            Some(job_id) => decisions.job_policy_label_in_tx(tx, job_id).await?,
            None => None,
        };
        let source = dispatch_payload
            .pointer("/rendered_payload/source_file_version_id")
            .and_then(Value::as_u64)
            .map(FileVersionId);
        let source_encoder = match source {
            Some(source) => decisions.source_encoder_in_tx(tx, source).await?,
            None => None,
        };
        let tag = serde_json::to_value(ConversionTag {
            policy,
            record: ticket.id.0,
            source_encoder,
        })
        .map_err(|error| VoomError::Internal(format!("serialize conversion tag: {error}")))?;
        dispatch_payload[CONVERSION_TAG_KEY] = tag;
        Ok(())
    }
}
