//! Publication from agreed evidence (ADR 0077), when a batch is accepted or,
//! for batches accepted by an older build, at completion (ADR 0144).
//!
//! Relocated DB-only logic from the transitional control-plane persist path:
//! same-address replay, hardlink attach by `(dev, ino)` facts, fresh ingest
//! with events and media snapshots, sidecar bundle membership, and inode scan
//! facts. Inputs are decoded `ScanObservationEvidence` payloads — never bytes,
//! never filesystem paths. Runs inside the caller's transaction.

use std::path::Path;
use voom_store::StoreTx;

use serde_json::Value;
use time::OffsetDateTime;
use voom_core::{
    BundleId, FileAssetId, FileLocationId, FileVersionId, ProviderRelativeLocator,
    ScanObservationEvidence, ScanSessionId, ScanSidecarEvidence, StorageRootId, VoomError,
};
use voom_events::payload::{
    AssetBundleMemberAddedPayload, AssetBundleMemberRemovedPayload, FileAssetCreatedPayload,
    FileLocationRootedAliasedPayload, FileLocationRootedRecordedPayload, FileVersionCreatedPayload,
    IdentityEvidenceRecordedPayload,
};
use voom_events::{Event, SubjectType};
use voom_store::repo::media::bundles::{BundleMember, BundleMemberRole, NewBundleMember};
use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome, NewMediaSnapshot};
use voom_store::repo::media::scan_facts::{
    ScannedAddressMatch, changed_file_in_use_in_tx, find_linked_location_in_tx,
    find_live_scanned_address_in_tx, record_scan_fact_in_tx,
};
use voom_store::repo::scan::sessions::ScanObservation;

use crate::ControlPlane;
use crate::cases::append_event;

/// What one call published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublicationSummary {
    pub verified: Vec<ProviderRelativeLocator>,
    pub published: u64,
    pub hardlinked: u64,
    pub skipped_sidecar: bool,
}

/// Publish identity for every evidence-bearing observation of a checked slice.
///
/// Evidence-less observations record existence only: they protect their locator
/// from retirement but publish nothing here.
pub(crate) async fn publish_evidence_in_tx(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    observations: &[ScanObservation],
    session: (ScanSessionId, StorageRootId),
    now: OffsetDateTime,
) -> Result<PublicationSummary, VoomError> {
    let mut summary = PublicationSummary {
        verified: Vec::new(),
        published: 0,
        hardlinked: 0,
        skipped_sidecar: false,
    };
    for observation in observations {
        let Some(evidence) = observation.evidence.as_ref() else {
            continue;
        };
        let Some((hardlink, complete)) =
            publish_one(control_plane, tx, observation, evidence, session, now).await?
        else {
            continue;
        };
        summary
            .verified
            .push(observation.provider_relative_locator.clone());
        summary.published += 1;
        summary.skipped_sidecar |= !complete;
        if hardlink {
            summary.hardlinked += 1;
        }
    }
    Ok(summary)
}

/// The identity facts publication resolves on: exactly the agreed evidence set.
struct PublishedFacts {
    content_hash: String,
    size_bytes: u64,
    dev: Option<u64>,
    ino: Option<u64>,
    nlink: Option<u64>,
}

impl PublishedFacts {
    fn from_evidence(evidence: &ScanObservationEvidence) -> Self {
        Self {
            content_hash: evidence.content_hash.clone(),
            size_bytes: evidence.size_bytes,
            dev: evidence.file_key.as_ref().map(|key| key.dev),
            ino: evidence.file_key.as_ref().map(|key| key.ino),
            nlink: evidence.file_key.as_ref().map(|key| key.nlink),
        }
    }
}

