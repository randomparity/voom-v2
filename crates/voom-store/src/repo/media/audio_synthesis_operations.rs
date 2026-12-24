//! Durable operation ledger for recoverable audio synthesis.

use crate::StorePool;
use crate::StoreTx;
use std::collections::HashSet;

use serde_json::Value;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use time::OffsetDateTime;
use voom_core::ids::{
    ArtifactCommitRecordId, ArtifactVerificationId, AudioSynthesisDispatchAttemptId,
    AudioSynthesisOperationId,
};
use voom_core::{
    ArtifactHandleId, ArtifactLocationId, FileAssetId, FileLocationId, FileVersionId, LeaseId,
    MediaSnapshotId, VoomError, WorkerId,
};

use super::Repository;
use super::audio_operation_shared::{
    AudioDispatchAttemptStatus, NewAudioOperationClaim, lease_id_param, optional_row_u64, row_u32,
    row_u64,
};
use super::common::{i64_from_u64, iso8601, map_row_err, u32_from_i64, u64_from_i64};
use crate::tx::{begin_read_only, begin_read_then_write, begin_write_first};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSynthesisOperationState {
    Planned,
    Staged,
    Committed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAudioSynthesisOperation {
    pub operation_key: String,
    pub planned_operation_id: String,
    pub source_file_version_id: FileVersionId,
    pub source_media_snapshot_id: MediaSnapshotId,
    pub target_codec: String,
    pub target_channels: u32,
    pub container: String,
    pub target_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAudioSynthesisCompanion {
    pub companion_id: String,
    pub source_snapshot_stream_id: String,
    pub source_provider_stream_index: u32,
    pub result_snapshot_stream_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSynthesisOperation {
    pub id: AudioSynthesisOperationId,
    pub operation_key: String,
    pub planned_operation_id: String,
    pub source_file_version_id: FileVersionId,
    pub source_media_snapshot_id: MediaSnapshotId,
    pub target_codec: String,
    pub target_channels: u32,
    pub container: String,
    pub target_path: String,
    pub state: AudioSynthesisOperationState,
    pub dispatch_generation: u32,
    pub staging_path: Option<String>,
    pub artifact_handle_id: Option<ArtifactHandleId>,
    pub artifact_location_id: Option<ArtifactLocationId>,
    pub verification_id: Option<ArtifactVerificationId>,
    pub commit_record_id: Option<ArtifactCommitRecordId>,
    pub probe_worker_id: Option<WorkerId>,
    pub probe_payload: Option<Value>,
    pub worker_result: Option<Value>,
    pub result_file_asset_id: Option<FileAssetId>,
    pub result_file_version_id: Option<FileVersionId>,
    pub result_file_location_id: Option<FileLocationId>,
    pub result_media_snapshot_id: Option<MediaSnapshotId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSynthesisCompanion {
    pub id: u64,
    pub operation_id: AudioSynthesisOperationId,
    pub ordinal: u32,
    pub companion_id: String,
    pub source_snapshot_stream_id: String,
    pub source_provider_stream_index: u32,
    pub result_snapshot_stream_id: String,
    pub result_provider_stream_index: Option<u32>,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub disposition_default: Option<bool>,
    pub disposition_forced: Option<bool>,
    pub disposition_commentary: Option<bool>,
    pub lineage_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSynthesisOperationRecord {
    pub operation: AudioSynthesisOperation,
    pub companions: Vec<AudioSynthesisCompanion>,
}

impl AudioSynthesisOperationRecord {
    /// Whether this operation adds the same tracks in the same codec, channels and container.
    #[must_use]
    pub fn has_settings_of(
        &self,
        planned: &NewAudioSynthesisOperation,
        companions: &[NewAudioSynthesisCompanion],
    ) -> bool {
        self.operation.target_codec == planned.target_codec
            && self.operation.target_channels == planned.target_channels
            && self.operation.container == planned.container
            && self.companions.len() == companions.len()
            && self
                .companions
                .iter()
                .zip(companions)
                .all(|(stored, planned)| {
                    stored.companion_id == planned.companion_id
                        && stored.source_snapshot_stream_id == planned.source_snapshot_stream_id
                        && stored.source_provider_stream_index
                            == planned.source_provider_stream_index
                        && stored.result_snapshot_stream_id == planned.result_snapshot_stream_id
                })
    }
}

pub type NewAudioSynthesisClaim = NewAudioOperationClaim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAudioSynthesisDispatchAttempt {
    pub dispatch_lease_id: LeaseId,
    pub worker_id: WorkerId,
    pub worker_epoch: u32,
    pub idempotency_key: String,
    pub attempt_directory: String,
    pub staging_path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BindAudioSynthesisOperation {
    pub operation_id: AudioSynthesisOperationId,
    pub claim: NewAudioSynthesisClaim,
    pub staging_path: String,
    pub expected_size_bytes: u64,
    pub expected_checksum: String,
    pub worker_result: Value,
    pub artifact_handle_id: ArtifactHandleId,
    pub artifact_location_id: ArtifactLocationId,
    pub companions: Vec<StagedAudioSynthesisCompanion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidateAudioSynthesisOperation {
    pub operation_id: AudioSynthesisOperationId,
    pub verification_id: ArtifactVerificationId,
    pub probe_worker_id: WorkerId,
    pub probe_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAudioSynthesisCompanion {
    pub companion_id: String,
    pub result_provider_stream_index: u32,
    pub codec: String,
    pub channels: u32,
    pub language: Option<String>,
    pub title: Option<String>,
    pub disposition_default: bool,
    pub disposition_forced: bool,
    pub disposition_commentary: bool,
    pub result_facts: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeAudioSynthesisOperation {
    pub operation_id: AudioSynthesisOperationId,
    pub commit_record_id: ArtifactCommitRecordId,
    pub result_file_asset_id: FileAssetId,
    pub result_file_version_id: FileVersionId,
    pub result_file_location_id: FileLocationId,
    pub result_media_snapshot_id: MediaSnapshotId,
    pub recorded_at: OffsetDateTime,
}

pub type AudioSynthesisDispatchAttemptStatus = AudioDispatchAttemptStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSynthesisDispatchAttempt {
    pub id: AudioSynthesisDispatchAttemptId,
    pub operation_id: AudioSynthesisOperationId,
    pub generation: u32,
    pub dispatch_lease_id: LeaseId,
    pub worker_id: WorkerId,
    pub worker_epoch: u32,
    pub idempotency_key: String,
    pub attempt_directory: String,
    pub staging_path: String,
    pub status: AudioSynthesisDispatchAttemptStatus,
}

#[derive(Debug, Clone)]
pub struct SqliteAudioSynthesisOperationRepo {
    pool: SqlitePool,
}

impl SqliteAudioSynthesisOperationRepo {
    pub async fn for_verification_in_tx(
        tx: &mut StoreTx<'_>,
        verification_id: ArtifactVerificationId,
    ) -> Result<Option<AudioSynthesisOperationRecord>, VoomError> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM audio_synthesis_operations WHERE verification_id = ? ORDER BY id",
        )
        .bind(i64_from_u64(
            verification_id.0,
            "synthesis verification association",
        )?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("synthesis verification association", error)
        })?;
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            let id = AudioSynthesisOperationId(u64_from_i64(id, "synthesis operation id")?);
            if id.0 == 0 {
                return Err(VoomError::database(
                    "synthesis operation id is zero".to_owned(),
                ));
            }
            records.push(load_record_by_id(tx, id).await?.ok_or_else(|| {
                VoomError::database("synthesis verification association disappeared".to_owned())
            })?);
        }
        if records.len() > 1 {
            return Err(VoomError::database(
                "synthesis verification association is ambiguous".to_owned(),
            ));
        }
        Ok(records.pop())
    }

    pub async fn require_committed_lineage_in_tx(
        tx: &mut StoreTx<'_>,
        record: &AudioSynthesisOperationRecord,
    ) -> Result<AudioSynthesisDispatchAttempt, VoomError> {
        let attempt = Self::get_dispatch_attempt_in_tx(
            tx,
            record.operation.id,
            record.operation.dispatch_generation,
        )
        .await?
        .ok_or_else(|| {
            VoomError::database(
                "committed synthesis lacks its exact dispatch generation".to_owned(),
            )
        })?;
        if record.operation.state != AudioSynthesisOperationState::Committed
            || record.companions.is_empty()
        {
            return Err(VoomError::database(
                "audio synthesis canonical reuse is not committed".to_owned(),
            ));
        }
        if attempt.status != AudioSynthesisDispatchAttemptStatus::Terminal
            || record.operation.staging_path.as_ref() != Some(&attempt.staging_path)
        {
            return Err(VoomError::database(
                "committed synthesis attempt is not terminal or has a different staging path"
                    .to_owned(),
            ));
        }
        for companion in &record.companions {
            let present: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM audio_synthesis_stream_lineage \
                 WHERE id = ? AND companion_id = ? AND source_file_version_id = ? \
                   AND source_media_snapshot_id = ? AND source_snapshot_stream_id = ? \
                   AND source_provider_stream_index = ? AND result_file_version_id = ? \
                   AND result_media_snapshot_id = ? AND result_snapshot_stream_id = ? \
                   AND result_provider_stream_index = ? AND codec = ? AND channels = ? \
                   AND language IS ? AND title IS ? AND disposition_default = ? \
                   AND disposition_forced = ? AND disposition_commentary = ?)",
            )
            .bind(
                companion
                    .lineage_id
                    .map(|id| i64_from_u64(id, "synthesis lineage id"))
                    .transpose()?,
            )
            .bind(i64_from_u64(companion.id, "synthesis companion id")?)
            .bind(i64_from_u64(
                record.operation.source_file_version_id.0,
                "synthesis source version",
            )?)
            .bind(i64_from_u64(
                record.operation.source_media_snapshot_id.0,
                "synthesis source snapshot",
            )?)
            .bind(&companion.source_snapshot_stream_id)
            .bind(i64::from(companion.source_provider_stream_index))
            .bind(
                record
                    .operation
                    .result_file_version_id
                    .map(|id| i64_from_u64(id.0, "synthesis result version"))
                    .transpose()?,
            )
            .bind(
                record
                    .operation
                    .result_media_snapshot_id
                    .map(|id| i64_from_u64(id.0, "synthesis result snapshot"))
                    .transpose()?,
            )
            .bind(&companion.result_snapshot_stream_id)
            .bind(companion.result_provider_stream_index.map(i64::from))
            .bind(&companion.codec)
            .bind(companion.channels.map(i64::from))
            .bind(&companion.language)
            .bind(&companion.title)
            .bind(companion.disposition_default)
            .bind(companion.disposition_forced)
            .bind(companion.disposition_commentary)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|error| {
                VoomError::database_context("synthesis canonical lineage proof", error)
            })?;
            if !present {
                return Err(VoomError::database(
                    "committed synthesis lineage differs from canonical companion".to_owned(),
                ));
            }
        }
        Ok(attempt)
    }

    pub async fn claimed_for_lease_in_tx(
        tx: &mut StoreTx<'_>,
        lease_id: LeaseId,
    ) -> Result<Option<(AudioSynthesisOperationRecord, NewAudioSynthesisClaim)>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, claim_token, claim_expires_at FROM audio_synthesis_operations \
             WHERE claim_lease_id = ? ORDER BY id",
        )
        .bind(i64_from_u64(lease_id.0, "audio synthesis source lease")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("audio synthesis lease association", error))?;
        let mut decoded = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row
                .try_get("id")
                .map_err(|error| map_row_err("audio_synthesis_operations", error))?;
            let token: String = row
                .try_get("claim_token")
                .map_err(|error| map_row_err("audio_synthesis_operations", error))?;
            let expiry: String = row
                .try_get("claim_expires_at")
                .map_err(|error| map_row_err("audio_synthesis_operations", error))?;
            let id = AudioSynthesisOperationId(u64_from_i64(id, "audio synthesis operation id")?);
            if id.0 == 0 {
                return Err(VoomError::database(
                    "audio synthesis operation id is zero".to_owned(),
                ));
            }
            let record = load_record_by_id(tx, id).await?.ok_or_else(|| {
                VoomError::database("audio synthesis association disappeared".to_owned())
            })?;
            if token.is_empty() {
                return Err(VoomError::database(
                    "audio synthesis claim token is empty".to_owned(),
                ));
            }
            let claim = NewAudioSynthesisClaim {
                operation_key: record.operation.operation_key.clone(),
                expected_generation: record.operation.dispatch_generation,
                lease_id,
                claim_token: token,
                expires_at: super::common::parse_iso8601(&expiry)?,
            };
            decoded.push((record, claim));
        }
        if decoded.len() > 1 {
            return Err(VoomError::database(
                "source lease has ambiguous audio synthesis operations".to_owned(),
            ));
        }
        Ok(decoded.pop())
    }

    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }

    pub async fn create_planned(
        &self,
        input: NewAudioSynthesisOperation,
        companions: &[NewAudioSynthesisCompanion],
        now: OffsetDateTime,
    ) -> Result<AudioSynthesisOperationRecord, VoomError> {
        validate_new_operation(&input, companions)?;
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: create_planned",
        )
        .await?;
        let record = Self::create_planned_in_tx(&mut tx, &input, companions, now).await?;
        tx.commit()
            .await
            .map_err(|error| VoomError::database_context("audio synthesis create commit", error))?;
        Ok(record)
    }

    pub async fn create_planned_in_tx(
        tx: &mut StoreTx<'_>,
        input: &NewAudioSynthesisOperation,
        companions: &[NewAudioSynthesisCompanion],
        now: OffsetDateTime,
    ) -> Result<AudioSynthesisOperationRecord, VoomError> {
        validate_new_operation(input, companions)?;
        if let Some(mut existing) = load_record_by_key(tx, &input.operation_key).await? {
            let snapshot = input.source_media_snapshot_id;
            if existing.operation.source_media_snapshot_id != snapshot
                && existing.operation.state == AudioSynthesisOperationState::Planned
            {
                follow_newer_scan_in_tx(tx, existing.operation.id, snapshot).await?;
                existing.operation.source_media_snapshot_id = snapshot;
            }
            require_exact_replay(&existing, input, companions)?;
            return Ok(existing);
        }
        let operation_id = insert_operation(tx, input, now).await?;
        insert_companions(tx, operation_id, companions).await?;
        load_record_by_id(tx, operation_id)
            .await?
            .ok_or_else(|| VoomError::Internal("audio synthesis operation disappeared".to_owned()))
    }

    pub async fn get_by_key(
        &self,
        operation_key: &str,
    ) -> Result<Option<AudioSynthesisOperationRecord>, VoomError> {
        let mut tx =
            begin_read_only(&StorePool::wrap(&self.pool), "audio_synthesis: get_by_key").await?;
        let record = load_record_by_key(&mut tx, operation_key).await?;
        tx.commit()
            .await
            .map_err(|error| VoomError::database_context("audio synthesis get commit", error))?;
        Ok(record)
    }

    pub async fn get_by_key_in_tx(
        tx: &mut StoreTx<'_>,
        operation_key: &str,
    ) -> Result<Option<AudioSynthesisOperationRecord>, VoomError> {
        load_record_by_key(tx, operation_key).await
    }

    pub async fn bind_staged_in_tx(
        tx: &mut StoreTx<'_>,
        input: &BindAudioSynthesisOperation,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        require_live_planned_claim(tx, &input.claim, now).await?;
        if input.companions.is_empty() {
            return Err(VoomError::Config(
                "audio synthesis stage requires companion facts".to_owned(),
            ));
        }
        for companion in &input.companions {
            let result = sqlx::query(
                "UPDATE audio_synthesis_companions SET result_provider_stream_index = ?, \
                 codec = ?, channels = ?, language = ?, title = ?, disposition_default = ?, \
                 disposition_forced = ?, disposition_commentary = ?, result_facts = ? \
                 WHERE operation_id = ? AND companion_id = ? \
                 AND result_provider_stream_index IS NULL",
            )
            .bind(i64::from(companion.result_provider_stream_index))
            .bind(&companion.codec)
            .bind(i64::from(companion.channels))
            .bind(&companion.language)
            .bind(&companion.title)
            .bind(i64::from(companion.disposition_default))
            .bind(i64::from(companion.disposition_forced))
            .bind(i64::from(companion.disposition_commentary))
            .bind(
                serde_json::to_string(&companion.result_facts).map_err(|error| {
                    VoomError::Internal(format!("encode audio synthesis result facts: {error}"))
                })?,
            )
            .bind(i64_from_u64(
                input.operation_id.0,
                concat!(module_path!(), ": ", stringify!(input.operation_id)),
            )?)
            .bind(&companion.companion_id)
            .execute(tx.raw_conn())
            .await
            .map_err(|error| {
                VoomError::database_context("stage audio synthesis companion", error)
            })?;
            require_one_update(
                result.rows_affected(),
                &format!("audio synthesis companion {}", companion.companion_id),
            )?;
        }
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations SET state = 'staged', staging_path = ?, \
             expected_size_bytes = ?, expected_checksum = ?, worker_result = ?, \
             artifact_handle_id = ?, artifact_location_id = ? \
             WHERE id = ? AND state = 'planned' AND claim_lease_id = ? AND claim_token = ? \
             AND claim_expires_at > ?",
        )
        .bind(&input.staging_path)
        .bind(i64_from_u64(
            input.expected_size_bytes,
            concat!(module_path!(), ": ", stringify!(input.expected_size_bytes)),
        )?)
        .bind(&input.expected_checksum)
        .bind(
            serde_json::to_string(&input.worker_result).map_err(|error| {
                VoomError::Internal(format!("encode audio synthesis worker result: {error}"))
            })?,
        )
        .bind(i64_from_u64(
            input.artifact_handle_id.0,
            concat!(module_path!(), ": ", stringify!(input.artifact_handle_id.0)),
        )?)
        .bind(i64_from_u64(
            input.artifact_location_id.0,
            concat!(
                module_path!(),
                ": ",
                stringify!(input.artifact_location_id.0)
            ),
        )?)
        .bind(i64_from_u64(
            input.operation_id.0,
            concat!(module_path!(), ": ", stringify!(input.operation_id)),
        )?)
        .bind(lease_id_param(input.claim.lease_id)?)
        .bind(&input.claim.claim_token)
        .bind(iso8601(now)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("stage audio synthesis operation", error))?;
        require_one_update(result.rows_affected(), "audio synthesis operation stage")
    }

    pub async fn record_validation(
        &self,
        input: &ValidateAudioSynthesisOperation,
    ) -> Result<(), VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: record_validation",
        )
        .await?;
        Self::record_validation_in_tx(&mut tx, input).await?;
        tx.commit().await.map_err(|error| {
            VoomError::database_context("audio synthesis validation commit", error)
        })
    }

    pub async fn record_validation_in_tx(
        tx: &mut StoreTx<'_>,
        input: &ValidateAudioSynthesisOperation,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations SET verification_id = ?, probe_worker_id = ?, \
             probe_payload = ? WHERE id = ? AND state = 'staged' AND verification_id IS NULL \
             AND probe_worker_id IS NULL AND probe_payload IS NULL",
        )
        .bind(i64_from_u64(
            input.verification_id.0,
            concat!(module_path!(), ": ", stringify!(input.verification_id.0)),
        )?)
        .bind(i64_from_u64(
            input.probe_worker_id.0,
            concat!(module_path!(), ": ", stringify!(input.probe_worker_id.0)),
        )?)
        .bind(
            serde_json::to_string(&input.probe_payload).map_err(|error| {
                VoomError::Internal(format!("encode audio synthesis probe payload: {error}"))
            })?,
        )
        .bind(i64_from_u64(
            input.operation_id.0,
            concat!(module_path!(), ": ", stringify!(input.operation_id)),
        )?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("validate audio synthesis operation", error)
        })?;
        require_one_update(
            result.rows_affected(),
            "audio synthesis operation validation",
        )
    }

    pub async fn finalize_in_tx(
        tx: &mut StoreTx<'_>,
        input: &FinalizeAudioSynthesisOperation,
    ) -> Result<(), VoomError> {
        let operation = load_record_by_id(tx, input.operation_id)
            .await?
            .ok_or_else(|| VoomError::NotFound("audio synthesis operation".to_owned()))?;
        if operation.operation.state == AudioSynthesisOperationState::Committed {
            return require_exact_finalization(&operation.operation, input);
        }
        if operation.operation.state != AudioSynthesisOperationState::Staged {
            return Err(VoomError::Conflict(
                "audio synthesis operation is not staged for finalization".to_owned(),
            ));
        }
        for companion in &operation.companions {
            insert_stream_lineage(tx, &operation.operation, companion, input).await?;
        }
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations SET state = 'committed', commit_record_id = ?, \
             result_file_asset_id = ?, result_file_version_id = ?, result_file_location_id = ?, \
             result_media_snapshot_id = ?, claim_lease_id = NULL, claim_token = NULL, \
             claim_expires_at = NULL, finished_at = ? WHERE id = ? AND state = 'staged'",
        )
        .bind(i64_from_u64(
            input.commit_record_id.0,
            concat!(module_path!(), ": ", stringify!(input.commit_record_id.0)),
        )?)
        .bind(i64_from_u64(
            input.result_file_asset_id.0,
            concat!(
                module_path!(),
                ": ",
                stringify!(input.result_file_asset_id.0)
            ),
        )?)
        .bind(i64_from_u64(
            input.result_file_version_id.0,
            concat!(
                module_path!(),
                ": ",
                stringify!(input.result_file_version_id.0)
            ),
        )?)
        .bind(i64_from_u64(
            input.result_file_location_id.0,
            concat!(
                module_path!(),
                ": ",
                stringify!(input.result_file_location_id.0)
            ),
        )?)
        .bind(i64_from_u64(
            input.result_media_snapshot_id.0,
            concat!(
                module_path!(),
                ": ",
                stringify!(input.result_media_snapshot_id.0)
            ),
        )?)
        .bind(iso8601(input.recorded_at)?)
        .bind(i64_from_u64(
            input.operation_id.0,
            concat!(module_path!(), ": ", stringify!(input.operation_id)),
        )?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("finalize audio synthesis operation", error)
        })?;
        require_one_update(
            result.rows_affected(),
            "audio synthesis operation finalization",
        )
    }

    /// Return the producer bound to an abandoned receiptless commit to `planned` at
    /// its next dispatch generation (#936). No write when no producer is bound to the
    /// verification; any shape other than an exactly staged, terminally dispatched
    /// producer contradicts a pending commit and is a database error.
    pub async fn reset_abandoned_in_tx(
        tx: &mut StoreTx<'_>,
        verification_id: ArtifactVerificationId,
        artifact_handle_id: ArtifactHandleId,
        source_file_version_id: FileVersionId,
    ) -> Result<(), VoomError> {
        let Some(record) = Self::for_verification_in_tx(tx, verification_id).await? else {
            return Ok(());
        };
        let operation = &record.operation;
        let attempt =
            Self::get_dispatch_attempt_in_tx(tx, operation.id, operation.dispatch_generation)
                .await?;
        let terminal = attempt.is_some_and(|attempt| {
            attempt.status == AudioSynthesisDispatchAttemptStatus::Terminal
                && operation.staging_path.as_ref() == Some(&attempt.staging_path)
        });
        if operation.state != AudioSynthesisOperationState::Staged
            || operation.artifact_handle_id != Some(artifact_handle_id)
            || operation.source_file_version_id != source_file_version_id
            || operation.commit_record_id.is_some()
            || operation.result_file_version_id.is_some()
            || record
                .companions
                .iter()
                .any(|companion| companion.lineage_id.is_some())
            || !terminal
        {
            return Err(VoomError::database(format!(
                "abandoned commit's synthesis producer {} is not exactly staged",
                operation.operation_key
            )));
        }
        let next = operation
            .dispatch_generation
            .checked_add(1)
            .ok_or_else(|| {
                VoomError::database("synthesis dispatch generation overflow".to_owned())
            })?;
        let id = i64_from_u64(operation.id.0, "abandoned synthesis operation")?;
        sqlx::query(
            "UPDATE audio_synthesis_companions SET result_provider_stream_index = NULL, \
             codec = NULL, channels = NULL, language = NULL, title = NULL, \
             disposition_default = NULL, disposition_forced = NULL, \
             disposition_commentary = NULL, result_facts = NULL WHERE operation_id = ?",
        )
        .bind(id)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("reset abandoned synthesis companions", error)
        })?;
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations SET state = 'planned', dispatch_generation = ?, \
             claim_lease_id = NULL, claim_token = NULL, claim_expires_at = NULL, \
             staging_path = NULL, expected_size_bytes = NULL, expected_checksum = NULL, \
             worker_result = NULL, artifact_handle_id = NULL, artifact_location_id = NULL, \
             verification_id = NULL, probe_worker_id = NULL, probe_payload = NULL \
             WHERE id = ? AND state = 'staged' AND dispatch_generation = ? \
             AND verification_id = ?",
        )
        .bind(i64::from(next))
        .bind(id)
        .bind(i64::from(operation.dispatch_generation))
        .bind(i64_from_u64(
            verification_id.0,
            "abandoned synthesis verification",
        )?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("reset abandoned synthesis operation", error)
        })?;
        require_one_update(result.rows_affected(), "abandoned synthesis operation")
    }

    /// Whether `lease_id` dispatched a terminal producer generation that has since
    /// been superseded by abandonment: its completion lost the producer rather than
    /// finding corruption. Quarantined or active attempts are excluded because their
    /// outcome is unknown.
    pub async fn lease_attempt_superseded_in_tx(
        tx: &mut StoreTx<'_>,
        lease_id: LeaseId,
    ) -> Result<bool, VoomError> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audio_synthesis_dispatch_attempts attempt \
             JOIN audio_synthesis_operations operation ON operation.id = attempt.operation_id \
             WHERE attempt.dispatch_lease_id = ? AND attempt.status = 'terminal' \
               AND attempt.generation < operation.dispatch_generation)",
        )
        .bind(i64_from_u64(lease_id.0, "superseded synthesis lease")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("superseded synthesis lease", error))
    }

    pub async fn acquire_claim(
        &self,
        claim: &NewAudioSynthesisClaim,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: acquire_claim",
        )
        .await?;
        Self::acquire_claim_in_tx(&mut tx, claim, now).await?;
        tx.commit()
            .await
            .map_err(|error| VoomError::database_context("audio synthesis claim commit", error))
    }

    pub async fn acquire_claim_in_tx(
        tx: &mut StoreTx<'_>,
        claim: &NewAudioSynthesisClaim,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        validate_claim(claim, now)?;
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations \
             SET claim_lease_id = ?, claim_token = ?, claim_expires_at = ? \
             WHERE operation_key = ? AND dispatch_generation = ? AND state != 'committed' \
             AND (claim_token IS NULL OR claim_expires_at <= ? \
                  OR (claim_lease_id = ? AND claim_token = ?))",
        )
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .bind(iso8601(claim.expires_at)?)
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(iso8601(now)?)
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("acquire audio synthesis claim", error))?;
        require_one_update(
            result.rows_affected(),
            &format!("audio synthesis operation {} claim", claim.operation_key),
        )
    }

    pub async fn assert_live_claim(
        &self,
        claim: &NewAudioSynthesisClaim,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audio_synthesis_operations \
             WHERE operation_key = ? AND dispatch_generation = ? AND state != 'committed' \
             AND claim_lease_id = ? AND claim_token = ? AND claim_expires_at > ?)",
        )
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .bind(iso8601(now)?)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("assert audio synthesis claim", error))?;
        if present {
            return Ok(());
        }
        Err(VoomError::Conflict(format!(
            "audio synthesis operation {} lost its exact live claim",
            claim.operation_key
        )))
    }

    pub async fn renew_claims_for_lease_in_tx(
        tx: &mut StoreTx<'_>,
        lease_id: LeaseId,
        expires_at: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let lease_id = lease_id_param(lease_id)?;
        let now = iso8601(now)?;
        let claimed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audio_synthesis_operations \
             WHERE claim_lease_id = ? AND claim_token IS NOT NULL AND state != 'committed'",
        )
        .bind(lease_id)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("count audio synthesis claims for heartbeat", error)
        })?;
        let claimed = u64::try_from(claimed).map_err(|error| {
            VoomError::database(format!(
                "audio synthesis claim count is invalid for lease {lease_id}: {error}"
            ))
        })?;
        let renewed = sqlx::query(
            "UPDATE audio_synthesis_operations SET claim_expires_at = ? \
             WHERE claim_lease_id = ? AND claim_token IS NOT NULL AND state != 'committed' \
               AND claim_expires_at > ?",
        )
        .bind(iso8601(expires_at)?)
        .bind(lease_id)
        .bind(now)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("renew audio synthesis claims with heartbeat", error)
        })?
        .rows_affected();
        if claimed == renewed {
            return Ok(());
        }
        Err(VoomError::Conflict(format!(
            "workflow lease {lease_id} heartbeat cannot renew an expired audio synthesis claim"
        )))
    }

    /// Releases exactly one current planned claim.
    pub async fn release_claim_exact(
        &self,
        claim: &NewAudioSynthesisClaim,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations \
             SET claim_lease_id = NULL, claim_token = NULL, claim_expires_at = NULL \
             WHERE operation_key = ? AND dispatch_generation = ? AND state = 'planned' \
             AND claim_lease_id = ? AND claim_token = ?",
        )
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .execute(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("release audio synthesis claim", error))?;
        require_one_update(
            result.rows_affected(),
            &format!("audio synthesis operation {} claim", claim.operation_key),
        )
    }

    pub async fn abandon_planned_generation(
        &self,
        claim: &NewAudioSynthesisClaim,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE audio_synthesis_operations \
             SET dispatch_generation = dispatch_generation + 1, claim_lease_id = NULL, \
                 claim_token = NULL, claim_expires_at = NULL \
             WHERE operation_key = ? AND state = 'planned' AND dispatch_generation = ? \
             AND claim_lease_id = ? AND claim_token = ? AND claim_expires_at > ?",
        )
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .bind(iso8601(now)?)
        .execute(&self.pool)
        .await
        .map_err(|error| {
            VoomError::database_context("abandon audio synthesis generation", error)
        })?;
        require_one_update(
            result.rows_affected(),
            &format!(
                "audio synthesis operation {} generation",
                claim.operation_key
            ),
        )
    }

    pub async fn record_dispatch_attempt(
        &self,
        claim: &NewAudioSynthesisClaim,
        attempt: &NewAudioSynthesisDispatchAttempt,
        now: OffsetDateTime,
    ) -> Result<AudioSynthesisDispatchAttempt, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: record_dispatch_attempt",
        )
        .await?;
        let stored = Self::record_dispatch_attempt_in_tx(&mut tx, claim, attempt, now).await?;
        tx.commit().await.map_err(|error| {
            VoomError::database_context("audio synthesis dispatch commit", error)
        })?;
        Ok(stored)
    }

    pub async fn record_dispatch_attempt_in_tx(
        tx: &mut StoreTx<'_>,
        claim: &NewAudioSynthesisClaim,
        attempt: &NewAudioSynthesisDispatchAttempt,
        now: OffsetDateTime,
    ) -> Result<AudioSynthesisDispatchAttempt, VoomError> {
        validate_dispatch_attempt(attempt)?;
        if attempt.dispatch_lease_id != claim.lease_id {
            return Err(VoomError::Config(
                "audio synthesis dispatch lease must match the creating claim".to_owned(),
            ));
        }
        let operation_id = require_live_planned_claim(tx, claim, now).await?;
        let result = sqlx::query(
            "INSERT INTO audio_synthesis_dispatch_attempts \
             (operation_id, generation, dispatch_lease_id, worker_id, worker_epoch, idempotency_key, \
              attempt_directory, staging_path, status, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            operation_id.0,
            concat!(module_path!(), ": ", stringify!(operation_id)),
        )?)
        .bind(i64::from(claim.expected_generation))
        .bind(i64_from_u64(
            attempt.dispatch_lease_id.0,
            concat!(
                module_path!(),
                ": ",
                stringify!(attempt.dispatch_lease_id.0)
            ),
        )?)
        .bind(i64_from_u64(
            attempt.worker_id.0,
            concat!(module_path!(), ": ", stringify!(attempt.worker_id)),
        )?)
        .bind(i64::from(attempt.worker_epoch))
        .bind(&attempt.idempotency_key)
        .bind(&attempt.attempt_directory)
        .bind(&attempt.staging_path)
        .bind(AudioSynthesisDispatchAttemptStatus::Active.as_str())
        .bind(iso8601(now)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("insert audio synthesis dispatch attempt", error)
        })?;
        load_dispatch_attempt(tx, result.last_insert_rowid()).await
    }

    pub async fn get_dispatch_attempt(
        &self,
        operation_id: AudioSynthesisOperationId,
        generation: u32,
    ) -> Result<Option<AudioSynthesisDispatchAttempt>, VoomError> {
        let mut tx = begin_read_only(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: get_dispatch_attempt",
        )
        .await?;
        let attempt = Self::get_dispatch_attempt_in_tx(&mut tx, operation_id, generation).await?;
        tx.commit().await.map_err(|error| {
            VoomError::database_context("audio synthesis dispatch attempt get commit", error)
        })?;
        Ok(attempt)
    }

    pub async fn get_dispatch_attempt_in_tx(
        tx: &mut StoreTx<'_>,
        operation_id: AudioSynthesisOperationId,
        generation: u32,
    ) -> Result<Option<AudioSynthesisDispatchAttempt>, VoomError> {
        let attempt_id: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM audio_synthesis_dispatch_attempts \
             WHERE operation_id = ? AND generation = ?",
        )
        .bind(i64_from_u64(
            operation_id.0,
            concat!(module_path!(), ": ", stringify!(operation_id)),
        )?)
        .bind(i64::from(generation))
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("audio synthesis dispatch attempt find", error)
        })?;
        let Some(attempt_id) = attempt_id else {
            return Ok(None);
        };
        let attempt = load_dispatch_attempt(tx, attempt_id).await?;
        Ok(Some(attempt))
    }

    pub async fn mark_dispatch_terminal(
        &self,
        claim: &NewAudioSynthesisClaim,
        attempt_id: AudioSynthesisDispatchAttemptId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: dispatch terminal",
        )
        .await?;
        Self::mark_dispatch_terminal_in_tx(&mut tx, claim, attempt_id, now).await?;
        tx.commit().await.map_err(|error| {
            VoomError::database_context("audio synthesis dispatch terminal commit", error)
        })
    }

    pub async fn mark_dispatch_terminal_in_tx(
        tx: &mut StoreTx<'_>,
        claim: &NewAudioSynthesisClaim,
        attempt_id: AudioSynthesisDispatchAttemptId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let now = iso8601(now)?;
        let result = sqlx::query(
            "UPDATE audio_synthesis_dispatch_attempts \
             SET status = ?, evidence_kind = 'terminal_response', evidence_at = ? \
             WHERE id = ? AND status = ? AND operation_id = \
             (SELECT id FROM audio_synthesis_operations WHERE operation_key = ? \
              AND dispatch_generation = ? AND claim_lease_id = ? AND claim_token = ? \
              AND claim_expires_at > ?)",
        )
        .bind(AudioSynthesisDispatchAttemptStatus::Terminal.as_str())
        .bind(&now)
        .bind(i64_from_u64(
            attempt_id.0,
            concat!(module_path!(), ": ", stringify!(attempt_id)),
        )?)
        .bind(AudioSynthesisDispatchAttemptStatus::Active.as_str())
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .bind(&now)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("complete audio synthesis dispatch", error))?;
        require_one_update(
            result.rows_affected(),
            &format!("audio synthesis dispatch attempt {attempt_id}"),
        )
    }

    /// Move a planned operation past generation `generation`, whose encoder was started by a
    /// lease that has ended, and return the generation a new encoder may use (ADR 0173).
    ///
    /// Clearing the claim is what keeps the old encoder out: its completion finds no operation.
    /// Returns `None`, and changes nothing, when that lease is still held or the operation is no
    /// longer planned.
    pub async fn supersede_ended_attempt_in_tx(
        tx: &mut StoreTx<'_>,
        operation_id: AudioSynthesisOperationId,
        generation: u32,
    ) -> Result<Option<u32>, VoomError> {
        let id = i64_from_u64(operation_id.0, "superseded audio synthesis operation")?;
        let advanced = sqlx::query(
            "UPDATE audio_synthesis_operations \
             SET dispatch_generation = dispatch_generation + 1, claim_lease_id = NULL, \
                 claim_token = NULL, claim_expires_at = NULL \
             WHERE id = ? AND state = 'planned' AND dispatch_generation = ? \
             AND NOT EXISTS (SELECT 1 FROM leases \
                 WHERE leases.id = claim_lease_id AND leases.state = 'held')",
        )
        .bind(id)
        .bind(i64::from(generation))
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("supersede audio synthesis generation", error)
        })?;
        if advanced.rows_affected() == 0 {
            return Ok(None);
        }
        sqlx::query(
            "UPDATE audio_synthesis_dispatch_attempts SET status = 'quarantined' \
             WHERE operation_id = ? AND generation = ? AND status = 'active'",
        )
        .bind(id)
        .bind(i64::from(generation))
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("quarantine audio synthesis attempt", error)
        })?;
        Ok(Some(generation + 1))
    }

    pub async fn quarantine_and_advance_generation(
        &self,
        claim: &NewAudioSynthesisClaim,
        attempt_id: AudioSynthesisDispatchAttemptId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "audio_synthesis: quarantine_and_advance_generation",
        )
        .await?;
        let now = iso8601(now)?;
        let quarantined = sqlx::query(
            "UPDATE audio_synthesis_dispatch_attempts SET status = ? \
             WHERE id = ? AND status = ? AND generation = ? \
             AND operation_id = (SELECT id FROM audio_synthesis_operations \
                 WHERE operation_key = ? AND state = 'planned' AND dispatch_generation = ? \
                 AND claim_lease_id = ? AND claim_token = ? AND claim_expires_at > ?)",
        )
        .bind(AudioSynthesisDispatchAttemptStatus::Quarantined.as_str())
        .bind(i64_from_u64(
            attempt_id.0,
            concat!(module_path!(), ": ", stringify!(attempt_id)),
        )?)
        .bind(AudioSynthesisDispatchAttemptStatus::Active.as_str())
        .bind(i64::from(claim.expected_generation))
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .bind(&now)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("quarantine audio synthesis dispatch", error)
        })?;
        require_one_update(
            quarantined.rows_affected(),
            &format!("audio synthesis dispatch attempt {attempt_id}"),
        )?;
        let advanced = sqlx::query(
            "UPDATE audio_synthesis_operations \
             SET dispatch_generation = dispatch_generation + 1, claim_lease_id = NULL, \
                 claim_token = NULL, claim_expires_at = NULL \
             WHERE operation_key = ? AND state = 'planned' AND dispatch_generation = ? \
             AND claim_lease_id = ? AND claim_token = ? AND claim_expires_at > ?",
        )
        .bind(&claim.operation_key)
        .bind(i64::from(claim.expected_generation))
        .bind(lease_id_param(claim.lease_id)?)
        .bind(&claim.claim_token)
        .bind(&now)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("advance audio synthesis generation", error)
        })?;
        require_one_update(
            advanced.rows_affected(),
            &format!(
                "audio synthesis operation {} generation",
                claim.operation_key
            ),
        )?;
        tx.commit().await.map_err(|error| {
            VoomError::database_context("audio synthesis generation commit", error)
        })
    }
}

