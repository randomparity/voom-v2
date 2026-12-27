//! Shared source-selection protocol for media operations.
//!
//! Operation modules keep thin wrappers so call sites retain domain names while
//! local-path, snapshot, and canonicalization invariants stay in one place.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use voom_store::StoreTx;

use voom_core::{FileLocationId, FileVersionId, ProviderRelativeLocator, StorageRootId, VoomError};
use voom_store::repo::library::library_roots::{EffectiveLibraryRoot, LibraryRoot};
use voom_store::repo::media::identity::{FileLocation, FileLocationAddress};

use crate::ControlPlane;
use crate::artifact::fs::{
    canonical_existing_file_no_symlink, canonical_new_leaf_no_symlink,
    canonical_promotion_leaf_no_symlink, reject_symlink_components,
};
use crate::workflow::plan::binding::media_dispatch::DestinationRole;
use crate::workflow::plan::envelope::destination_root_in_tx;

#[derive(Debug, Clone)]
pub(crate) struct SelectedSource {
    pub(crate) location: FileLocation,
    pub(crate) canonical_path: PathBuf,
}

pub(crate) async fn select_local_source(
    cp: &ControlPlane,
    operation_label: &'static str,
    file_version_id: FileVersionId,
    source_location_id: Option<FileLocationId>,
) -> Result<SelectedSource, VoomError> {
    let location = select_location(cp, file_version_id, source_location_id).await?;
    let canonical_path = resolve_rooted_existing_path(cp, operation_label, &location).await?;
    Ok(SelectedSource {
        location,
        canonical_path,
    })
}

/// Resolve a file version to exactly one live rooted location, failing closed on
/// zero or several.
///
/// The byte-free half of `select_local_source`: it reads identity rows and does
/// not canonicalize, stat, or open anything, which is what makes it reusable on
/// the declaration path.
pub(crate) async fn select_location(
    cp: &ControlPlane,
    file_version_id: FileVersionId,
    source_location_id: Option<FileLocationId>,
) -> Result<FileLocation, VoomError> {
    if let Some(id) = source_location_id {
        let location = cp
            .identity()
            .get_file_location(id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("file_location {id}")))?;
        require_live_rooted_location(&location, file_version_id)?;
        return Ok(location);
    }
    let rooted_locations = cp
        .identity()
        .list_live_file_locations_by_version(file_version_id)
        .await?
        .into_iter()
        .filter(|location| matches!(location.address, FileLocationAddress::Rooted { .. }))
        .collect::<Vec<_>>();
    single_live_rooted(file_version_id, rooted_locations)
}

/// Where a file version was last, for one whose file is gone or changed.
pub(crate) async fn last_rooted_location(
    cp: &ControlPlane,
    file_version_id: FileVersionId,
) -> Result<FileLocation, VoomError> {
    cp.identity()
        .list_file_locations_by_version(file_version_id)
        .await?
        .into_iter()
        .rfind(|location| matches!(location.address, FileLocationAddress::Rooted { .. }))
        .ok_or_else(|| {
            VoomError::NotFound(format!(
                "file_version {file_version_id} never had a rooted location"
            ))
        })
}

/// Whether a scan found the file of this version gone or changed.
pub(crate) async fn has_no_live_location(
    cp: &ControlPlane,
    file_version_id: FileVersionId,
) -> Result<bool, VoomError> {
    Ok(cp
        .identity()
        .list_live_file_locations_by_version(file_version_id)
        .await?
        .is_empty())
}

/// [`select_location`] on the caller's transaction, without an explicit
/// location id. Commit preparation needs it: inside commit recovery the same
/// transaction has just retired the aborted attempt's staging location, and a
/// pool read cannot see that uncommitted retirement.
pub(crate) async fn select_location_in_tx(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    file_version_id: FileVersionId,
) -> Result<FileLocation, VoomError> {
    let mut rooted_locations = Vec::new();
    for id in cp
        .identity()
        .list_live_file_locations_by_version_in_tx(tx, file_version_id)
        .await?
    {
        let location = cp
            .identity()
            .get_file_location_in_tx(tx, id)
            .await?
            .ok_or_else(|| {
                VoomError::database(format!(
                    "live file_location {id} vanished in its transaction"
                ))
            })?;
        if matches!(location.address, FileLocationAddress::Rooted { .. }) {
            rooted_locations.push(location);
        }
    }
    single_live_rooted(file_version_id, rooted_locations)
}