/// Publish one observation. Returns whether it attached as a hardlink, or nothing when the file
/// changed while it is in use.
async fn publish_one(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    observation: &ScanObservation,
    evidence: &ScanObservationEvidence,
    (session, storage_root_id): (ScanSessionId, StorageRootId),
    now: OffsetDateTime,
) -> Result<Option<(bool, bool)>, VoomError> {
    let candidate = PublishedFacts::from_evidence(evidence);
    let provider_relative_locator = observation.provider_relative_locator.clone();
    // Display-only stand-in for the removed canonical path: bundles name
    // themselves from the primary's file stem (DB string only).
    let display_path = Path::new(provider_relative_locator.as_str()).to_path_buf();

    let content = (candidate.content_hash.as_str(), candidate.size_bytes);
    let address = (storage_root_id, &provider_relative_locator);
    let resolved = match record_at_address_in_tx(control_plane, tx, address, content, now).await? {
        AddressRecord::InUse => return Ok(None),
        AddressRecord::Same(existing) => ResolvedIdentity {
            file_version_id: existing.file_version_id,
            hardlink: false,
        },
        AddressRecord::None => {
            match resolve_hardlink(
                control_plane,
                tx,
                &candidate,
                storage_root_id,
                &provider_relative_locator,
                now,
            )
            .await?
            {
                Some(hardlink) => hardlink,
                None => {
                    ingest_new_scanned_file(
                        control_plane,
                        tx,
                        NewScanIdentity {
                            storage_root_id,
                            provider_relative_locator,
                            candidate: &candidate,
                            now,
                        },
                    )
                    .await?
                }
            }
        }
    };

    control_plane
        .tool_runs()
        .bind_scanned_file_in_tx(
            tx,
            session,
            observation.provider_relative_locator.as_str(),
            resolved.file_version_id,
        )
        .await?;

    // Per-file probe provenance remains with the owner session's batches.
    crate::media_snapshot::record_with_event_in_tx(
        control_plane,
        tx,
        NewMediaSnapshot {
            file_version_id: resolved.file_version_id,
            probed_by: None,
            probed_at: now,
            payload: normalize_snapshot_stream_ids(evidence.probe_snapshot.clone())?,
        },
    )
    .await?;

    let complete = persist_bundle_sidecars(
        control_plane,
        tx,
        resolved.file_version_id,
        &display_path,
        storage_root_id,
        sidecars_from_evidence(&evidence.sidecars)?,
        now,
    )
    .await?;

    Ok(Some((resolved.hardlink, complete)))
}

/// The evidence sidecar-role vocabulary is exactly the bundle roles a scan may
/// mint; anything else is a config error, never a silent default.
fn role_from_evidence(role: &str) -> Result<BundleMemberRole, VoomError> {
    match role {
        "external_subtitle" => Ok(BundleMemberRole::ExternalSubtitle),
        "external_audio" => Ok(BundleMemberRole::ExternalAudio),
        "nfo" => Ok(BundleMemberRole::Nfo),
        "poster" => Ok(BundleMemberRole::Poster),
        "trailer" => Ok(BundleMemberRole::Trailer),
        other => Err(VoomError::Config(format!(
            "sidecar evidence role {other:?} not in sidecar role vocab"
        ))),
    }
}

/// Map strict sidecar evidence onto the bundle-membership input.
fn sidecars_from_evidence(
    sidecars: &[ScanSidecarEvidence],
) -> Result<Vec<PublishedSidecar>, VoomError> {
    sidecars
        .iter()
        .map(|sidecar| {
            Ok(PublishedSidecar {
                role: role_from_evidence(&sidecar.role)?,
                provider_relative_locator: ProviderRelativeLocator::new(
                    sidecar.provider_relative_locator.clone(),
                )?,
                content_hash: format!("blake3:{}", sidecar.blake3_hex),
                size_bytes: sidecar.size_bytes,
            })
        })
        .collect()
}

struct PublishedSidecar {
    role: BundleMemberRole,
    provider_relative_locator: ProviderRelativeLocator,
    content_hash: String,
    size_bytes: u64,
}