impl Repository for SqliteAudioSynthesisOperationRepo {}

async fn insert_operation(
    tx: &mut StoreTx<'_>,
    input: &NewAudioSynthesisOperation,
    now: OffsetDateTime,
) -> Result<AudioSynthesisOperationId, VoomError> {
    let result = sqlx::query(
        "INSERT INTO audio_synthesis_operations \
         (operation_key, planned_operation_id, source_file_version_id, \
          source_media_snapshot_id, target_codec, target_channels, container, target_path, \
          state, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'planned', ?)",
    )
    .bind(&input.operation_key)
    .bind(&input.planned_operation_id)
    .bind(i64_from_u64(
        input.source_file_version_id.0,
        concat!(
            module_path!(),
            ": ",
            stringify!(input.source_file_version_id.0)
        ),
    )?)
    .bind(i64_from_u64(
        input.source_media_snapshot_id.0,
        concat!(
            module_path!(),
            ": ",
            stringify!(input.source_media_snapshot_id.0)
        ),
    )?)
    .bind(&input.target_codec)
    .bind(i64::from(input.target_channels))
    .bind(&input.container)
    .bind(&input.target_path)
    .bind(iso8601(now)?)
    .execute(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("insert audio synthesis operation", error))?;
    u64_from_i64(
        result.last_insert_rowid(),
        "audio_synthesis_dispatch_attempts.id",
    )
    .map(AudioSynthesisOperationId)
}