/// Exactly one live rooted location, failing closed on zero or several.
pub(crate) fn single_live_rooted<T>(
    file_version_id: FileVersionId,
    rooted_locations: Vec<T>,
) -> Result<T, VoomError> {
    let mut locations = rooted_locations.into_iter();
    match (locations.next(), locations.next()) {
        (Some(location), None) => Ok(location),
        (None, _) => Err(VoomError::Config(format!(
            "file_version {file_version_id} has no live rooted source locations"
        ))),
        (Some(_), Some(_)) => Err(VoomError::Config(format!(
            "file_version {file_version_id} has multiple live rooted source locations"
        ))),
    }
}

fn require_live_rooted_location(
    location: &FileLocation,
    file_version_id: FileVersionId,
) -> Result<(), VoomError> {
    if location.file_version_id != file_version_id {
        return Err(VoomError::Config(format!(
            "file_location {} belongs to file_version {}, expected {file_version_id}",
            location.id, location.file_version_id
        )));
    }
    require_live_rooted(location)
}

/// The half of [`require_live_rooted_location`] that asks only about the row
/// itself: is it live, and does it have a rooted address.
///
/// Split out for the caller that already holds the row it looked up by id. There
/// the ownership check above compares the row's `file_version_id` against a value
/// read out of that same row, so it can never fire — and reaching it costs a
/// second read of a row already in hand.
pub(crate) fn require_live_rooted(location: &FileLocation) -> Result<(), VoomError> {
    if location.retired_at.is_some() {
        return Err(VoomError::NotFound(format!(
            "file_location {} is retired",
            location.id
        )));
    }
    if !matches!(location.address, FileLocationAddress::Rooted { .. }) {
        return Err(VoomError::Config(format!(
            "file_location {} must have a rooted address",
            location.id
        )));
    }
    Ok(())
}

pub(crate) async fn resolve_rooted_existing_path(
    cp: &ControlPlane,
    operation_label: &'static str,
    location: &FileLocation,
) -> Result<PathBuf, VoomError> {
    let (storage_root_id, relative_locator) = location.rooted_address()?;
    resolve_root_relative_existing_path(cp, operation_label, storage_root_id, relative_locator)
        .await
}

/// The path of a workflow input, for the layout of its output. Only a file that a scan
/// found gone may be missing: it must not stop the work on the other files.
pub(crate) async fn resolve_workflow_source_path(
    cp: &ControlPlane,
    location: &FileLocation,
) -> Result<PathBuf, VoomError> {
    let label = "workflow source";
    match resolve_rooted_existing_path(cp, label, location).await {
        Err(_) if location.retired_at.is_some() => {
            let (root, locator) = location.rooted_address()?;
            let root = require_local_root_path(cp, label, root).await?;
            Ok(root.join(locator.as_str()))
        }
        found => found,
    }
}

pub(crate) async fn resolve_root_relative_existing_path(
    cp: &ControlPlane,
    operation_label: &'static str,
    storage_root_id: StorageRootId,
    relative_locator: &ProviderRelativeLocator,
) -> Result<PathBuf, VoomError> {
    let root_path = require_local_root_path(cp, operation_label, storage_root_id).await?;
    let path = root_path.join(relative_locator.as_str());
    match tokio::fs::symlink_metadata(&path).await {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(VoomError::ArtifactUnavailable(format!(
                "{operation_label} source artifact unavailable: {}: {err}",
                path.display()
            )));
        }
        Err(err) => {
            return Err(VoomError::ArtifactUnavailable(format!(
                "cannot inspect {operation_label} source artifact {}: {err}",
                path.display()
            )));
        }
    }
    let canonical = canonical_existing_file_no_symlink(&path)
        .await
        .map_err(|err| match err {
            VoomError::Config(message)
                if message.contains("artifact path must exist")
                    || message.contains("cannot canonicalize artifact path") =>
            {
                VoomError::ArtifactUnavailable(message)
            }
            other => other,
        })?;
    require_contained(operation_label, storage_root_id, &root_path, &canonical)?;
    Ok(canonical)
}