async fn persist_bundle_sidecars(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    file_version_id: FileVersionId,
    display_path: &Path,
    storage_root_id: StorageRootId,
    sidecars: Vec<PublishedSidecar>,
    now: OffsetDateTime,
) -> Result<bool, VoomError> {
    let mut complete = true;
    let (audio, sidecars): (Vec<_>, Vec<_>) = sidecars
        .into_iter()
        .partition(|sidecar| sidecar.role == BundleMemberRole::ExternalAudio);
    for file in audio {
        // The extraction recorded this file, its role and the film it belongs to (#1359). A scan
        // only retires the record when the content is another one.
        let content = (file.content_hash.as_str(), file.size_bytes);
        let address = (storage_root_id, &file.provider_relative_locator);
        complete &= !matches!(
            record_at_address_in_tx(control_plane, tx, address, content, now).await?,
            AddressRecord::InUse
        );
    }
    if sidecars.is_empty() {
        return Ok(complete);
    }
    let bundle_id = control_plane
        .resolve_or_create_asset_bundle_in_tx(tx, file_version_id, display_path, now)
        .await?
        .bundle_id;
    for sidecar in sidecars {
        complete &=
            persist_sidecar(control_plane, tx, bundle_id, storage_root_id, sidecar, now).await?;
    }
    Ok(complete)
}

/// What the catalog has at an address where a scan saw a file.
enum AddressRecord {
    None,
    Same(ScannedAddressMatch),
    /// Other bytes, which something still works with.
    InUse,
}

/// A record of other bytes is retired: what is there now is a new file, as if the old one had been
/// deleted (ADR 0144). A later scan does this for a file in use.
async fn record_at_address_in_tx(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    (root, locator): (StorageRootId, &ProviderRelativeLocator),
    (content_hash, size_bytes): (&str, u64),
    now: OffsetDateTime,
) -> Result<AddressRecord, VoomError> {
    let Some(record) = find_live_scanned_address_in_tx(tx, root, locator).await? else {
        return Ok(AddressRecord::None);
    };
    if record.content_hash == content_hash && record.size_bytes == size_bytes {
        return Ok(AddressRecord::Same(record));
    }
    if let Some(reason) = changed_file_in_use_in_tx(tx, &record).await? {
        tracing::warn!(
            storage_root_id = %root,
            locator = locator.as_str(),
            reason,
            "the file changed while it is in use; a later scan records the new content"
        );
        return Ok(AddressRecord::InUse);
    }
    control_plane
        .identity()
        .retire_file_location_in_tx(tx, record.file_location_id, now, record.epoch)
        .await?;
    tracing::info!(
        storage_root_id = %root,
        locator = locator.as_str(),
        file_version_id = %record.file_version_id,
        "the file changed, so it is recorded as a new file"
    );
    Ok(AddressRecord::None)
}

/// Resolve to an existing physical file via matching `(dev, ino)` inode facts and
/// content. A `(dev, ino)` match with different bytes only is a recycled inode or an in-place
/// edit, not a hardlink — fall through to fresh ingest rather than aliasing
/// mismatched bytes onto a stale version.
async fn resolve_hardlink(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    candidate: &PublishedFacts,
    storage_root_id: StorageRootId,
    provider_relative_locator: &ProviderRelativeLocator,
    now: OffsetDateTime,
) -> Result<Option<ResolvedIdentity>, VoomError> {
    let (Some(dev), Some(ino)) = (candidate.dev, candidate.ino) else {
        return Ok(None);
    };
    let content = (candidate.content_hash.as_str(), candidate.size_bytes);
    let locator = provider_relative_locator;
    let Some(matched) =
        find_linked_location_in_tx(tx, dev, ino, storage_root_id, locator, content).await?
    else {
        return Ok(None);
    };
    let new_location_id = control_plane
        .identity()
        .attach_local_hardlink_location_in_tx(
            tx,
            matched.file_version_id,
            storage_root_id,
            provider_relative_locator,
            now,
        )
        .await?;
    record_inode_fact(tx, new_location_id, candidate, now).await?;
    append_event(
        &control_plane.events(),
        tx,
        SubjectType::FileLocation,
        Some(new_location_id.0),
        now,
        Event::FileLocationRootedAliased(FileLocationRootedAliasedPayload {
            file_location_id: new_location_id,
            file_version_id: matched.file_version_id,
            storage_root_id,
            provider_relative_locator: provider_relative_locator.clone(),
        }),
    )
    .await?;
    Ok(Some(ResolvedIdentity {
        file_version_id: matched.file_version_id,
        hardlink: true,
    }))
}

