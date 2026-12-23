//! Remote execution route idempotency records.

use crate::StorePool;
use crate::StoreTx;
use serde_json::Value as JsonValue;
use sqlx::{Row, SqlitePool};
use time::OffsetDateTime;
use voom_core::{NodeId, VoomError, WorkerId};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, serialize_json};

#[derive(Debug, Clone)]
pub struct RemoteIdempotencyInput {
    pub node_id: NodeId,
    pub route_key: String,
    pub worker_id: Option<WorkerId>,
    pub idempotency_key: String,
    pub request_hash: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IdempotencyOutcome {
    Reserved,
    Replay(RemoteMutationReplay),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteMutationReplay {
    Ok { data: JsonValue },
    Error { code: String, message: String },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RemoteMutationReplayWire {
    Ok(RemoteMutationSuccessWire),
    Error(RemoteMutationErrorWire),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteMutationSuccessWire {
    data: JsonValue,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteMutationErrorWire {
    code: String,
    message: String,
}

impl serde::Serialize for RemoteMutationReplay {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = RemoteMutationReplayWire::from(self.clone());
        serde::Serialize::serialize(&wire, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for RemoteMutationReplay {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = <RemoteMutationReplayWire as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self::from(wire))
    }
}

impl From<RemoteMutationReplay> for RemoteMutationReplayWire {
    fn from(replay: RemoteMutationReplay) -> Self {
        match replay {
            RemoteMutationReplay::Ok { data } => Self::Ok(RemoteMutationSuccessWire { data }),
            RemoteMutationReplay::Error { code, message } => {
                Self::Error(RemoteMutationErrorWire { code, message })
            }
        }
    }
}

impl From<RemoteMutationReplayWire> for RemoteMutationReplay {
    fn from(wire: RemoteMutationReplayWire) -> Self {
        match wire {
            RemoteMutationReplayWire::Ok(RemoteMutationSuccessWire { data }) => Self::Ok { data },
            RemoteMutationReplayWire::Error(RemoteMutationErrorWire { code, message }) => {
                Self::Error { code, message }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SqliteRemoteIdempotencyRepo {
    #[expect(
        dead_code,
        reason = "Repository impls keep the pool even when this trait only exposes in-tx primitives"
    )]
    pool: SqlitePool,
}

impl SqliteRemoteIdempotencyRepo {
    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }
}

impl Repository for SqliteRemoteIdempotencyRepo {}

impl SqliteRemoteIdempotencyRepo {
    pub async fn reserve_or_replay_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: RemoteIdempotencyInput,
    ) -> Result<IdempotencyOutcome, VoomError> {
        let worker_scope_id = worker_scope_id(input.worker_id)?;
        let worker_id = input
            .worker_id
            .map(|id| i64_from_u64(id.0, concat!(module_path!(), ": ", stringify!(id.0))))
            .transpose()?;
        let created_at = iso8601(input.created_at)?;
        let inserted = sqlx::query(
            "INSERT INTO remote_idempotency_keys \
             (node_id, route_key, worker_scope_id, worker_id, idempotency_key, request_hash, \
              status, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'in_progress', ?) \
             ON CONFLICT(node_id, route_key, worker_scope_id, idempotency_key) DO NOTHING",
        )
        .bind(i64_from_u64(
            input.node_id.0,
            concat!(module_path!(), ": ", stringify!(input.node_id.0)),
        )?)
        .bind(&input.route_key)
        .bind(worker_scope_id)
        .bind(worker_id)
        .bind(&input.idempotency_key)
        .bind(&input.request_hash)
        .bind(&created_at)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("remote idempotency insert", e))?;

        if inserted.rows_affected() == 1 {
            return Ok(IdempotencyOutcome::Reserved);
        }

        self.lookup_replay_in_tx(tx, &input)
            .await?
            .map(IdempotencyOutcome::Replay)
            .ok_or_else(|| {
                VoomError::database(
                    "remote idempotency insert conflict had no existing row".to_owned(),
                )
            })
    }

    /// Inspect an existing exact replay without creating a reservation. This
    /// permits a held media completion to wait for owner commits outside a tx.
    pub async fn lookup_replay_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteIdempotencyInput,
    ) -> Result<Option<RemoteMutationReplay>, VoomError> {
        let existing = sqlx::query(
            "SELECT request_hash, response_json, status FROM remote_idempotency_keys \
             WHERE node_id = ? AND route_key = ? AND worker_scope_id = ? AND idempotency_key = ?",
        )
        .bind(i64_from_u64(
            input.node_id.0,
            concat!(module_path!(), ": ", stringify!(input.node_id.0)),
        )?)
        .bind(&input.route_key)
        .bind(worker_scope_id(input.worker_id)?)
        .bind(&input.idempotency_key)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("remote idempotency get", e))?;

        let Some(row) = existing else {
            return Ok(None);
        };

        let request_hash: String = row
            .try_get("request_hash")
            .map_err(|e| map_row_err("remote_idempotency_keys", e))?;
        let status: String = row
            .try_get("status")
            .map_err(|e| map_row_err("remote_idempotency_keys", e))?;
        let response: Option<RemoteMutationReplay> = match status.as_str() {
            "completed" => {
                let response_json: String = row
                    .try_get("response_json")
                    .map_err(|e| map_row_err("remote_idempotency_keys", e))?;
                let response = serde_json::from_str(&response_json).map_err(|e| {
                    VoomError::database_context("remote idempotency response_json", e)
                })?;
                Some(response)
            }
            "in_progress" => {
                let response: Option<String> = row
                    .try_get("response_json")
                    .map_err(|error| map_row_err("remote_idempotency_keys", error))?;
                if response.is_some() {
                    return Err(VoomError::database(
                        "in-progress remote replay has a terminal response".to_owned(),
                    ));
                }
                None
            }
            other => {
                return Err(VoomError::database(format!(
                    "remote_idempotency_keys.status {other:?} not in vocab"
                )));
            }
        };
        if request_hash != input.request_hash {
            return Err(VoomError::Conflict(
                "idempotency key reused with different request body".to_owned(),
            ));
        }
        match response {
            Some(response) => Ok(Some(response)),
            None => Err(VoomError::Conflict(
                "idempotency key is already in progress".to_owned(),
            )),
        }
    }

    pub async fn complete_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node_id: NodeId,
        route_key: &str,
        worker_id: Option<WorkerId>,
        idempotency_key: &str,
        response: RemoteMutationReplay,
    ) -> Result<(), VoomError> {
        let response_json = serialize_json(&response, "remote idempotency response_json")?;
        let res = sqlx::query(
            "UPDATE remote_idempotency_keys \
             SET status = 'completed', response_json = ? \
             WHERE node_id = ? AND route_key = ? AND worker_scope_id = ? \
               AND idempotency_key = ? AND status = 'in_progress'",
        )
        .bind(&response_json)
        .bind(i64_from_u64(
            node_id.0,
            concat!(module_path!(), ": ", stringify!(node_id.0)),
        )?)
        .bind(route_key)
        .bind(worker_scope_id(worker_id)?)
        .bind(idempotency_key)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("remote idempotency complete", e))?;

        if res.rows_affected() == 1 {
            Ok(())
        } else {
            Err(VoomError::Conflict(format!(
                "remote idempotency key {idempotency_key:?} is not reserved"
            )))
        }
    }

