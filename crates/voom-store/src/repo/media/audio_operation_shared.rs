//! Claim, dispatch-attempt status, and checked row-decoding helpers shared by the audio
//! extraction and audio synthesis operation repositories.
//!
//! Per-operation SQL stays in each repository. The repositories re-export these types under
//! their historical names so the public `voom_store::repo::media::*` paths are unchanged.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use voom_core::{LeaseId, VoomError};

#[cfg(test)]
use super::common::map_row_err;
use super::common::{i64_from_u64, u32_from_i64, u64_from_i64};

/// Maps a `sqlx` row-decode error for one table into a `VoomError`.
pub(super) type RowErr = fn(sqlx::Error) -> VoomError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAudioOperationClaim {
    pub operation_key: String,
    pub expected_generation: u32,
    pub lease_id: LeaseId,
    pub claim_token: String,
    pub expires_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDispatchAttemptStatus {
    Active,
    Terminal,
    Quarantined,
    Quiesced,
}

impl AudioDispatchAttemptStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Terminal => "terminal",
            Self::Quarantined => "quarantined",
            Self::Quiesced => "quiesced",
        }
    }

    /// `label` is the `table.column` the value was read from, named in the error.
    pub(super) fn parse(label: &str, value: &str) -> Result<Self, VoomError> {
        match value {
            "active" => Ok(Self::Active),
            "terminal" => Ok(Self::Terminal),
            "quarantined" => Ok(Self::Quarantined),
            "quiesced" => Ok(Self::Quiesced),
            other => Err(VoomError::database(format!(
                "{label} {other:?} not in vocab"
            ))),
        }
    }
}

/// Reads a persisted non-negative integer column; `label` names it in conversion errors.
pub(super) fn row_u64(
    row: &SqliteRow,
    column: &str,
    label: &str,
    err: RowErr,
) -> Result<u64, VoomError> {
    u64_from_i64(row.try_get(column).map_err(err)?, label)
}

pub(super) fn row_u32(row: &SqliteRow, column: &str, err: RowErr) -> Result<u32, VoomError> {
    u32_from_i64(row.try_get(column).map_err(err)?)
}

pub(super) fn optional_row_u64(
    row: &SqliteRow,
    column: &str,
    label: &str,
    err: RowErr,
) -> Result<Option<u64>, VoomError> {
    row.try_get::<Option<i64>, _>(column)
        .map_err(err)?
        .map(|value| u64_from_i64(value, label))
        .transpose()
}

pub(super) fn lease_id_param(lease_id: LeaseId) -> Result<i64, VoomError> {
    i64_from_u64(lease_id.0, "audio operation claim lease id")
}

#[cfg(test)]
#[path = "audio_operation_shared_test.rs"]
mod tests;
