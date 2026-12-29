use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use voom_core::{
    ArtifactAccessDeclaration, FileLocationId, NormalizedTicketOperation, OperationKind,
    StorageRootId, TicketOperation,
};

use crate::workflow::execution::timing::EffectiveTiming;
use crate::workflow::plan::access_declaration::{
    DESTINATION_KEY, TicketStorageSource, declaration_for, declare, destination_role,
};
use crate::workflow::plan::binding::insert_storage_source;
use crate::workflow::plan::envelope::parent_envelope_output;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowTicketPayload {
    pub workflow_id: String,
    pub plan_id: String,
    pub node_id: String,
    pub branch_id: String,
    pub operation: OperationKind,
    pub rendered_payload: Value,
    pub timing: EffectiveTiming,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<Value>,
    /// What this ticket intends to open. Required for a byte-touching operation
    /// and forbidden for every other, enforced identically on encode and decode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_artifact_access: Option<ArtifactAccessDeclaration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowTicketPayloadError {
    detail: String,
}

impl WorkflowTicketPayload {
    /// A payload for tests, valid for its operation.
    ///
    /// A byte-touching operation gets the fixture source stamped into
    /// `rendered_payload` and the matching canonical declaration, so callers
    /// testing something other than the access gate do not have to construct one.
    /// An output-producing one also gets a destination: the caller's own
    /// `destination_storage_root_id`, else its envelope's output root, else the
    /// source root.
    #[must_use]
    pub fn new_for_test(
        workflow_id: &str,
        plan_id: &str,
        node_id: &str,
        branch_id: &str,
        operation: OperationKind,
        rendered_payload: Value,
    ) -> Self {
        let timing = EffectiveTiming::for_test(25, 10);
        let mut rendered_payload = rendered_payload;
        let mut declared_artifact_access = None;
        let envelope_root = parent_envelope_output(&rendered_payload).map(|(root, _)| root.0);
        if operation.is_byte_touching()
            && let Some(object) = rendered_payload.as_object_mut()
        {
            // Respect a source the caller already put in the payload; several
            // fixtures pass real seeded ids and would break if these overwrote
            // them. Otherwise supply a placeholder so the payload is valid.
            let root = object
                .get("source_storage_root_id")
                .and_then(Value::as_u64)
                .unwrap_or(3);
            let location = object
                .get("source_location_id")
                .and_then(Value::as_u64)
                .unwrap_or(7);
            object.insert("source_storage_root_id".to_owned(), json!(root));
            object.insert("source_location_id".to_owned(), json!(location));
            let destination = destination_role(operation).map(|_| {
                StorageRootId(
                    object
                        .get(DESTINATION_KEY)
                        .and_then(Value::as_u64)
                        .or(envelope_root)
                        .unwrap_or(root),
                )
            });
            let mut source = TicketStorageSource::Location {
                storage_root_id: StorageRootId(root),
                file_location_id: FileLocationId(location),
            };
            if operation == OperationKind::CheckFinishedFile {
                source = TicketStorageSource::Pair {
                    finished: (StorageRootId(root), FileLocationId(location)),
                    original: (StorageRootId(root), Some(FileLocationId(location + 1))),
                };
                insert_storage_source(object, &source);
            }
            let original_root = object
                .get("original_storage_root_id")
                .and_then(Value::as_u64);
            if operation == OperationKind::ScoreQuality
                && let Some(original_root) = original_root
            {
                source = TicketStorageSource::Pair {
                    finished: (StorageRootId(root), FileLocationId(location)),
                    original: (StorageRootId(original_root), None),
                };
            }
            declared_artifact_access =
                declare(operation, Some(&source), destination, &mut rendered_payload)
                    .ok()
                    .flatten();
        }
        Self {
            workflow_id: workflow_id.to_owned(),
            plan_id: plan_id.to_owned(),
            node_id: node_id.to_owned(),
            branch_id: branch_id.to_owned(),
            operation,
            rendered_payload,
            timing,
            source_file: None,
            declared_artifact_access,
        }
    }