async fn ingest_new_scanned_file(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    input: NewScanIdentity<'_>,
) -> Result<ResolvedIdentity, VoomError> {
    let NewScanIdentity {
        storage_root_id,
        provider_relative_locator,
        candidate,
        now,
    } = input;
    let outcome = control_plane
        .identity()
        .record_discovered_file_in_tx(
            tx,
            DiscoveredFile {
                storage_root_id,
                provider_relative_locator,
                content_hash: candidate.content_hash.clone(),
                size_bytes: candidate.size_bytes,
                observed_at: now,
                proof: None,
            },
            None,
        )
        .await?;
    let ingested = emit_ingest_events(control_plane, tx, &outcome, now).await?;
    record_inode_fact(tx, ingested.location, candidate, now).await?;
    Ok(ResolvedIdentity {
        file_version_id: ingested.version,
        hardlink: false,
    })
}

struct ResolvedIdentity {
    file_version_id: FileVersionId,
    hardlink: bool,
}

struct NewScanIdentity<'a> {
    storage_root_id: StorageRootId,
    provider_relative_locator: ProviderRelativeLocator,
    candidate: &'a PublishedFacts,
    now: OffsetDateTime,
}

async fn record_inode_fact(
    tx: &mut StoreTx<'_>,
    file_location_id: FileLocationId,
    candidate: &PublishedFacts,
    now: OffsetDateTime,
) -> Result<(), VoomError> {
    if let (Some(dev), Some(ino)) = (candidate.dev, candidate.ino) {
        record_scan_fact_in_tx(
            tx,
            file_location_id,
            dev,
            ino,
            candidate.nlink.unwrap_or(0),
            now,
        )
        .await?;
    }
    Ok(())
}

/// Ensure every published sidecar is a member of its primary's bundle.
async fn persist_sidecar(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    bundle_id: BundleId,
    storage_root_id: StorageRootId,
    sidecar: PublishedSidecar,
    observed_at: OffsetDateTime,
) -> Result<bool, VoomError> {
    let content = (sidecar.content_hash.as_str(), sidecar.size_bytes);
    let address = (storage_root_id, &sidecar.provider_relative_locator);
    match record_at_address_in_tx(control_plane, tx, address, content, observed_at).await? {
        AddressRecord::None => {}
        AddressRecord::InUse => return Ok(false),
        AddressRecord::Same(existing) => {
            let asset = existing.file_asset_id;
            return require_sidecar_membership(
                control_plane,
                tx,
                bundle_id,
                &sidecar,
                asset,
                observed_at,
            )
            .await
            .map(|()| true);
        }
    }
    let outcome = control_plane
        .identity()
        .record_discovered_file_in_tx(
            tx,
            DiscoveredFile {
                storage_root_id,
                provider_relative_locator: sidecar.provider_relative_locator.clone(),
                content_hash: sidecar.content_hash.clone(),
                size_bytes: sidecar.size_bytes,
                observed_at,
                proof: None,
            },
            None,
        )
        .await?;
    let ingested = emit_ingest_events(control_plane, tx, &outcome, observed_at).await?;
    require_sidecar_membership(
        control_plane,
        tx,
        bundle_id,
        &sidecar,
        ingested.asset,
        observed_at,
    )
    .await
    .map(|()| true)
}