async fn insert_companions(
    tx: &mut StoreTx<'_>,
    operation_id: AudioSynthesisOperationId,
    companions: &[NewAudioSynthesisCompanion],
) -> Result<(), VoomError> {
    for (ordinal, companion) in companions.iter().enumerate() {
        sqlx::query(
            "INSERT INTO audio_synthesis_companions \
             (operation_id, ordinal, companion_id, source_snapshot_stream_id, \
              source_provider_stream_index, result_snapshot_stream_id) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            operation_id.0,
            concat!(module_path!(), ": ", stringify!(operation_id)),
        )?)
        .bind(i64_from_u64(
            u64::try_from(ordinal).map_err(|error| {
                VoomError::Config(format!(
                    "audio synthesis companion ordinal overflow: {error}"
                ))
            })?,
            concat!(
                module_path!(),
                ": ",
                stringify!(u64::try_from(ordinal).map_err(|error| {
                    VoomError::Config(format!(
                        "audio synthesis companion ordinal overflow: {error}"
                    ))
                })?)
            ),
        )?)
        .bind(&companion.companion_id)
        .bind(&companion.source_snapshot_stream_id)
        .bind(i64::from(companion.source_provider_stream_index))
        .bind(&companion.result_snapshot_stream_id)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("insert audio synthesis companion", error))?;
    }
    Ok(())
}