    pub fn to_ticket_payload(&self) -> Result<Value, WorkflowTicketPayloadError> {
        self.validate_artifact_access()?;
        let mut value = serde_json::to_value(self).map_err(|e| {
            WorkflowTicketPayloadError::new(format!("workflow ticket payload encode: {e}"))
        })?;
        let operation = self.operation.as_str();
        let Some(rendered_payload) = value
            .get_mut("rendered_payload")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return Err(WorkflowTicketPayloadError::new(
                "rendered_payload must be a JSON object",
            ));
        };
        match rendered_payload.get("operation").and_then(Value::as_str) {
            Some(rendered_operation) if rendered_operation == operation => {}
            Some(rendered_operation) => {
                let rendered_operation = parse_operation_name(rendered_operation)?;
                return Err(operation_mismatch(
                    "rendered_payload.operation",
                    rendered_operation,
                    self.operation,
                ));
            }
            None => {
                rendered_payload.insert("operation".to_owned(), json!(operation));
            }
        }
        Ok(value)
    }

    pub fn parse_ticket(
        ticket_kind: &str,
        payload: Value,
    ) -> Result<Self, WorkflowTicketPayloadError> {
        let ticket_operation = ticket_operation(ticket_kind)?;
        let parsed: Self = serde_json::from_value(payload).map_err(|e| {
            WorkflowTicketPayloadError::new(format!("workflow ticket payload decode: {e}"))
        })?;
        if ticket_operation != parsed.operation {
            return Err(operation_mismatch(
                "ticket kind suffix",
                ticket_operation,
                parsed.operation,
            ));
        }

        let rendered_operation = parsed
            .rendered_payload
            .get("operation")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                WorkflowTicketPayloadError::new("rendered_payload.operation is required")
            })?;
        let rendered_operation = parse_operation_name(rendered_operation)?;
        if rendered_operation != parsed.operation {
            return Err(operation_mismatch(
                "rendered_payload.operation",
                rendered_operation,
                parsed.operation,
            ));
        }
        parsed.validate_artifact_access()?;

        Ok(parsed)
    }

    /// The one contract binding writers and readers of a ticket's access claim.
    ///
    /// The persisted writer is untrusted, so this is an equality check against
    /// [`declaration_for`], not a shape check: a shape check would bind targets
    /// alone, letting a corrupted row give a `probe_file` ticket `read, write,
    /// delete` on its source and pass every canonical-form rule.
    ///
    /// The root and location are read from `rendered_payload`, never back out of
    /// the declaration being validated — taking them from the declaration's own
    /// entries would make the check circular, and a corrupted row could then name
    /// any root and pass.
    fn validate_artifact_access(&self) -> Result<(), WorkflowTicketPayloadError> {
        let operation = self.operation.as_str();
        let destination = self.rendered_destination()?;
        if !self.operation.is_byte_touching() {
            if destination.is_some() {
                return Err(WorkflowTicketPayloadError::new(format!(
                    "operation {operation} is not byte-touching and must not carry \
                     rendered_payload.{DESTINATION_KEY}"
                )));
            }
            return if self.declared_artifact_access.is_some() {
                Err(WorkflowTicketPayloadError::new(format!(
                    "operation {operation} is not byte-touching and must not declare artifact access"
                )))
            } else {
                Ok(())
            };
        }
        let Some(declared) = self.declared_artifact_access.as_ref() else {
            return Err(WorkflowTicketPayloadError::new(format!(
                "operation {operation} is byte-touching and requires declared_artifact_access"
            )));
        };

        let source = self.rendered_source()?;

        // The envelope is what the agent actually writes into; a key that
        // disagrees with it would make the declaration name the wrong root while
        // every other rule here passes.
        if let Some((envelope_root, _)) = parent_envelope_output(&self.rendered_payload)
            && Some(envelope_root) != destination
        {
            return Err(WorkflowTicketPayloadError::new(format!(
                "rendered_payload.{DESTINATION_KEY} does not match the media_dispatch output \
                 root for {operation}"
            )));
        }
        let expected =
            declaration_for(self.operation, Some(&source), destination).map_err(|error| {
                WorkflowTicketPayloadError::new(format!(
                    "canonical declaration for {operation}: {error}"
                ))
            })?;
        if expected.as_ref() == Some(declared) {
            Ok(())
        } else {
            Err(WorkflowTicketPayloadError::new(format!(
                "declared_artifact_access does not match the canonical declaration for {operation}"
            )))
        }
    }

    /// The destination the renderer stamped. Present-but-unreadable is rejected
    /// for the same reason as a malformed `source_location_id`: read as absent it
    /// would select a different, still-legitimate declaration shape.
    fn rendered_destination(&self) -> Result<Option<StorageRootId>, WorkflowTicketPayloadError> {
        self.rendered_payload
            .get(DESTINATION_KEY)
            .map(|raw| {
                raw.as_u64()
                    .filter(|id| *id != 0)
                    .map(StorageRootId)
                    .ok_or_else(|| {
                        WorkflowTicketPayloadError::new(format!(
                            "rendered_payload.{DESTINATION_KEY} must be a non-zero integer"
                        ))
                    })
            })
            .transpose()
    }

    /// The source the payload itself names.
    fn rendered_source(&self) -> Result<TicketStorageSource, WorkflowTicketPayloadError> {
        let storage_root_id = self.rendered_root("source_storage_root_id")?;
        let location = self.rendered_location("source_location_id")?;
        // A score without a dispatch is from the default plan, which names one file.
        let reads_held = matches!(
            self.operation,
            OperationKind::ScoreQuality | OperationKind::TakePictures
        );
        let is_pair = matches!(
            self.operation,
            OperationKind::CheckFinishedFile | OperationKind::TakePictures
        ) || self.operation == OperationKind::ScoreQuality
            && (self
                .rendered_payload
                .get("original_storage_root_id")
                .is_some()
                || self.rendered_payload.get("media_dispatch").is_some());
        if is_pair {
            let original_root = self.rendered_root("original_storage_root_id")?;
            let original = self.rendered_location("original_location_id")?;
            let missing = |field: &str| {
                WorkflowTicketPayloadError::new(format!(
                    "{} requires rendered_payload.{field}",
                    self.operation.as_str()
                ))
            };
            let location = location.ok_or_else(|| missing("source_location_id"))?;
            // A held original has no location.
            if original.is_none() && !reads_held {
                return Err(missing("original_location_id"));
            }
            return Ok(TicketStorageSource::Pair {
                finished: (storage_root_id, location),
                original: (original_root, original),
            });
        }
        // Absent means the ticket addresses its root.
        Ok(match location {
            None => TicketStorageSource::Root { storage_root_id },
            Some(file_location_id) => TicketStorageSource::Location {
                storage_root_id,
                file_location_id,
            },
        })
    }

    fn rendered_root(&self, field: &str) -> Result<StorageRootId, WorkflowTicketPayloadError> {
        self.rendered_payload
            .get(field)
            .and_then(Value::as_u64)
            .filter(|id| *id != 0)
            .map(StorageRootId)
            .ok_or_else(|| {
                WorkflowTicketPayloadError::new(format!(
                    "byte-touching payload for {} requires a non-zero rendered_payload.{field}",
                    self.operation.as_str()
                ))
            })
    }

    /// Present-but-unreadable is rejected rather than read as absent: a string, float, or
    /// negative id would otherwise fall through to the whole-root shape, which is a legitimate
    /// declaration for the operation and so passes every remaining rule.
    fn rendered_location(
        &self,
        field: &str,
    ) -> Result<Option<FileLocationId>, WorkflowTicketPayloadError> {
        let Some(raw) = self.rendered_payload.get(field) else {
            return Ok(None);
        };
        let location = raw.as_u64().filter(|id| *id != 0).ok_or_else(|| {
            WorkflowTicketPayloadError::new(format!(
                "rendered_payload.{field} must be a non-zero integer"
            ))
        })?;
        Ok(Some(FileLocationId(location)))
    }
}

