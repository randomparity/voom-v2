//! The single place an operation's canonical artifact access is decided.
//!
//! Rights are a property of the operation, never a renderer's choice: a renderer
//! free to pick a different rights set for the same operation would make the
//! evidence downstream consumers resolve non-deterministic, and no canonical-form
//! rule would catch it. Both the encode and the decode side of the payload gate
//! compare against this one function, so a persisted declaration is valid exactly
//! when it equals what this would have produced (ADR 0069).

use serde_json::Value;
use voom_core::{
    ArtifactAccessDeclaration, ArtifactAccessEntry, ArtifactAccessRight, ArtifactAccessTarget,
    FileLocationAccess, FileLocationId, OperationKind, StorageRootAccess, StorageRootId, VoomError,
};

use crate::workflow::plan::binding::media_dispatch::{self, DestinationRole};

/// The `rendered_payload` key carrying the root an output-producing ticket
/// writes. The gate reads it back, so the declaration it validates is bound to
/// the same value the renderer resolved (ADR 0147).
pub(crate) const DESTINATION_KEY: &str = "destination_storage_root_id";

/// The storage a ticket was rendered against.
///
/// Variants rather than one struct with an optional location: a single struct
/// with both fields required cannot express a root-addressed ticket without a
/// fabricated `file_location_id`, and a fabricated ID is a live reference to
/// somebody else's location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TicketStorageSource {
    /// A whole root. What a staged, not-yet-named output addresses.
    Root { storage_root_id: StorageRootId },
    /// A live location inside a root.
    Location {
        storage_root_id: StorageRootId,
        file_location_id: FileLocationId,
    },
    /// The finished file and its original, which `check_finished_file`, `score_quality` and
    /// `take_pictures` compare. The last two also read a held original, which has no location.
    Pair {
        finished: (StorageRootId, FileLocationId),
        original: (StorageRootId, Option<FileLocationId>),
    },
}

impl TicketStorageSource {
    pub(crate) const fn storage_root_id(self) -> StorageRootId {
        match self {
            Self::Root { storage_root_id }
            | Self::Location {
                storage_root_id, ..
            } => storage_root_id,
            Self::Pair { finished, .. } => finished.0,
        }
    }
}

/// The default root an operation's output lands in, or `None` for an
/// operation that writes nothing (ADR 0147).
///
/// Every output-producing ticket writes pre-promotion bytes: a backup into the
/// backup root, everything else into staging. Promotion onto the output root is
/// the control plane's own step, never one of these tickets.
pub(crate) const fn destination_role(operation: OperationKind) -> Option<DestinationRole> {
    match operation {
        OperationKind::BackUpFile => Some(media_dispatch::DestinationRole::Backup),
        OperationKind::Remux
        | OperationKind::TranscodeVideo
        | OperationKind::TranscodeAudio
        | OperationKind::ExtractAudio
        | OperationKind::EditTracks
        | OperationKind::CommitArtifact => Some(media_dispatch::DestinationRole::Staging),
        OperationKind::ScanLibrary
        | OperationKind::ProbeFile
        | OperationKind::HashFile
        | OperationKind::VerifyArtifact
        | OperationKind::CheckFinishedFile
        | OperationKind::DeleteArtifact
        | OperationKind::IdentifyMedia
        | OperationKind::ScoreQuality
        | OperationKind::TakePictures
        | OperationKind::SyncExternalSystem => None,
    }
}

/// Stamp `destination` into `rendered_payload` and declare against it.
///
/// The one entry point a renderer uses, so the payload key the gate reads back
/// and the write entry it compares can never come from different values.
///
/// # Errors
///
/// Returns [`VoomError::Config`] when `rendered_payload` is not an object or
/// [`declaration_for`] rejects the inputs.
pub(crate) fn declare(
    operation: OperationKind,
    source: Option<&TicketStorageSource>,
    destination: Option<StorageRootId>,
    rendered_payload: &mut Value,
) -> Result<Option<ArtifactAccessDeclaration>, VoomError> {
    if let Some(destination) = destination {
        let object = rendered_payload.as_object_mut().ok_or_else(|| {
            VoomError::Config(format!(
                "{} rendered payload must be a JSON object",
                operation.as_str()
            ))
        })?;
        object.insert(DESTINATION_KEY.to_owned(), Value::from(destination.0));
    }
    declaration_for(operation, source, destination)
}