async fn load_record_by_key(
    tx: &mut StoreTx<'_>,
    operation_key: &str,
) -> Result<Option<AudioSynthesisOperationRecord>, VoomError> {
    let row = sqlx::query("SELECT * FROM audio_synthesis_operations WHERE operation_key = ?")
        .bind(operation_key)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("load audio synthesis operation", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    load_record_from_row(tx, &row).await.map(Some)
}

async fn load_record_by_id(
    tx: &mut StoreTx<'_>,
    operation_id: AudioSynthesisOperationId,
) -> Result<Option<AudioSynthesisOperationRecord>, VoomError> {
    let row = sqlx::query("SELECT * FROM audio_synthesis_operations WHERE id = ?")
        .bind(i64_from_u64(
            operation_id.0,
            concat!(module_path!(), ": ", stringify!(operation_id)),
        )?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("load audio synthesis operation", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    load_record_from_row(tx, &row).await.map(Some)
}

async fn load_record_from_row(
    tx: &mut StoreTx<'_>,
    row: &SqliteRow,
) -> Result<AudioSynthesisOperationRecord, VoomError> {
    let operation = decode_operation(row)?;
    let rows = sqlx::query(
        "SELECT companion.*, lineage.id AS lineage_id \
         FROM audio_synthesis_companions companion \
         LEFT JOIN audio_synthesis_stream_lineage lineage ON lineage.companion_id = companion.id \
         WHERE companion.operation_id = ? ORDER BY companion.ordinal",
    )
    .bind(i64_from_u64(
        operation.id.0,
        concat!(module_path!(), ": ", stringify!(operation.id)),
    )?)
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("load audio synthesis companions", error))?;
    let companions = rows
        .iter()
        .map(decode_companion)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AudioSynthesisOperationRecord {
        operation,
        companions,
    })
}

fn decode_operation(row: &SqliteRow) -> Result<AudioSynthesisOperation, VoomError> {
    let id = AudioSynthesisOperationId(row_u64(
        row,
        "id",
        "audio_synthesis_operations.id",
        synthesis_row_err,
    )?);
    Ok(AudioSynthesisOperation {
        id,
        operation_key: row.try_get("operation_key").map_err(synthesis_row_err)?,
        planned_operation_id: row
            .try_get("planned_operation_id")
            .map_err(synthesis_row_err)?,
        source_file_version_id: FileVersionId(row_u64(
            row,
            "source_file_version_id",
            "audio_synthesis_operations.source_file_version_id",
            synthesis_row_err,
        )?),
        source_media_snapshot_id: MediaSnapshotId(row_u64(
            row,
            "source_media_snapshot_id",
            "audio_synthesis_operations.source_media_snapshot_id",
            synthesis_row_err,
        )?),
        target_codec: row.try_get("target_codec").map_err(synthesis_row_err)?,
        target_channels: row_u32(row, "target_channels", synthesis_row_err)?,
        container: row.try_get("container").map_err(synthesis_row_err)?,
        target_path: row.try_get("target_path").map_err(synthesis_row_err)?,
        state: AudioSynthesisOperationState::parse(
            &row.try_get::<String, _>("state")
                .map_err(synthesis_row_err)?,
        )?,
        dispatch_generation: u32_from_i64(
            row.try_get("dispatch_generation")
                .map_err(synthesis_row_err)?,
        )?,
        staging_path: row.try_get("staging_path").map_err(synthesis_row_err)?,
        artifact_handle_id: optional_u64(row, "artifact_handle_id")?.map(ArtifactHandleId),
        artifact_location_id: optional_u64(row, "artifact_location_id")?.map(ArtifactLocationId),
        verification_id: optional_u64(row, "verification_id")?.map(ArtifactVerificationId),
        commit_record_id: optional_u64(row, "commit_record_id")?.map(ArtifactCommitRecordId),
        probe_worker_id: optional_u64(row, "probe_worker_id")?.map(WorkerId),
        probe_payload: optional_json(row, "probe_payload")?,
        worker_result: optional_json(row, "worker_result")?,
        result_file_asset_id: optional_u64(row, "result_file_asset_id")?.map(FileAssetId),
        result_file_version_id: optional_u64(row, "result_file_version_id")?.map(FileVersionId),
        result_file_location_id: optional_u64(row, "result_file_location_id")?.map(FileLocationId),
        result_media_snapshot_id: optional_u64(row, "result_media_snapshot_id")?
            .map(MediaSnapshotId),
    })
}

fn decode_companion(row: &SqliteRow) -> Result<AudioSynthesisCompanion, VoomError> {
    Ok(AudioSynthesisCompanion {
        id: row_u64(
            row,
            "id",
            "audio_synthesis_companions.id",
            synthesis_row_err,
        )?,
        operation_id: AudioSynthesisOperationId(row_u64(
            row,
            "operation_id",
            "audio_synthesis_companions.operation_id",
            synthesis_row_err,
        )?),
        ordinal: row_u32(row, "ordinal", synthesis_row_err)?,
        companion_id: row.try_get("companion_id").map_err(synthesis_row_err)?,
        source_snapshot_stream_id: row
            .try_get("source_snapshot_stream_id")
            .map_err(synthesis_row_err)?,
        source_provider_stream_index: u32_from_i64(
            row.try_get("source_provider_stream_index")
                .map_err(synthesis_row_err)?,
        )?,
        result_snapshot_stream_id: row
            .try_get("result_snapshot_stream_id")
            .map_err(synthesis_row_err)?,
        result_provider_stream_index: optional_u32(row, "result_provider_stream_index")?,
        codec: row.try_get("codec").map_err(synthesis_row_err)?,
        channels: optional_u32(row, "channels")?,
        language: row.try_get("language").map_err(synthesis_row_err)?,
        title: row.try_get("title").map_err(synthesis_row_err)?,
        disposition_default: optional_bool(row, "disposition_default")?,
        disposition_forced: optional_bool(row, "disposition_forced")?,
        disposition_commentary: optional_bool(row, "disposition_commentary")?,
        lineage_id: optional_u64(row, "lineage_id")?,
    })
}

fn optional_u32(row: &SqliteRow, field: &str) -> Result<Option<u32>, VoomError> {
    row.try_get::<Option<i64>, _>(field)
        .map_err(synthesis_row_err)?
        .map(u32_from_i64)
        .transpose()
}

fn optional_u64(row: &SqliteRow, field: &str) -> Result<Option<u64>, VoomError> {
    optional_row_u64(row, field, field, synthesis_row_err)
}

fn optional_bool(row: &SqliteRow, field: &str) -> Result<Option<bool>, VoomError> {
    let value = row
        .try_get::<Option<i64>, _>(field)
        .map_err(synthesis_row_err)?;
    match value {
        None => Ok(None),
        Some(0) => Ok(Some(false)),
        Some(1) => Ok(Some(true)),
        Some(value) => Err(VoomError::database(format!(
            "{field} contains invalid boolean {value}"
        ))),
    }
}

fn optional_json(row: &SqliteRow, field: &str) -> Result<Option<Value>, VoomError> {
    row.try_get::<Option<String>, _>(field)
        .map_err(synthesis_row_err)?
        .map(|value| {
            serde_json::from_str(&value).map_err(|error| {
                VoomError::database_context(
                    format!("audio synthesis {field} is invalid JSON"),
                    error,
                )
            })
        })
        .transpose()
}

async fn insert_stream_lineage(
    tx: &mut StoreTx<'_>,
    operation: &AudioSynthesisOperation,
    companion: &AudioSynthesisCompanion,
    input: &FinalizeAudioSynthesisOperation,
) -> Result<(), VoomError> {
    let result_index = companion.result_provider_stream_index.ok_or_else(|| {
        VoomError::Conflict("audio synthesis companion has no result provider index".to_owned())
    })?;
    let codec = companion
        .codec
        .as_deref()
        .ok_or_else(|| VoomError::Conflict("audio synthesis companion has no codec".to_owned()))?;
    let channels = companion.channels.ok_or_else(|| {
        VoomError::Conflict("audio synthesis companion has no channels".to_owned())
    })?;
    let defaults = (
        companion.disposition_default,
        companion.disposition_forced,
        companion.disposition_commentary,
    );
    let (Some(disposition_default), Some(disposition_forced), Some(disposition_commentary)) =
        defaults
    else {
        return Err(VoomError::Conflict(
            "audio synthesis companion has incomplete disposition facts".to_owned(),
        ));
    };
    sqlx::query(
        "INSERT INTO audio_synthesis_stream_lineage \
         (companion_id, source_file_version_id, source_media_snapshot_id, \
          source_snapshot_stream_id, source_provider_stream_index, result_file_version_id, \
          result_media_snapshot_id, result_snapshot_stream_id, result_provider_stream_index, \
          codec, channels, language, title, disposition_default, disposition_forced, \
          disposition_commentary, recorded_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(i64_from_u64(
        companion.id,
        concat!(module_path!(), ": ", stringify!(companion.id)),
    )?)
    .bind(i64_from_u64(
        operation.source_file_version_id.0,
        concat!(
            module_path!(),
            ": ",
            stringify!(operation.source_file_version_id.0)
        ),
    )?)
    .bind(i64_from_u64(
        operation.source_media_snapshot_id.0,
        concat!(
            module_path!(),
            ": ",
            stringify!(operation.source_media_snapshot_id.0)
        ),
    )?)
    .bind(&companion.source_snapshot_stream_id)
    .bind(i64::from(companion.source_provider_stream_index))
    .bind(i64_from_u64(
        input.result_file_version_id.0,
        concat!(
            module_path!(),
            ": ",
            stringify!(input.result_file_version_id.0)
        ),
    )?)
    .bind(i64_from_u64(
        input.result_media_snapshot_id.0,
        concat!(
            module_path!(),
            ": ",
            stringify!(input.result_media_snapshot_id.0)
        ),
    )?)
    .bind(&companion.result_snapshot_stream_id)
    .bind(i64::from(result_index))
    .bind(codec)
    .bind(i64::from(channels))
    .bind(&companion.language)
    .bind(&companion.title)
    .bind(i64::from(disposition_default))
    .bind(i64::from(disposition_forced))
    .bind(i64::from(disposition_commentary))
    .bind(iso8601(input.recorded_at)?)
    .execute(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("insert audio synthesis lineage", error))?;
    Ok(())
}