impl WorkflowTicketPayloadError {
    fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for WorkflowTicketPayloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for WorkflowTicketPayloadError {}

/// The operation a workflow ticket kind names.
///
/// Only the namespaced encoding of a known operation is accepted. A bare
/// `probe_file` is rejected even though it normalizes to a known operation:
/// admitting it would give the kind field a second accepted encoding, which is
/// exactly what this change forbids for the declaration body.
pub(crate) fn ticket_operation(
    ticket_kind: &str,
) -> Result<OperationKind, WorkflowTicketPayloadError> {
    let token = TicketOperation::new(ticket_kind).map_err(|error| {
        WorkflowTicketPayloadError::new(format!("workflow ticket kind `{ticket_kind}`: {error}"))
    })?;
    match token.normalize() {
        NormalizedTicketOperation::Known {
            kind,
            namespaced: true,
        } => Ok(kind),
        NormalizedTicketOperation::Known {
            namespaced: false, ..
        }
        | NormalizedTicketOperation::CustomLocal(_)
        | NormalizedTicketOperation::UnknownNamespaced(_) => {
            Err(WorkflowTicketPayloadError::new(format!(
                "workflow ticket kind `{ticket_kind}` must be a known operation inside \
                 synthetic.workflow.operation."
            )))
        }
    }
}

fn parse_operation_name(operation: &str) -> Result<OperationKind, WorkflowTicketPayloadError> {
    serde_json::from_value(Value::String(operation.to_owned())).map_err(|e| {
        WorkflowTicketPayloadError::new(format!("unknown workflow operation `{operation}`: {e}"))
    })
}

fn operation_mismatch(
    source: &str,
    source_operation: OperationKind,
    payload_operation: OperationKind,
) -> WorkflowTicketPayloadError {
    WorkflowTicketPayloadError::new(format!(
        "operation mismatch: {source} `{}` does not match payload operation `{}`",
        source_operation.as_str(),
        payload_operation.as_str()
    ))
}

#[cfg(test)]
#[path = "ticket_payload_test.rs"]
mod tests;