/// Promotion alone can resolve an absent leaf, so historical publication can be
/// verified at its destination. Other source consumers still require live bytes.
pub(crate) async fn resolve_root_relative_promotion_path(
    cp: &ControlPlane,
    operation_label: &'static str,
    storage_root_id: StorageRootId,
    relative_locator: &ProviderRelativeLocator,
) -> Result<PathBuf, VoomError> {
    let root_path = require_local_root_path(cp, operation_label, storage_root_id).await?;
    let source = root_path.join(relative_locator.as_str());
    if let Err(error) = tokio::fs::symlink_metadata(&source).await
        && error.kind() != ErrorKind::NotFound
    {
        return Err(VoomError::ArtifactUnavailable(format!(
            "cannot inspect {operation_label} source artifact {}: {error}",
            source.display()
        )));
    }
    let path = canonical_promotion_leaf_no_symlink(source).await?;
    require_contained(operation_label, storage_root_id, &root_path, &path)?;
    Ok(path)
}

/// Read immutable rooted commit evidence in the same canonical coordinates as
/// working directories. The old display path may retain a configured root alias.
pub(crate) async fn resolve_original_promotion_path(
    cp: &ControlPlane,
    record: &voom_store::repo::media::artifacts::ArtifactCommitRecord,
) -> Result<PathBuf, VoomError> {
    let invalid = || {
        VoomError::database(format!(
            "commit record {} has invalid original promotion evidence",
            record.id
        ))
    };
    let rooted = record
        .report
        .get("rooted_target")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(invalid)?;
    if rooted.len() != 2 {
        return Err(invalid());
    }
    let root_id = rooted
        .get("storage_root_id")
        .and_then(serde_json::Value::as_u64)
        .filter(|id| *id > 0 && *id <= i64::MAX.unsigned_abs())
        .ok_or_else(invalid)?;
    let locator = rooted
        .get("provider_relative_locator")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(invalid)?;
    let locator = ProviderRelativeLocator::parse_database(
        "artifact_commit_records.report.rooted_target.provider_relative_locator",
        locator,
    )?;
    let root_id = StorageRootId(root_id);
    let root = library_root(cp, root_id)
        .await
        .map_err(|error| match error {
            VoomError::NotFound(_) => invalid(),
            other => other,
        })?;
    let canonical = require_local_root_path(cp, "workflow original promotion", root_id).await?;
    let original = std::path::absolute(&record.target_path).map_err(|_| invalid())?;
    let configured = std::path::absolute(Path::new(root.provider_locator.as_str()))
        .map_err(|_| invalid())?
        .join(locator.as_str());
    let anchored = canonical.join(locator.as_str());
    let original = normalize_promotion_path(&original);
    if original != normalize_promotion_path(&configured) && original != anchored {
        return Err(invalid());
    }
    require_contained(
        "workflow original promotion",
        root_id,
        &canonical,
        &anchored,
    )?;
    Ok(anchored)
}

/// Resolve a pre-promotion commit target inside the staging root that
/// `destination_root` resolves for the source root (ADR 0097).
///
/// The commit address is scratch awaiting promotion, so it is contained by the
/// registered staging root, never by an output root; an unconfigured staging
/// default fails closed.
pub(crate) async fn resolve_pre_promotion_target(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    operation_label: &'static str,
    source_storage_root_id: StorageRootId,
    requested_target: &std::path::Path,
) -> Result<(StorageRootId, ProviderRelativeLocator, PathBuf), VoomError> {
    let source = cp
        .libraries()
        .get_library_root_in_tx(tx, source_storage_root_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("storage root {source_storage_root_id}")))?;
    let staging_root_id =
        destination_root_in_tx(cp, tx, DestinationRole::Staging, source_storage_root_id).await?;
    let staging = cp
        .libraries()
        .effective_library_root_in_tx(tx, staging_root_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("storage root {staging_root_id}")))?;
    resolve_target_in_root(
        cp,
        operation_label,
        DestinationRole::Staging,
        &source,
        &staging,
        requested_target,
        false,
    )
    .await
}