fn require_exact_finalization(
    operation: &AudioSynthesisOperation,
    input: &FinalizeAudioSynthesisOperation,
) -> Result<(), VoomError> {
    let exact = operation.commit_record_id == Some(input.commit_record_id)
        && operation.result_file_asset_id == Some(input.result_file_asset_id)
        && operation.result_file_version_id == Some(input.result_file_version_id)
        && operation.result_file_location_id == Some(input.result_file_location_id)
        && operation.result_media_snapshot_id == Some(input.result_media_snapshot_id);
    if exact {
        Ok(())
    } else {
        Err(VoomError::Conflict(
            "committed audio synthesis finalization differs from replay".to_owned(),
        ))
    }
}

fn validate_new_operation(
    input: &NewAudioSynthesisOperation,
    companions: &[NewAudioSynthesisCompanion],
) -> Result<(), VoomError> {
    let required = [
        input.operation_key.as_str(),
        input.planned_operation_id.as_str(),
        input.target_codec.as_str(),
        input.container.as_str(),
        input.target_path.as_str(),
    ];
    if required.iter().any(|value| value.trim().is_empty()) || input.target_channels == 0 {
        return Err(VoomError::Config(
            "audio synthesis operation has empty identity or target fields".to_owned(),
        ));
    }
    if companions.is_empty() {
        return Err(VoomError::Config(
            "audio synthesis operation requires companions".to_owned(),
        ));
    }
    validate_companions(companions)
}