/// The canonical declaration for an operation rendered against a source.
///
/// Total over `OperationKind` × source variant, except that only `check_finished_file`,
/// `score_quality` and `take_pictures` take a [`TicketStorageSource::Pair`], and only `score_quality`
/// also takes something else. The two non-byte-touching operations yield `Ok(None)`; a byte-touching
/// one reached with no source at all is a configuration error, because a ticket that opens bytes
/// without saying which is exactly what this change forbids.
///
/// # Errors
///
/// Returns [`VoomError::Config`] when `destination` is present for an operation
/// with no [`destination_role`] or absent for one with a role, when `operation`
/// is byte-touching and `source` is `None`, or when the constructed entries are
/// not canonical — which would be a defect in this function rather than in its
/// caller.
pub(crate) fn declaration_for(
    operation: OperationKind,
    source: Option<&TicketStorageSource>,
    destination: Option<StorageRootId>,
) -> Result<Option<ArtifactAccessDeclaration>, VoomError> {
    if destination.is_some() != destination_role(operation).is_some() {
        return Err(VoomError::Config(format!(
            "operation {} destination presence does not match its destination role",
            operation.as_str()
        )));
    }
    if !operation.is_byte_touching() {
        return Ok(None);
    }
    let Some(source) = source.copied() else {
        return Err(VoomError::Config(format!(
            "byte-touching operation {} requires a storage source",
            operation.as_str()
        )));
    };
    // Unreachable given the guard above, but propagated rather than panicked:
    // unreachability here is an argument about callers, not a type-level fact.
    let Some(entries) = entries_for(operation, source, destination) else {
        return Err(VoomError::Config(format!(
            "operation {} is byte-touching but has no canonical declaration",
            operation.as_str()
        )));
    };
    ArtifactAccessDeclaration::new(entries).map(Some)
}

fn entries_for(
    operation: OperationKind,
    source: TicketStorageSource,
    destination: Option<StorageRootId>,
) -> Option<Vec<ArtifactAccessEntry>> {
    use ArtifactAccessRight::{Delete, Read, Write};

    if let TicketStorageSource::Pair { finished, original } = source {
        match operation {
            OperationKind::ScoreQuality | OperationKind::TakePictures => {}
            OperationKind::CheckFinishedFile if original.1.is_some() => {}
            _ => return None,
        }
        let read = |root, location| entry(target(root, location), &[Read]);
        let mut entries = vec![
            read(finished.0, Some(finished.1)),
            read(original.0, original.1),
        ];
        entries.sort();
        return Some(entries);
    }
    let root = source.storage_root_id();
    // A scan enumerates a root by definition, so it projects a location source to
    // that location's root — the location is not what the scan addresses.
    let location = match (operation, source) {
        (OperationKind::ScanLibrary, _)
        | (_, TicketStorageSource::Root { .. } | TicketStorageSource::Pair { .. }) => None,
        (
            _,
            TicketStorageSource::Location {
                file_location_id, ..
            },
        ) => Some(file_location_id),
    };

    match operation {
        // Read-only against what it addresses.
        OperationKind::ScanLibrary
        | OperationKind::ProbeFile
        | OperationKind::HashFile
        | OperationKind::VerifyArtifact
        | OperationKind::ScoreQuality => Some(vec![entry(target(root, location), &[Read])]),
        // Reads a source and writes an output into the destination root. The
        // output has no location yet, so the write attaches to that root; a
        // root-addressed source in the same root collapses into one entry, which
        // is what keeps the declaration canonical.
        OperationKind::Remux
        | OperationKind::TranscodeVideo
        | OperationKind::TranscodeAudio
        | OperationKind::ExtractAudio
        | OperationKind::EditTracks
        | OperationKind::BackUpFile
        | OperationKind::CommitArtifact => {
            let destination = destination?;
            Some(match location {
                // storage_root sorts before file_location, so this is canonical
                // as constructed and needs no sort.
                Some(location) => vec![
                    entry(root_target(destination), &[Write]),
                    entry(location_target(root, location), &[Read]),
                ],
                None if destination == root => vec![entry(root_target(root), &[Read, Write])],
                None => {
                    let mut entries = vec![
                        entry(root_target(root), &[Read]),
                        entry(root_target(destination), &[Write]),
                    ];
                    entries.sort();
                    entries
                }
            })
        }
        OperationKind::DeleteArtifact => Some(vec![entry(target(root, location), &[Read, Delete])]),
        OperationKind::CheckFinishedFile
        | OperationKind::TakePictures
        | OperationKind::IdentifyMedia
        | OperationKind::SyncExternalSystem => None,
    }
}

fn target(root: StorageRootId, location: Option<FileLocationId>) -> ArtifactAccessTarget {
    location.map_or_else(
        || root_target(root),
        |location| location_target(root, location),
    )
}

const fn root_target(storage_root_id: StorageRootId) -> ArtifactAccessTarget {
    ArtifactAccessTarget::StorageRoot(StorageRootAccess { storage_root_id })
}

const fn location_target(
    storage_root_id: StorageRootId,
    file_location_id: FileLocationId,
) -> ArtifactAccessTarget {
    ArtifactAccessTarget::FileLocation(FileLocationAccess {
        storage_root_id,
        file_location_id,
    })
}

fn entry(target: ArtifactAccessTarget, rights: &[ArtifactAccessRight]) -> ArtifactAccessEntry {
    ArtifactAccessEntry {
        target,
        rights: rights.to_vec(),
    }
}

#[cfg(test)]
#[path = "access_declaration_test.rs"]
mod tests;