/// Resolve a durable output target inside the `default_output_root_id` of
/// `storage_root_id` itself (ADR 0097).
///
/// There is no fallback to `storage_root_id`: an unconfigured output default
/// fails closed with the command that configures one. Only new publication may
/// create parents; historical probes resolve missing candidates without writes.
pub(crate) async fn resolve_output_target(
    cp: &ControlPlane,
    operation_label: &'static str,
    storage_root_id: StorageRootId,
    requested_target: &std::path::Path,
    create_parents: bool,
) -> Result<(StorageRootId, ProviderRelativeLocator, PathBuf), VoomError> {
    let root = library_root(cp, storage_root_id).await?;
    let output_root_id = root.default_output_root_id.ok_or_else(|| {
        VoomError::Config(format!(
            "{operation_label}: storage root {storage_root_id} has no default output root; \
             configure one with `voom library root update --root-id {storage_root_id} \
             --output-root <id>`"
        ))
    })?;
    let output = cp
        .effective_library_root(output_root_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("storage root {output_root_id}")))?;
    resolve_target_in_root(
        cp,
        operation_label,
        DestinationRole::Output,
        &root,
        &output,
        requested_target,
        create_parents,
    )
    .await
}

async fn resolve_target_in_root(
    cp: &ControlPlane,
    operation_label: &'static str,
    role: DestinationRole,
    naming: &LibraryRoot,
    target: &EffectiveLibraryRoot,
    requested_target: &std::path::Path,
    create_parents: bool,
) -> Result<(StorageRootId, ProviderRelativeLocator, PathBuf), VoomError> {
    let target_storage_root_id = target.root.id;
    if target.root.library_id != naming.library_id {
        return Err(VoomError::database(format!(
            "storage root {} default {} root {target_storage_root_id} \
             belongs to library {}, expected {}",
            naming.id,
            role.as_str(),
            target.root.library_id,
            naming.library_id
        )));
    }
    let root_path = require_effective_local_root_path(cp, operation_label, target).await?;
    let canonical_target = if role == DestinationRole::Output {
        prepare_promotion_target(
            operation_label,
            target_storage_root_id,
            &root_path,
            Path::new(target.root.provider_locator.as_str()),
            requested_target,
            create_parents,
        )
        .await?
    } else {
        canonical_new_leaf_no_symlink(requested_target).await?
    };
    let locator = rooted_target_locator(
        operation_label,
        target_storage_root_id,
        &root_path,
        &canonical_target,
    )?;
    Ok((target_storage_root_id, locator, canonical_target))
}

/// Validate the raw rooted directory before creating parents or erasing aliases.
async fn prepare_promotion_target(
    operation_label: &'static str,
    storage_root_id: StorageRootId,
    root: &Path,
    configured_root: &Path,
    requested: &Path,
    create_parents: bool,
) -> Result<PathBuf, VoomError> {
    let absolute = std::path::absolute(requested).map_err(|error| {
        VoomError::Config(format!(
            "resolve promotion target {}: {error}",
            requested.display()
        ))
    })?;
    let configured_root = std::path::absolute(configured_root).map_err(|error| {
        VoomError::Config(format!("resolve configured promotion root: {error}"))
    })?;
    let normalized_root = normalize_promotion_path(&configured_root);
    // The literal configured spelling is already trusted. A normalized spelling
    // is only an alternate prefix after proving it resolves to that same root.
    let anchored = if let Ok(relative) = absolute.strip_prefix(&configured_root) {
        root.join(relative)
    } else if normalized_root != configured_root
        && let Ok(relative) = absolute.strip_prefix(&normalized_root)
        && tokio::fs::canonicalize(&normalized_root)
            .await
            .ok()
            .as_deref()
            == Some(root)
    {
        root.join(relative)
    } else {
        absolute
    };
    reject_symlink_components(&anchored).await?;
    let normalized = normalize_promotion_path(&anchored);
    rooted_target_locator(operation_label, storage_root_id, root, &normalized)?;
    reject_symlink_components(&normalized).await?;
    if create_parents {
        let parent = normalized
            .parent()
            .ok_or_else(|| VoomError::Config("promotion target has no parent".to_owned()))?;
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            VoomError::Config(format!(
                "create promotion output directory {}: {error}",
                parent.display()
            ))
        })?;
    } else {
        match tokio::fs::symlink_metadata(&normalized).await {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(normalized),
            Err(error) => {
                return Err(VoomError::ArtifactUnavailable(format!(
                    "cannot inspect historical promotion target {}: {error}",
                    normalized.display()
                )));
            }
        }
    }
    canonical_promotion_leaf_no_symlink(normalized).await
}