fn validate_companions(companions: &[NewAudioSynthesisCompanion]) -> Result<(), VoomError> {
    let mut source_ids = HashSet::with_capacity(companions.len());
    let mut result_ids = HashSet::with_capacity(companions.len());
    let mut source_indexes = HashSet::with_capacity(companions.len());
    let mut previous_index = None;
    for companion in companions {
        let valid = !companion.companion_id.trim().is_empty()
            && !companion.source_snapshot_stream_id.trim().is_empty()
            && companion.companion_id == companion.result_snapshot_stream_id
            && source_ids.insert(&companion.source_snapshot_stream_id)
            && result_ids.insert(&companion.result_snapshot_stream_id)
            && source_indexes.insert(companion.source_provider_stream_index)
            && previous_index.is_none_or(|index| index < companion.source_provider_stream_index);
        if !valid {
            return Err(VoomError::Config(
                "audio synthesis companion descriptors are invalid or unordered".to_owned(),
            ));
        }
        previous_index = Some(companion.source_provider_stream_index);
    }
    Ok(())
}

fn validate_claim(claim: &NewAudioSynthesisClaim, now: OffsetDateTime) -> Result<(), VoomError> {
    if claim.operation_key.trim().is_empty()
        || claim.claim_token.trim().is_empty()
        || claim.expires_at <= now
    {
        return Err(VoomError::Config(
            "audio synthesis claim requires identity, token, and future expiry".to_owned(),
        ));
    }
    Ok(())
}