    /// Replace a completed replay's stored response with `response`.
    ///
    /// Used when an `Ok { data }` replay can no longer be decoded by the
    /// running binary (e.g. the outcome struct changed): the original
    /// mutation already executed, so it must not re-run, but the un-decodable
    /// result must stop re-failing on every future replay. Repointing the row
    /// to a terminal `Error` makes subsequent replays return a deterministic
    /// error. Matches on `status = 'completed'` so it never resurrects an
    /// in-progress reservation.
    pub async fn repoint_completed_replay_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node_id: NodeId,
        route_key: &str,
        worker_id: Option<WorkerId>,
        idempotency_key: &str,
        response: RemoteMutationReplay,
    ) -> Result<(), VoomError> {
        let response_json = serialize_json(&response, "remote idempotency response_json")?;
        let res = sqlx::query(
            "UPDATE remote_idempotency_keys \
             SET response_json = ? \
             WHERE node_id = ? AND route_key = ? AND worker_scope_id = ? \
               AND idempotency_key = ? AND status = 'completed'",
        )
        .bind(&response_json)
        .bind(i64_from_u64(
            node_id.0,
            concat!(module_path!(), ": ", stringify!(node_id.0)),
        )?)
        .bind(route_key)
        .bind(worker_scope_id(worker_id)?)
        .bind(idempotency_key)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("remote idempotency repoint", e))?;

        if res.rows_affected() == 1 {
            Ok(())
        } else {
            Err(VoomError::Conflict(format!(
                "remote idempotency key {idempotency_key:?} is not completed"
            )))
        }
    }
}

fn worker_scope_id(worker_id: Option<WorkerId>) -> Result<i64, VoomError> {
    worker_id.map_or(Ok(0), |id| {
        i64_from_u64(id.0, concat!(module_path!(), ": ", stringify!(id.0)))
    })
}

#[cfg(test)]
#[path = "remote_idempotency_test.rs"]
mod tests;
