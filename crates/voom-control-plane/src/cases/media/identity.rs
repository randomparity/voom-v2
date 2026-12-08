//! Identity-layer use cases. Each method composes one or more
//! identity repository `_in_tx` writes with the matching event appends in
//! the same transaction so a successful return means both the durable
//! row and its event have committed.

use serde_json::Value as JsonValue;
use time::OffsetDateTime;
use voom_core::{
    EvidenceId, FileAssetId, FileVersionId, MediaVariantId, MediaWorkId, VoomError, WorkerId,
};
use voom_events::payload::{
    FileAssetCreatedPayload, FileLocationRetiredByMovePayload, FileLocationRootedAliasedPayload,
    FileLocationRootedRecordedByMovePayload, FileLocationRootedRecordedPayload,
    FileVersionCreatedPayload, IdentityEvidenceAcceptedPayload, IdentityEvidenceRecordedPayload,
    IdentityEvidenceSupersededPayload, MediaVariantCreatedPayload, MediaWorkCreatedPayload,
    UseLeaseReanchoredByMovePayload,
};
use voom_events::{Event, SubjectType};
use voom_store::StorePool;
use voom_store::repo::media::identity::{
    AcceptedPin, AliasProof, DiscoveredFile, FileAsset, FileAssetRepo, FileLocation,
    FileLocationRepo, FileVersion, FileVersionRepo, IdentityEvidence, IdentityEvidenceRepo,
    IdentityEvidenceTarget, IngestOutcome, IngestRepo, MediaSnapshot, MediaVariant,
    MediaVariantRepo, MediaWork, MediaWorkRepo, NewFileLocation, NewFileVersion,
    NewIdentityEvidence, NewMediaSnapshot, NewMediaVariant, NewMediaWork, ObservedBytes,
    RenameProof, RenameReconciledOutcome,
};

use crate::ControlPlane;

use super::{append_event, commit_tx};
use voom_store::tx::{begin_read_then_write, begin_write_first};