fn validate_dispatch_attempt(attempt: &NewAudioSynthesisDispatchAttempt) -> Result<(), VoomError> {
    if attempt.idempotency_key.trim().is_empty()
        || attempt.attempt_directory.trim().is_empty()
        || attempt.staging_path.trim().is_empty()
    {
        return Err(VoomError::Config(
            "audio synthesis dispatch requires key and exact paths".to_owned(),
        ));
    }
    Ok(())
}

/// Point a planned operation at a newer scan of the same file version (ADR 0173).
///
/// Every scan makes a new snapshot, so without this a rescan after a failed attempt would refuse
/// the step for good. When an encoder still holds the operation, admission refuses the step and
/// rolls this back.
async fn follow_newer_scan_in_tx(
    tx: &mut StoreTx<'_>,
    operation_id: AudioSynthesisOperationId,
    snapshot: MediaSnapshotId,
) -> Result<(), VoomError> {
    sqlx::query("UPDATE audio_synthesis_operations SET source_media_snapshot_id = ? WHERE id = ?")
        .bind(i64_from_u64(snapshot.0, "newer audio synthesis snapshot")?)
        .bind(i64_from_u64(
            operation_id.0,
            "rescanned audio synthesis operation",
        )?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("audio synthesis newer scan", error))?;
    Ok(())
}