async fn require_sidecar_membership(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    bundle_id: BundleId,
    sidecar: &PublishedSidecar,
    file_asset_id: FileAssetId,
    observed_at: OffsetDateTime,
) -> Result<(), VoomError> {
    let role = sidecar.role;
    if let Some(member) = control_plane
        .bundles()
        .get_member_by_file_asset_in_tx(tx, file_asset_id)
        .await?
    {
        if member.bundle_id == bundle_id && member.role == role {
            return Ok(());
        }
        if member.role == BundleMemberRole::PrimaryVideo {
            return Err(VoomError::Conflict(format!(
                "scan sidecar asset {file_asset_id} is the main file of bundle {}",
                member.bundle_id
            )));
        }
        // Another main file has it beside it now, for example after the old one changed.
        leave_bundle_in_tx(control_plane, tx, &member, observed_at).await?;
    }

    control_plane
        .bundles()
        .add_member_in_tx(
            tx,
            NewBundleMember {
                bundle_id,
                file_asset_id,
                role,
            },
        )
        .await?;
    append_event(
        &control_plane.events(),
        tx,
        SubjectType::AssetBundle,
        Some(bundle_id.0),
        observed_at,
        Event::AssetBundleMemberAdded(AssetBundleMemberAddedPayload {
            bundle_id,
            file_asset_id,
            role: role.as_str().to_owned(),
        }),
    )
    .await
}