impl ControlPlane {
    /// Watcher-side ingest entry point. Composes
    /// `IngestRepo::record_discovered_file_in_tx` with the matching
    /// `file_asset.created` / `file_version.created` /
    /// `file_location.rooted_recorded` / `file_location.rooted_aliased` events plus
    /// any auto-recorded `identity_evidence.recorded` rows.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    #[expect(
        clippy::too_many_lines,
        reason = "the NewFileAsset / AliasAttached event branches read cleanest inline; \
                  splitting them would scatter the spec §8.7 event chain across helpers"
    )]
    pub async fn record_discovered_file(
        &self,
        discovered: DiscoveredFile,
        alias_proof: Option<AliasProof>,
    ) -> Result<IngestOutcome, VoomError> {
        let observed_at = discovered.observed_at;
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "identity: record_discovered_file",
        )
        .await?;
        let outcome = self
            .identity
            .record_discovered_file_in_tx(&mut tx, discovered, alias_proof)
            .await?;
        match &outcome {
            IngestOutcome::NewFileAsset {
                file_asset_id,
                file_version_id,
                file_location_id,
                hash_match_evidence,
                path_rule_evidence,
            } => {
                append_event(
                    &self.events,
                    &mut tx,
                    SubjectType::FileAsset,
                    Some(file_asset_id.0),
                    observed_at,
                    Event::FileAssetCreated(FileAssetCreatedPayload {
                        file_asset_id: *file_asset_id,
                    }),
                )
                .await?;
                let version = self
                    .identity
                    .get_file_version_in_tx(&mut tx, *file_version_id)
                    .await?
                    .ok_or_else(|| {
                        VoomError::Internal(format!(
                            "record_discovered_file: file_version {file_version_id} vanished",
                        ))
                    })?;
                append_event(
                    &self.events,
                    &mut tx,
                    SubjectType::FileVersion,
                    Some(version.id.0),
                    observed_at,
                    Event::FileVersionCreated(FileVersionCreatedPayload {
                        file_version_id: version.id,
                        file_asset_id: version.file_asset_id,
                        content_hash: version.content_hash,
                        size_bytes: version.size_bytes,
                        produced_by: version.produced_by.as_str().to_owned(),
                        produced_from_version_id: version.produced_from_version_id,
                    }),
                )
                .await?;
                let location = self
                    .identity
                    .get_file_location_in_tx(&mut tx, *file_location_id)
                    .await?
                    .ok_or_else(|| {
                        VoomError::Internal(format!(
                            "record_discovered_file: file_location {file_location_id} vanished",
                        ))
                    })?;
                let (storage_root_id, provider_relative_locator) = location.rooted_address()?;
                append_event(
                    &self.events,
                    &mut tx,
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
                // Both evidence kinds can fire on the same call (per
                // spec §8.7: an alias-proof mismatch produces a
                // path_rule_match row, and if the hash also matches an
                // existing version, a separate hash_match row is
                // written against that prior asset). Emit one event
                // per Some, in insertion order so the events table
                // mirrors the repo write order.
                for ev_id in [hash_match_evidence, path_rule_evidence]
                    .into_iter()
                    .flatten()
                {
                    let e = self
                        .identity
                        .get_identity_evidence_in_tx(&mut tx, *ev_id)
                        .await?
                        .ok_or_else(|| {
                            VoomError::Internal(format!(
                                "record_discovered_file: evidence {ev_id} vanished"
                            ))
                        })?;
                    append_event(
                        &self.events,
                        &mut tx,
                        SubjectType::IdentityEvidence,
                        Some(e.id.0),
                        e.observed_at,
                        Event::IdentityEvidenceRecorded(IdentityEvidenceRecordedPayload {
                            evidence_id: e.id,
                            target_type: e.target_type.as_str().to_owned(),
                            target_id: e.target_id,
                            assertion_type: e.assertion_type,
                            provider: e.provider,
                            provider_version: e.provider_version,
                            confidence: e.confidence,
                            observed_at: e.observed_at,
                        }),
                    )
                    .await?;
                }
            }
            IngestOutcome::AliasAttached {
                file_version_id,
                new_file_location_id,
            } => {
                let location = self
                    .identity
                    .get_file_location_in_tx(&mut tx, *new_file_location_id)
                    .await?
                    .ok_or_else(|| {
                        VoomError::Internal(format!(
                            "record_discovered_file: alias location {new_file_location_id} vanished",
                        ))
                    })?;
                let (storage_root_id, provider_relative_locator) = location.rooted_address()?;
                append_event(
                    &self.events,
                    &mut tx,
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
            }
        }
        commit_tx(tx).await?;
        Ok(outcome)
    }

    /// Reconcile a same-physical-object rename. Composes
    /// `IngestRepo::reconcile_rename_in_tx` with the matching
    /// `file_location.retired_by_move`, `file_location.rooted_recorded_by_move`,
    /// and `identity_evidence.recorded` (`path_rule_match`) events.
    /// Any live `Location`-scoped use leases on the retired location
    /// are re-anchored in the same transaction and each emits a
    /// `use_lease.reanchored_by_move` event (sprint-1 design §9.2).
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    #[expect(
        clippy::too_many_lines,
        reason = "rename + evidence + reanchor compose one atomic §9.2 sequence; \
                  splitting the helper would scatter the event chain"
    )]
    pub async fn reconcile_rename(
        &self,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> Result<RenameReconciledOutcome, VoomError> {
        let mut tx =
            begin_read_then_write(&StorePool::wrap(&self.pool), "identity: reconcile_rename")
                .await?;
        let outcome = self
            .identity
            .reconcile_rename_in_tx(&mut tx, proof, observed, observed_at)
            .await?;
        let new_location = self
            .identity
            .get_file_location_in_tx(&mut tx, outcome.new_file_location_id)
            .await?
            .ok_or_else(|| {
                VoomError::Internal(format!(
                    "reconcile_rename: new location {} vanished",
                    outcome.new_file_location_id
                ))
            })?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::FileLocation,
            Some(outcome.retired_location_id.0),
            observed_at,
            Event::FileLocationRetiredByMove(FileLocationRetiredByMovePayload {
                file_location_id: outcome.retired_location_id,
                file_version_id: outcome.file_version_id,
                retired_at: observed_at,
            }),
        )
        .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::FileLocation,
            Some(new_location.id.0),
            observed_at,
            Event::FileLocationRootedRecordedByMove(FileLocationRootedRecordedByMovePayload {
                retired_file_location_id: outcome.retired_location_id,
                new_file_location_id: new_location.id,
                file_version_id: outcome.file_version_id,
                storage_root_id: new_location.rooted_address()?.0,
                provider_relative_locator: new_location.rooted_address()?.1.clone(),
                observed_at,
            }),
        )
        .await?;
        // The repo already wrote one path_rule_match evidence row;
        // emit its identity_evidence.recorded event.
        let evidence_rows = self
            .identity
            .list_identity_evidence_by_target_in_tx(
                &mut tx,
                IdentityEvidenceTarget::FileLocation,
                new_location.id.0,
            )
            .await?;
        for e in &evidence_rows {
            append_event(
                &self.events,
                &mut tx,
                SubjectType::IdentityEvidence,
                Some(e.id.0),
                e.observed_at,
                Event::IdentityEvidenceRecorded(IdentityEvidenceRecordedPayload {
                    evidence_id: e.id,
                    target_type: e.target_type.as_str().to_owned(),
                    target_id: e.target_id,
                    assertion_type: e.assertion_type,
                    provider: e.provider.clone(),
                    provider_version: e.provider_version.clone(),
                    confidence: e.confidence,
                    observed_at: e.observed_at,
                }),
            )
            .await?;
        }
        // Per sprint-1 design §9.2: any live `Location`-scoped use leases
        // attached to the retired `FileLocation` must be re-anchored to
        // its replacement inside the same transaction as the rename, so
        // a destructive commit targeting the new location still sees the
        // protecting lease. `reanchor_on_move_in_tx` caps each call at
        // `USE_LEASE_BATCH_LIMIT`; drain the loop here so renames with
        // more than that many live Location-scoped leases still move
        // atomically with the replacement location.
        loop {
            let batch = self
                .use_leases
                .reanchor_on_move_in_tx(
                    &mut tx,
                    outcome.retired_location_id,
                    outcome.new_file_location_id,
                    observed_at,
                )
                .await?;
            if batch.reanchored.is_empty() {
                break;
            }
            for &lease_id in &batch.reanchored {
                append_event(
                    &self.events,
                    &mut tx,
                    SubjectType::AssetUseLease,
                    Some(lease_id.0),
                    observed_at,
                    Event::UseLeaseReanchoredByMove(UseLeaseReanchoredByMovePayload {
                        lease_id,
                        retired_location_id: outcome.retired_location_id,
                        new_location_id: outcome.new_file_location_id,
                        reanchored_at: observed_at,
                    }),
                )
                .await?;
            }
        }
        commit_tx(tx).await?;
        Ok(outcome)
    }

    /// Stamp a `terminal` acceptance on an existing `identity_evidence`
    /// row. Emits `identity_evidence.accepted`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn accept_identity_evidence(
        &self,
        id: EvidenceId,
        actor: Option<String>,
        accepted_at: OffsetDateTime,
        pinned: AcceptedPin,
    ) -> Result<IdentityEvidence, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "identity: accept_identity_evidence",
        )
        .await?;
        let updated = self
            .identity
            .accept_identity_evidence_in_tx(&mut tx, id, actor.clone(), accepted_at, pinned)
            .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::IdentityEvidence,
            Some(updated.id.0),
            accepted_at,
            Event::IdentityEvidenceAccepted(IdentityEvidenceAcceptedPayload {
                evidence_id: updated.id,
                target_type: updated.target_type.as_str().to_owned(),
                target_id: updated.target_id,
                accepted_user_id: updated.accepted_user_id.clone(),
                accepted_at,
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(updated)
    }

    /// Supersede an existing evidence row with a new one.
    /// Emits `identity_evidence.recorded` (for the new row) and
    /// `identity_evidence.superseded` (for the old row).
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn supersede_identity_evidence(
        &self,
        old_id: EvidenceId,
        new_input: NewIdentityEvidence,
        superseded_at: OffsetDateTime,
    ) -> Result<IdentityEvidence, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "identity: supersede_identity_evidence",
        )
        .await?;
        let new = self
            .identity
            .supersede_identity_evidence_in_tx(&mut tx, old_id, new_input, superseded_at)
            .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::IdentityEvidence,
            Some(new.id.0),
            new.observed_at,
            Event::IdentityEvidenceRecorded(IdentityEvidenceRecordedPayload {
                evidence_id: new.id,
                target_type: new.target_type.as_str().to_owned(),
                target_id: new.target_id,
                assertion_type: new.assertion_type,
                provider: new.provider.clone(),
                provider_version: new.provider_version.clone(),
                confidence: new.confidence,
                observed_at: new.observed_at,
            }),
        )
        .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::IdentityEvidence,
            Some(old_id.0),
            superseded_at,
            Event::IdentityEvidenceSuperseded(IdentityEvidenceSupersededPayload {
                superseded_evidence_id: old_id,
                superseded_by_evidence_id: new.id,
                target_type: new.target_type.as_str().to_owned(),
                target_id: new.target_id,
                superseded_at,
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(new)
    }

    /// Record a media snapshot. Emits `media_snapshot.recorded`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn record_media_snapshot(
        &self,
        file_version_id: FileVersionId,
        probed_by: Option<WorkerId>,
        payload: JsonValue,
        probed_at: OffsetDateTime,
    ) -> Result<MediaSnapshot, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "identity: record_media_snapshot",
        )
        .await?;
        let snap = crate::media_snapshot::record_with_event_in_tx(
            self,
            &mut tx,
            NewMediaSnapshot {
                file_version_id,
                probed_by,
                probed_at,
                payload,
            },
        )
        .await?;
        commit_tx(tx).await?;
        Ok(snap)
    }

    /// Create a `MediaWork`. Emits `media_work.created`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn create_media_work(&self, input: NewMediaWork) -> Result<MediaWork, VoomError> {
        let created_at = input.created_at;
        let mut tx =
            begin_write_first(&StorePool::wrap(&self.pool), "identity: create_media_work").await?;
        let mw = self
            .identity
            .create_media_work_in_tx(&mut tx, input)
            .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::MediaWork,
            Some(mw.id.0),
            created_at,
            Event::MediaWorkCreated(MediaWorkCreatedPayload {
                media_work_id: mw.id,
                kind: mw.kind.as_str().to_owned(),
                display_title: mw.display_title.clone(),
                provisional: mw.provisional,
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(mw)
    }

    /// Create a `MediaVariant`. Emits `media_variant.created`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn create_media_variant(
        &self,
        input: NewMediaVariant,
    ) -> Result<MediaVariant, VoomError> {
        let created_at = input.created_at;
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "identity: create_media_variant",
        )
        .await?;
        let mv = self
            .identity
            .create_media_variant_in_tx(&mut tx, input)
            .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::MediaVariant,
            Some(mv.id.0),
            created_at,
            Event::MediaVariantCreated(MediaVariantCreatedPayload {
                media_variant_id: mv.id,
                media_work_id: mv.media_work_id,
                label: mv.label.clone(),
                provisional: mv.provisional,
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(mv)
    }

    /// Create a `FileAsset` directly (typically tests; production flow
    /// goes through `record_discovered_file`). Emits `file_asset.created`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn create_file_asset(
        &self,
        created_at: OffsetDateTime,
    ) -> Result<FileAsset, VoomError> {
        let mut tx =
            begin_write_first(&StorePool::wrap(&self.pool), "identity: create_file_asset").await?;
        let asset = self
            .identity
            .create_file_asset_in_tx(&mut tx, created_at)
            .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::FileAsset,
            Some(asset.id.0),
            created_at,
            Event::FileAssetCreated(FileAssetCreatedPayload {
                file_asset_id: asset.id,
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(asset)
    }

    /// Create a `FileVersion`. Emits `file_version.created`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn create_file_version(
        &self,
        input: NewFileVersion,
    ) -> Result<FileVersion, VoomError> {
        let observed_at = input.created_at;
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "identity: create_file_version",
        )
        .await?;
        let v = self
            .identity
            .create_file_version_in_tx(&mut tx, input)
            .await?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::FileVersion,
            Some(v.id.0),
            observed_at,
            Event::FileVersionCreated(FileVersionCreatedPayload {
                file_version_id: v.id,
                file_asset_id: v.file_asset_id,
                content_hash: v.content_hash.clone(),
                size_bytes: v.size_bytes,
                produced_by: v.produced_by.as_str().to_owned(),
                produced_from_version_id: v.produced_from_version_id,
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(v)
    }

    /// Create a `FileLocation`. Emits `file_location.rooted_recorded`.
    ///
    /// # Errors
    /// Propagates repo and event-append errors.
    pub async fn create_file_location(
        &self,
        input: NewFileLocation,
    ) -> Result<voom_store::repo::media::identity::FileLocation, VoomError> {
        let observed_at = input.observed_at;
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "identity: create_file_location",
        )
        .await?;
        let loc = self
            .identity
            .create_file_location_in_tx(&mut tx, input)
            .await?;
        let (storage_root_id, provider_relative_locator) = loc.rooted_address()?;
        append_event(
            &self.events,
            &mut tx,
            SubjectType::FileLocation,
            Some(loc.id.0),
            observed_at,
            Event::FileLocationRootedRecorded(FileLocationRootedRecordedPayload {
                file_location_id: loc.id,
                file_version_id: loc.file_version_id,
                storage_root_id,
                provider_relative_locator: provider_relative_locator.clone(),
            }),
        )
        .await?;
        commit_tx(tx).await?;
        Ok(loc)
    }

    // Thin read-only accessors for the inspection surface (e.g. `voom bundle
    // show`). They mirror the repo reads one-to-one; no event emission.

    /// Get a media work by id.
    ///
    /// # Errors
    /// Propagates `MediaWorkRepo::get_media_work` errors.
    pub async fn get_media_work(&self, id: MediaWorkId) -> Result<Option<MediaWork>, VoomError> {
        self.identity.get_media_work(id).await
    }

    /// Get a media variant by id.
    ///
    /// # Errors
    /// Propagates `MediaVariantRepo::get_media_variant` errors.
    pub async fn get_media_variant(
        &self,
        id: MediaVariantId,
    ) -> Result<Option<MediaVariant>, VoomError> {
        self.identity.get_media_variant(id).await
    }

    /// List every file version of an asset (live and retired), id order.
    ///
    /// # Errors
    /// Propagates `FileVersionRepo::list_file_versions_by_asset` errors.
    pub async fn list_file_versions_by_asset(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Vec<FileVersion>, VoomError> {
        self.identity.list_file_versions_by_asset(asset_id).await
    }

    /// List the live file locations of a file version.
    ///
    /// # Errors
    /// Propagates `FileLocationRepo::list_live_file_locations_by_version` errors.
    pub async fn list_live_file_locations_by_version(
        &self,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocation>, VoomError> {
        self.identity
            .list_live_file_locations_by_version(version_id)
            .await
    }
}

#[cfg(test)]
#[path = "identity_test.rs"]
mod tests;