fn require_exact_replay(
    stored: &AudioSynthesisOperationRecord,
    input: &NewAudioSynthesisOperation,
    companions: &[NewAudioSynthesisCompanion],
) -> Result<(), VoomError> {
    let operation = &stored.operation;
    let exact_operation = operation.operation_key == input.operation_key
        && operation.planned_operation_id == input.planned_operation_id
        && operation.source_file_version_id == input.source_file_version_id
        && operation.source_media_snapshot_id == input.source_media_snapshot_id
        && operation.target_path == input.target_path;
    if exact_operation && stored.has_settings_of(input, companions) {
        return Ok(());
    }
    Err(VoomError::Conflict(format!(
        "audio synthesis operation {} does not match persisted descriptors",
        input.operation_key
    )))
}

async fn require_live_planned_claim(
    tx: &mut StoreTx<'_>,
    claim: &NewAudioSynthesisClaim,
    now: OffsetDateTime,
) -> Result<AudioSynthesisOperationId, VoomError> {
    let operation_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM audio_synthesis_operations \
         WHERE operation_key = ? AND state = 'planned' AND dispatch_generation = ? \
         AND claim_lease_id = ? AND claim_token = ? AND claim_expires_at > ?",
    )
    .bind(&claim.operation_key)
    .bind(i64::from(claim.expected_generation))
    .bind(lease_id_param(claim.lease_id)?)
    .bind(&claim.claim_token)
    .bind(iso8601(now)?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("load claimed audio synthesis", error))?;
    let operation_id = operation_id.ok_or_else(|| {
        VoomError::Conflict(format!(
            "audio synthesis operation {} lost its planned claim",
            claim.operation_key
        ))
    })?;
    u64_from_i64(operation_id, "audio_synthesis_operations.id").map(AudioSynthesisOperationId)
}

async fn load_dispatch_attempt(
    tx: &mut StoreTx<'_>,
    attempt_id: i64,
) -> Result<AudioSynthesisDispatchAttempt, VoomError> {
    let row = sqlx::query("SELECT * FROM audio_synthesis_dispatch_attempts WHERE id = ?")
        .bind(attempt_id)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("load audio synthesis dispatch", error))?;
    Ok(AudioSynthesisDispatchAttempt {
        id: AudioSynthesisDispatchAttemptId(row_u64(
            &row,
            "id",
            "audio_synthesis_dispatch_attempts.id",
            synthesis_row_err,
        )?),
        operation_id: AudioSynthesisOperationId(row_u64(
            &row,
            "operation_id",
            "audio_synthesis_dispatch_attempts.operation_id",
            synthesis_row_err,
        )?),
        generation: row_u32(&row, "generation", synthesis_row_err)?,
        dispatch_lease_id: LeaseId(row_u64(
            &row,
            "dispatch_lease_id",
            "audio_synthesis_dispatch_attempts.dispatch_lease_id",
            synthesis_row_err,
        )?),
        worker_id: WorkerId(row_u64(
            &row,
            "worker_id",
            "audio_synthesis_dispatch_attempts.worker_id",
            synthesis_row_err,
        )?),
        worker_epoch: row_u32(&row, "worker_epoch", synthesis_row_err)?,
        idempotency_key: row.try_get("idempotency_key").map_err(synthesis_row_err)?,
        attempt_directory: row
            .try_get("attempt_directory")
            .map_err(synthesis_row_err)?,
        staging_path: row.try_get("staging_path").map_err(synthesis_row_err)?,
        status: AudioDispatchAttemptStatus::parse(
            "audio_synthesis_dispatch_attempts.status",
            &row.try_get::<String, _>("status")
                .map_err(synthesis_row_err)?,
        )?,
    })
}

fn require_one_update(rows_affected: u64, target: &str) -> Result<(), VoomError> {
    if rows_affected == 1 {
        return Ok(());
    }
    Err(VoomError::Conflict(format!(
        "{target} was stale or already changed"
    )))
}

fn synthesis_row_err(error: sqlx::Error) -> VoomError {
    map_row_err("audio synthesis", error)
}

impl AudioSynthesisOperationState {
    fn parse(value: &str) -> Result<Self, VoomError> {
        match value {
            "planned" => Ok(Self::Planned),
            "staged" => Ok(Self::Staged),
            "committed" => Ok(Self::Committed),
            other => Err(VoomError::database(format!(
                "audio synthesis operation has unknown state `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
#[path = "audio_synthesis_operations_test.rs"]
mod tests;
