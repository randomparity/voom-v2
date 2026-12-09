//! Owner-locality resolution for ready tickets.

use voom_store::StoreConn;

use crate::workflow::plan::artifact_access_resolution::{
    AccessResolution, AccessResolutionError, resolve_artifact_access,
};
use crate::workflow::plan::ticket_payload::{WorkflowTicketPayload, ticket_operation};
use sqlx::{Sqlite, Transaction};
use voom_core::{
    ArtifactAccessDeclaration, NodeId, VoomError,
    owner_access_evidence::{AccessReferenceReason, AccessRejectionEvidence},
};
use voom_store::repo::execution::tickets::Ticket;

/// A decodable node-local media-dispatch workflow ticket without a
/// `media_dispatch` envelope. An undecodable one is not legacy work: the
/// owner-local gate classifies it `Undecodable` and never admits it (#982).
pub(super) fn legacy_workflow_media_ticket(ticket: &Ticket) -> bool {
    if !matches!(ticket.kind.normalize(), voom_core::NormalizedTicketOperation::Known { kind, namespaced: true }
        if kind.is_node_local_media_dispatch())
    {
        return false;
    }
    WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone())
        .is_ok_and(|payload| payload.rendered_payload.get("media_dispatch").is_none())
}

/// What the owner-local gate proved about one ready ticket.
///
/// `Rejected` carries ready-to-persist rejection evidence: resolution
/// short-circuits at the first domain failure, so the evidence records exactly
/// that failing reference — reasons for references it never reached are never
/// invented (ADR 0071).
pub(super) enum TicketLocality {
    OwnerLocal(ArtifactAccessDeclaration, AccessResolution),
    Rejected {
        evidence: AccessRejectionEvidence,
        fingerprint: String,
    },
    NoDeclaration,
    /// A known namespaced workflow operation whose payload does not decode.
    Undecodable,
}

/// Prove a ready ticket's declared artifact access resolves to the acquiring
/// node as its single common owner, or produce stable locator-free rejection
/// evidence.
///
/// A ticket that is not a namespaced workflow operation, or whose decoded
/// payload carries no declaration, is not byte work this gate owns: payload
/// decoding enforces a declaration on every byte-touching operation. A
/// namespaced workflow ticket whose payload fails to decode proves nothing
/// about its owner, so it is `Undecodable` and never admitted; the local
/// executor settles it terminally. A `DatabaseError` from resolution is *not*
/// a rejection — it propagates and fails the acquire, because corruption is
/// never an eligibility result.
pub(super) async fn resolve_ticket_owner_locality_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    ticket: &Ticket,
    node_id: NodeId,
) -> Result<TicketLocality, VoomError> {
    let declaration =
        match WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone()) {
            Ok(payload) => payload.declared_artifact_access,
            Err(_) if ticket_operation(ticket.kind.as_str()).is_ok() => {
                return Ok(TicketLocality::Undecodable);
            }
            Err(_) => None,
        };
    let Some(declaration) = declaration else {
        return Ok(TicketLocality::NoDeclaration);
    };
    let node = i64::try_from(node_id.0)
        .map_err(|_| VoomError::Internal("acquiring node id exceeds i64".to_owned()))?;

    match resolve_artifact_access(&mut StoreConn::from_raw(tx), &declaration).await {
        Ok(resolution) if resolution.owner_node_id == node => {
            Ok(TicketLocality::OwnerLocal(declaration, resolution))
        }
        Ok(_resolution) => Ok(TicketLocality::Rejected {
            evidence: owner_mismatch_evidence(&declaration)?,
            fingerprint: declaration_fingerprint(&declaration),
        }),
        Err(failure) => match failure.error {
            // Corruption is a database error, never an eligibility result.
            AccessResolutionError::DatabaseError(message) => Err(VoomError::database(format!(
                "artifact access resolution: {message}"
            ))),
            domain_error => Ok(TicketLocality::Rejected {
                evidence: failure_evidence(&failure.target, &domain_error)?,
                fingerprint: declaration_fingerprint(&declaration),
            }),
        },
    }
}

/// Stable rejection evidence for the failing reference resolution reported.
pub(super) fn failure_evidence(
    target: &voom_core::ArtifactAccessTarget,
    error: &AccessResolutionError,
) -> Result<AccessRejectionEvidence, VoomError> {
    let reason = match error {
        AccessResolutionError::StorageRootNotFound { .. } => {
            AccessReferenceReason::StorageRootNotFound
        }
        AccessResolutionError::FileLocationNotFound { .. } => {
            AccessReferenceReason::FileLocationNotFound
        }
        AccessResolutionError::LocationRootInvalid { .. } => {
            AccessReferenceReason::LocationRootInvalid
        }
        AccessResolutionError::InvalidRootState { .. } => AccessReferenceReason::InvalidRootState,
        AccessResolutionError::InvalidRootEpoch { .. } => AccessReferenceReason::InvalidRootEpoch,
        AccessResolutionError::InvalidLocationState { .. } => {
            AccessReferenceReason::InvalidLocationState
        }
        AccessResolutionError::MixedOwner { .. } => AccessReferenceReason::MixedOwner,
        AccessResolutionError::NoActiveIncarnation { .. } => {
            AccessReferenceReason::NoActiveIncarnation
        }
        // The gate never routes database errors here.
        AccessResolutionError::DatabaseError(message) => {
            return Err(VoomError::database(format!(
                "artifact access resolution: {message}"
            )));
        }
    };
    AccessRejectionEvidence::new(vec![
        voom_core::owner_access_evidence::AccessReferenceRejection {
            target: target.clone(),
            reason,
        },
    ])
    .map_err(|err| VoomError::Internal(format!("rejection evidence rejected: {err}")))
}

/// Rejection evidence when resolution succeeded but its common owner is not
/// the acquiring node.
pub(super) fn owner_mismatch_evidence(
    declaration: &voom_core::ArtifactAccessDeclaration,
) -> Result<AccessRejectionEvidence, VoomError> {
    AccessRejectionEvidence::new(vec![
        voom_core::owner_access_evidence::AccessReferenceRejection {
            target: declaration.entries()[0].target.clone(),
            reason: AccessReferenceReason::OwnerMismatch,
        },
    ])
    .map_err(|err| VoomError::Internal(format!("rejection evidence rejected: {err}")))
}

/// Canonical locality fingerprint for a suppression key: the compact JSON of
/// the declaration alone. A failed resolution produced no trustworthy epochs,
/// so only the locality claim is hashed.
pub(super) fn declaration_fingerprint(
    declaration: &voom_core::ArtifactAccessDeclaration,
) -> String {
    serde_json::to_string(declaration).unwrap_or_else(|_| "opaque".to_owned())
}