fn normalize_promotion_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

async fn library_root(
    cp: &ControlPlane,
    storage_root_id: StorageRootId,
) -> Result<LibraryRoot, VoomError> {
    cp.libraries()
        .get_library_root(storage_root_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("storage root {storage_root_id}")))
}

fn rooted_target_locator(
    operation_label: &'static str,
    target_storage_root_id: StorageRootId,
    root_path: &Path,
    canonical_target: &Path,
) -> Result<ProviderRelativeLocator, VoomError> {
    require_contained(
        operation_label,
        target_storage_root_id,
        root_path,
        canonical_target,
    )?;
    let relative = canonical_target.strip_prefix(root_path).map_err(|_| {
        VoomError::Config(format!(
            "{operation_label} target escaped storage root {target_storage_root_id}"
        ))
    })?;
    let relative = relative.to_str().ok_or_else(|| {
        VoomError::Config(format!(
            "{operation_label} target is not valid UTF-8: {}",
            canonical_target.display()
        ))
    })?;
    ProviderRelativeLocator::new(relative.to_owned())
}

async fn require_local_root_path(
    cp: &ControlPlane,
    operation_label: &'static str,
    storage_root_id: StorageRootId,
) -> Result<PathBuf, VoomError> {
    let effective = cp
        .effective_library_root(storage_root_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("storage root {storage_root_id}")))?;
    require_effective_local_root_path(cp, operation_label, &effective).await
}

async fn require_effective_local_root_path(
    cp: &ControlPlane,
    operation_label: &'static str,
    effective: &EffectiveLibraryRoot,
) -> Result<PathBuf, VoomError> {
    let storage_root_id = effective.root.id;
    if !effective.available {
        return Err(VoomError::ArtifactUnavailable(format!(
            "{operation_label} storage root {storage_root_id} unavailable: {}",
            effective.reason.as_str()
        )));
    }
    let owner = effective.root.owner_node_id.ok_or_else(|| {
        VoomError::database(format!(
            "active storage root {storage_root_id} has no owner"
        ))
    })?;
    let local = cp.local_node_id.ok_or_else(|| {
        VoomError::Config(format!(
            concat!(
                "{} requires VOOM_LOCAL_NODE_ID to resolve storage root ",
                "{}"
            ),
            operation_label, storage_root_id
        ))
    })?;
    if owner != local {
        return Err(VoomError::ArtifactUnavailable(format!(
            "{operation_label} storage root {storage_root_id} belongs to node {owner}, \
             but this control plane is node {local}"
        )));
    }
    tokio::fs::canonicalize(effective.root.provider_locator.as_str())
        .await
        .map_err(|error| {
            VoomError::ArtifactUnavailable(format!(
                "cannot resolve {operation_label} storage root {storage_root_id}: {error}"
            ))
        })
}

fn require_contained(
    operation_label: &'static str,
    storage_root_id: StorageRootId,
    root_path: &std::path::Path,
    path: &std::path::Path,
) -> Result<(), VoomError> {
    if path.starts_with(root_path) {
        return Ok(());
    }
    Err(VoomError::Config(format!(
        "{operation_label} path escaped storage root {storage_root_id}: {} is not inside {}",
        path.display(),
        root_path.display()
    )))
}

#[cfg(test)]
#[path = "operation_source_test.rs"]
mod tests;