async fn leave_bundle_in_tx(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    member: &BundleMember,
    now: OffsetDateTime,
) -> Result<(), VoomError> {
    control_plane
        .bundles()
        .remove_member_in_tx(tx, member.bundle_id, member.file_asset_id)
        .await?;
    append_event(
        &control_plane.events(),
        tx,
        SubjectType::AssetBundle,
        Some(member.bundle_id.0),
        now,
        Event::AssetBundleMemberRemoved(AssetBundleMemberRemovedPayload {
            bundle_id: member.bundle_id,
            file_asset_id: member.file_asset_id,
            role: member.role.as_str().to_owned(),
        }),
    )
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "mirrors the existing identity use-case event chain for one atomic scan transaction"
)]
async fn emit_ingest_events(
    control_plane: &ControlPlane,
    tx: &mut StoreTx<'_>,
    outcome: &IngestOutcome,
    observed_at: OffsetDateTime,
) -> Result<IngestedIds, VoomError> {
    match outcome {
        IngestOutcome::NewFileAsset {
            file_asset_id,
            file_version_id,
            file_location_id,
            hash_match_evidence,
            path_rule_evidence,
        } => {
            append_event(
                &control_plane.events(),
                tx,
                SubjectType::FileAsset,
                Some(file_asset_id.0),
                observed_at,
                Event::FileAssetCreated(FileAssetCreatedPayload {
                    file_asset_id: *file_asset_id,
                }),
            )
            .await?;
            let version = control_plane
                .identity()
                .get_file_version_in_tx(tx, *file_version_id)
                .await?
                .ok_or_else(|| {
                    VoomError::Internal(format!(
                        "scan publication: file_version {file_version_id} vanished"
                    ))
                })?;
            append_event(
                &control_plane.events(),
                tx,
                SubjectType::FileVersion,
                Some(version.id.0),
                observed_at,
                Event::FileVersionCreated(FileVersionCreatedPayload {
                    file_version_id: version.id,
                    file_asset_id: version.file_asset_id,
                    content_hash: version.content_hash.clone(),
                    size_bytes: version.size_bytes,
                    produced_by: version.produced_by.as_str().to_owned(),
                    produced_from_version_id: version.produced_from_version_id,
                }),
            )
            .await?;
            let location = control_plane
                .identity()
                .get_file_location_in_tx(tx, *file_location_id)
                .await?
                .ok_or_else(|| {
                    VoomError::Internal(format!(
                        "scan publication: file_location {file_location_id} vanished"
                    ))
                })?;
            let (storage_root_id, provider_relative_locator) = location.rooted_address()?;
            append_event(
                &control_plane.events(),
                tx,
                SubjectType::FileLocation,
                Some(location.id.0),
                observed_at,
                Event::FileLocationRootedRecorded(FileLocationRootedRecordedPayload {
                    file_location_id: location.id,
                    file_version_id: location.file_version_id,
                    storage_root_id,
                    provider_relative_locator: provider_relative_locator.clone(),
                }),
            )
            .await?;
            for ev_id in [hash_match_evidence, path_rule_evidence]
                .into_iter()
                .flatten()
            {
                let evidence = control_plane
                    .identity()
                    .get_identity_evidence_in_tx(tx, *ev_id)
                    .await?
                    .ok_or_else(|| {
                        VoomError::Internal(format!("scan publication: evidence {ev_id} vanished"))
                    })?;
                append_event(
                    &control_plane.events(),
                    tx,
                    SubjectType::IdentityEvidence,
                    Some(evidence.id.0),
                    evidence.observed_at,
                    Event::IdentityEvidenceRecorded(IdentityEvidenceRecordedPayload {
                        evidence_id: evidence.id,
                        target_type: evidence.target_type.as_str().to_owned(),
                        target_id: evidence.target_id,
                        assertion_type: evidence.assertion_type,
                        provider: evidence.provider,
                        provider_version: evidence.provider_version,
                        confidence: evidence.confidence,
                        observed_at: evidence.observed_at,
                    }),
                )
                .await?;
            }
            Ok(IngestedIds {
                asset: *file_asset_id,
                version: *file_version_id,
                location: *file_location_id,
            })
        }
        IngestOutcome::AliasAttached {
            file_version_id,
            new_file_location_id,
        } => {
            let location = control_plane
                .identity()
                .get_file_location_in_tx(tx, *new_file_location_id)
                .await?
                .ok_or_else(|| {
                    VoomError::Internal(format!(
                        "scan publication: alias location {new_file_location_id} vanished"
                    ))
                })?;
            let (storage_root_id, provider_relative_locator) = location.rooted_address()?;
            append_event(
                &control_plane.events(),
                tx,
                SubjectType::FileLocation,
                Some(location.id.0),
                observed_at,
                Event::FileLocationRootedAliased(FileLocationRootedAliasedPayload {
                    file_location_id: location.id,
                    file_version_id: *file_version_id,
                    storage_root_id,
                    provider_relative_locator: provider_relative_locator.clone(),
                }),
            )
            .await?;
            let version = control_plane
                .identity()
                .get_file_version_in_tx(tx, *file_version_id)
                .await?
                .ok_or_else(|| {
                    VoomError::Internal(format!(
                        "scan publication: file_version {file_version_id} vanished"
                    ))
                })?;
            Ok(IngestedIds {
                asset: version.file_asset_id,
                version: *file_version_id,
                location: *new_file_location_id,
            })
        }
    }
}

/// Identity ids one ingest path resolved to.
struct IngestedIds {
    asset: FileAssetId,
    version: FileVersionId,
    location: FileLocationId,
}

/// Guarantee every persisted snapshot stream carries an id, mirroring the
/// transitional persist path's normalization of ffprobe output.
fn normalize_snapshot_stream_ids(snapshot: Value) -> Result<Value, VoomError> {
    let mut normalized = snapshot;
    let Some(streams) = normalized.get_mut("streams") else {
        return Ok(normalized);
    };
    let Some(streams) = streams.as_array_mut() else {
        return Ok(normalized);
    };
    for stream in streams {
        let Some(stream) = stream.as_object_mut() else {
            return Err(VoomError::Config(
                "snapshot stream entries must be objects".to_owned(),
            ));
        };
        if stream.contains_key("id") {
            continue;
        }
        let Some(index) = stream.get("index").and_then(Value::as_u64) else {
            return Err(VoomError::Config(
                "snapshot stream without id must include numeric index".to_owned(),
            ));
        };
        stream.insert("id".to_owned(), Value::String(format!("stream-{index}")));
    }
    Ok(normalized)
}

#[cfg(test)]
#[path = "publish_test.rs"]
mod tests;
