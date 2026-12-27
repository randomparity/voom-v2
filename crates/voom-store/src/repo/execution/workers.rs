//! `SqliteWorkerRepo` — owns workers + `worker_capabilities` + `worker_grants`.

use crate::StorePool;
use crate::StoreTx;
use std::collections::BTreeSet;

use serde_json::Value as JsonValue;
use sqlx::{QueryBuilder, Row, SqlitePool, error::ErrorKind};
use time::OffsetDateTime;
use voom_core::quality_target::QualityMetric;
use voom_core::{
    NodeId, NodeIncarnationId, NodeIncarnationStatus, NormalizedTicketOperation, OperationKind,
    TicketOperation, VoomError, WORKFLOW_OPERATION_NAMESPACE, WorkerId, WorkerReadiness,
};
pub use voom_core::{WorkerKind, WorkerStatus};

use super::Repository;
use super::common::{
    i64_from_u64, iso8601, map_row_err, parse_iso8601, serialize_json, u32_from_i64, u64_from_i64,
};
use super::nodes::{NodeKind, NodeStatus};
use crate::tx::{begin_read_only, begin_read_then_write, begin_write_first};

#[derive(Debug, Clone)]
pub struct NewWorker {
    pub name: String,
    pub kind: WorkerKind,
    pub registered_at: OffsetDateTime,
    pub node_id: Option<NodeId>,
}

#[derive(Debug, Clone)]
pub struct Worker {
    pub id: WorkerId,
    pub node_id: Option<NodeId>,
    pub node_incarnation_id: Option<NodeIncarnationId>,
    pub name: String,
    pub kind: WorkerKind,
    pub status: WorkerStatus,
    pub registered_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    pub retired_at: Option<OffsetDateTime>,
    pub epoch: u64,
}

const fn worker_accepts_new_work(kind: WorkerKind, status: WorkerStatus) -> bool {
    match (kind, status) {
        (WorkerKind::Remote, WorkerStatus::Active)
        | (
            WorkerKind::Local | WorkerKind::Synthetic,
            WorkerStatus::Registered | WorkerStatus::Active,
        ) => true,
        (
            WorkerKind::Remote,
            WorkerStatus::Registered | WorkerStatus::Stale | WorkerStatus::Retired,
        )
        | (
            WorkerKind::Local | WorkerKind::Synthetic,
            WorkerStatus::Stale | WorkerStatus::Retired,
        ) => false,
    }
}

impl Worker {
    /// Whether this durable row represents a process that may receive new work.
    #[must_use]
    pub const fn accepts_new_work(&self) -> bool {
        worker_accepts_new_work(self.kind, self.status)
    }
}

#[derive(Debug, Clone)]
pub struct WorkerNodeContext {
    pub id: NodeId,
    pub name: String,
    pub kind: NodeKind,
    pub status: NodeStatus,
    pub last_seen_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct WorkerInspection {
    pub worker: Worker,
    pub node: Option<WorkerNodeContext>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerOperationEligibility {
    pub worker_status: Option<WorkerStatus>,
    pub worker_kind: Option<WorkerKind>,
    pub has_capability: bool,
    pub has_grant: bool,
    pub is_denied: bool,
    pub artifact_access: Vec<String>,
}

impl WorkerOperationEligibility {
    /// Return whether the worker may execute the operation now.
    #[must_use]
    pub const fn is_eligible(&self) -> bool {
        let (Some(kind), Some(status)) = (self.worker_kind, self.worker_status) else {
            return false;
        };
        let is_ready = worker_accepts_new_work(kind, status);
        is_ready && self.has_capability && self.has_grant && !self.is_denied
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerOperationCandidate {
    pub worker_id: WorkerId,
    pub active_leases: u32,
    pub max_parallel: u32,
    pub hardware: Vec<String>,
    pub capability_extra: Vec<JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerOperationCapability {
    pub worker_id: WorkerId,
    pub hardware: Vec<String>,
    pub extra: JsonValue,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeWorkerCapability {
    pub worker_id: WorkerId,
    pub worker_epoch: u64,
    pub operation: TicketOperation,
    pub extra: JsonValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerOperationCapacity {
    pub active_leases: u32,
    pub max_parallel: u32,
}

impl WorkerOperationCapacity {
    /// Return whether another lease may be acquired for this worker operation.
    #[must_use]
    pub const fn has_capacity(self) -> bool {
        self.active_leases < self.max_parallel
    }
}

#[derive(Debug, Clone)]
pub struct NewCapability {
    pub worker_id: WorkerId,
    pub operation: TicketOperation,
    pub codecs: Vec<String>,
    pub hardware: Vec<String>,
    pub artifact_access: Vec<String>,
    pub extra: JsonValue,
}

#[derive(Debug, Clone)]
pub struct Capability {
    pub id: u64,
    pub worker_id: WorkerId,
    pub operation: TicketOperation,
}

#[derive(Debug, Clone)]
pub struct NewGrant {
    pub worker_id: WorkerId,
    pub can_execute: Vec<TicketOperation>,
    pub can_access_read: Vec<String>,
    pub can_access_write: Vec<String>,
    pub denies: Vec<TicketOperation>,
    pub max_parallel: JsonValue,
}

#[derive(Debug, Clone)]
pub struct Grant {
    pub id: u64,
    pub worker_id: WorkerId,
}

#[derive(Debug, Clone)]
pub struct SqliteWorkerRepo {
    pool: SqlitePool,
}

impl SqliteWorkerRepo {
    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }

    /// Return runtime metadata for ready workers declaring one of the operations.
    ///
    /// Remote workers are ready only in durable `active` status. Local and
    /// synthetic workers retain their existing `registered` or `active` contract.
    /// Results are ordered by worker id and then capability id.
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the rows, stored operation, or JSON
    /// metadata cannot be read or decoded.
    pub async fn runtime_capabilities_for_operations(
        &self,
        operations: &[TicketOperation],
    ) -> Result<Vec<RuntimeWorkerCapability>, VoomError> {
        if operations.is_empty() {
            return Ok(Vec::new());
        }

        let mut query = QueryBuilder::new(
            "SELECT w.id AS worker_id, w.epoch AS worker_epoch, w.node_id, \
             w.node_incarnation_id, ni.node_id AS incarnation_node_id, \
             w.kind AS worker_kind, w.status AS worker_status, wc.operation, wc.extra \
             FROM workers w \
             JOIN worker_capabilities wc ON wc.worker_id = w.id \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE wc.operation IN (",
        );
        let mut separated = query.separated(", ");
        for operation in operations {
            separated.push_bind(operation.as_str());
        }
        separated.push_unseparated(") ORDER BY w.id ASC, wc.id ASC");
        let rows =
            query.build().fetch_all(&self.pool).await.map_err(|error| {
                VoomError::database_context("runtime worker capabilities", error)
            })?;

        let mut capabilities = Vec::with_capacity(rows.len());
        for row in rows {
            let worker_id: i64 = row
                .try_get("worker_id")
                .map_err(|error| map_row_err("runtime worker capability worker id", error))?;
            let worker_epoch: i64 = row
                .try_get("worker_epoch")
                .map_err(|error| map_row_err("runtime worker capability worker epoch", error))?;
            let operation: String = row
                .try_get("operation")
                .map_err(|error| map_row_err("runtime worker capability operation", error))?;
            let extra: String = row
                .try_get("extra")
                .map_err(|error| map_row_err("runtime worker capability extra", error))?;
            let node_id: Option<i64> = row
                .try_get("node_id")
                .map_err(|error| map_row_err("runtime worker capability node id", error))?;
            let incarnation_id: Option<String> = row
                .try_get("node_incarnation_id")
                .map_err(|error| map_row_err("runtime worker capability incarnation id", error))?;
            let incarnation_node_id: Option<i64> =
                row.try_get("incarnation_node_id").map_err(|error| {
                    map_row_err("runtime worker capability incarnation owner", error)
                })?;
            let worker_kind: String = row
                .try_get("worker_kind")
                .map_err(|error| map_row_err("runtime worker capability worker kind", error))?;
            let worker_status: String = row
                .try_get("worker_status")
                .map_err(|error| map_row_err("runtime worker capability worker status", error))?;
            let worker_kind =
                WorkerKind::parse_database("runtime worker capability worker kind", &worker_kind)?;
            let worker_status = WorkerStatus::parse_database(
                "runtime worker capability worker status",
                &worker_status,
            )?;
            worker_incarnation_projection(node_id, incarnation_id, incarnation_node_id)?;
            let worker_id = u64::try_from(worker_id).map_err(|_| {
                VoomError::database(format!(
                    "runtime worker capability worker id was negative: {worker_id}"
                ))
            })?;
            let worker_epoch = u64::try_from(worker_epoch).map_err(|_| {
                VoomError::database(format!(
                    "runtime worker capability worker epoch was negative: {worker_epoch}"
                ))
            })?;
            let operation =
                TicketOperation::from_stored(operation, "runtime worker capability operation")?;
            let extra = serde_json::from_str(&extra).map_err(|error| {
                VoomError::database_context("parse runtime worker capability extra", error)
            })?;
            if !worker_accepts_new_work(worker_kind, worker_status) {
                continue;
            }
            capabilities.push(RuntimeWorkerCapability {
                worker_id: WorkerId(worker_id),
                worker_epoch,
                operation,
                extra,
            });
        }
        Ok(capabilities)
    }
}

impl Repository for SqliteWorkerRepo {}

impl SqliteWorkerRepo {
    /// Register a worker in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the row cannot be inserted, and
    /// [`VoomError::Internal`] if the registration timestamp cannot be encoded.
    pub async fn register_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: NewWorker,
    ) -> Result<Worker, VoomError> {
        let ts = iso8601(input.registered_at)?;
        let res = sqlx::query(
            "INSERT INTO workers (name, kind, status, registered_at, last_seen_at, node_id) \
             VALUES (?, ?, 'registered', ?, ?, ?)",
        )
        .bind(&input.name)
        .bind(input.kind.as_str())
        .bind(&ts)
        .bind(&ts)
        .bind(
            input
                .node_id
                .map(|id| i64_from_u64(id.0, concat!(module_path!(), ": ", stringify!(id.0))))
                .transpose()?,
        )
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("workers insert", e))?;
        Ok(Worker {
            id: WorkerId(u64_from_i64(
                res.last_insert_rowid(),
                concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
            )?),
            node_id: input.node_id,
            node_incarnation_id: None,
            name: input.name,
            kind: input.kind,
            status: WorkerStatus::Registered,
            registered_at: input.registered_at,
            last_seen_at: input.registered_at,
            retired_at: None,
            epoch: 0,
        })
    }

    /// Register a built-in worker without changing an existing identity.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the worker cannot be inserted or read,
    /// and [`VoomError::Internal`] if the timestamp cannot be encoded.
    pub async fn register_builtin_if_missing_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: NewWorker,
    ) -> Result<Worker, VoomError> {
        let registered_at = iso8601(input.registered_at)?;
        sqlx::query(
            "INSERT OR IGNORE INTO workers \
             (name, kind, status, registered_at, last_seen_at, node_id) \
             VALUES (?, ?, 'registered', ?, ?, ?)",
        )
        .bind(&input.name)
        .bind(input.kind.as_str())
        .bind(&registered_at)
        .bind(&registered_at)
        .bind(
            input
                .node_id
                .map(|id| i64_from_u64(id.0, concat!(module_path!(), ": ", stringify!(id.0))))
                .transpose()?,
        )
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("workers insert built-in", error))?;
        get_by_name_in_tx(tx, &input.name).await?.ok_or_else(|| {
            VoomError::Internal(format!(
                "built-in worker {} missing after insert",
                input.name
            ))
        })
    }

    /// Register and commit a worker.
    ///
    /// # Errors
    ///
    /// Returns the errors documented by [`Self::register_in_tx`], or
    /// [`VoomError::Database`] if the transaction cannot begin or commit.
    pub async fn register(&self, input: NewWorker) -> Result<Worker, VoomError> {
        let mut tx = begin_write_first(&StorePool::wrap(&self.pool), "workers: register").await?;
        let out = self.register_in_tx(&mut tx, input).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// Bind an existing node-owned worker to one active incarnation.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::NotFound`] for absent rows, [`VoomError::Conflict`]
    /// for caller-supplied ownership/lifecycle mismatches, and
    /// [`VoomError::Database`] for corrupt persisted ownership.
    pub async fn bind_incarnation_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        node_id: NodeId,
        incarnation_id: NodeIncarnationId,
    ) -> Result<Worker, VoomError> {
        let worker = get_in_tx(tx, worker_id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("worker {worker_id}")))?;
        if worker.node_id != Some(node_id) {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} is not owned by node {node_id}"
            )));
        }
        if worker.node_incarnation_id.is_some() {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} is already bound to an incarnation"
            )));
        }
        let row =
            sqlx::query("SELECT node_id, status FROM node_incarnations WHERE incarnation_id = ?")
                .bind(incarnation_id.to_string())
                .fetch_optional(tx.raw_conn())
                .await
                .map_err(|error| VoomError::database_context("worker incarnation lookup", error))?
                .ok_or_else(|| VoomError::NotFound(format!("node incarnation {incarnation_id}")))?;
        let owner: i64 = row
            .try_get("node_id")
            .map_err(|error| map_row_err("worker incarnation owner", error))?;
        let owner = NodeId(u64_from_i64(owner, "worker incarnation owner")?);
        let status: String = row
            .try_get("status")
            .map_err(|error| map_row_err("worker incarnation status", error))?;
        let status = NodeIncarnationStatus::parse_database("worker incarnation status", &status)?;
        if owner != node_id {
            return Err(VoomError::Conflict(format!(
                "node incarnation {incarnation_id} is not owned by node {node_id}"
            )));
        }
        if status != NodeIncarnationStatus::Active {
            return Err(VoomError::Conflict(format!(
                "node incarnation {incarnation_id} is {}",
                status.as_str()
            )));
        }
        let result = sqlx::query(
            "UPDATE workers SET node_incarnation_id = ? \
             WHERE id = ? AND node_id = ? AND node_incarnation_id IS NULL",
        )
        .bind(incarnation_id.to_string())
        .bind(i64_from_u64(worker_id.0, "workers.id")?)
        .bind(i64_from_u64(node_id.0, "workers.node_id")?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("worker incarnation bind", error))?;
        if result.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} changed during incarnation bind"
            )));
        }
        get_in_tx(tx, worker_id).await?.ok_or_else(|| {
            VoomError::Internal(format!("worker {worker_id} missing after incarnation bind"))
        })
    }

    /// Persist one authenticated remote worker's child-readiness transition.
    ///
    /// The caller owns node-token authentication and opens the write
    /// transaction before calling this method. This method rechecks the worker's
    /// node/incarnation fence and remote kind before changing lifecycle state.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Conflict`] for an ownership, incarnation, kind, or
    /// terminal-worker mismatch, and [`VoomError::Database`] for persistence or
    /// stored-data failures.
    pub async fn set_remote_readiness_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        node_id: NodeId,
        incarnation_id: NodeIncarnationId,
        readiness: WorkerReadiness,
    ) -> Result<Worker, VoomError> {
        let worker = self
            .incarnation_owned_worker_in_tx(tx, worker_id, node_id, incarnation_id)
            .await?;
        if worker.kind != WorkerKind::Remote {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} is not a remote worker"
            )));
        }
        match worker.status {
            WorkerStatus::Registered | WorkerStatus::Active => {}
            WorkerStatus::Stale | WorkerStatus::Retired => {
                return Err(VoomError::Conflict(format!(
                    "worker {worker_id} is {:?} and cannot change readiness",
                    worker.status
                )));
            }
        }
        let status = match readiness {
            WorkerReadiness::Ready => WorkerStatus::Active,
            WorkerReadiness::NotReady => WorkerStatus::Registered,
        };
        let result = sqlx::query(
            "UPDATE workers SET status = ?1 \
             WHERE id = ?2 AND node_id = ?3 AND node_incarnation_id = ?4 \
             AND status IN ('registered', 'active')",
        )
        .bind(status.as_str())
        .bind(i64_from_u64(worker_id.0, "workers.id")?)
        .bind(i64_from_u64(node_id.0, "workers.node_id")?)
        .bind(incarnation_id.to_string())
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("worker readiness transition", error))?;
        if result.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} changed during readiness transition"
            )));
        }
        get_in_tx(tx, worker_id).await?.ok_or_else(|| {
            VoomError::Internal(format!(
                "worker {worker_id} missing after readiness transition"
            ))
        })
    }

    /// Record which quality metrics a worker has proven for its transcodes, replacing what an
    /// earlier start of it proved.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the update fails, and [`VoomError::Internal`] if the
    /// metrics cannot be serialized.
    pub async fn set_quality_metrics_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        metrics: &[QualityMetric],
    ) -> Result<(), VoomError> {
        sqlx::query(
            "UPDATE worker_capabilities \
             SET extra = json_set(extra, '$.quality_metrics', json(?)) \
             WHERE worker_id = ? AND operation = ?",
        )
        .bind(serialize_json(&metrics, "quality_metrics")?)
        .bind(i64_from_u64(worker_id.0, "worker_capabilities.worker_id")?)
        .bind(OperationKind::TranscodeVideo.as_str())
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("worker quality metrics", error))?;
        Ok(())
    }

    /// Retire every live worker of one incarnation, ordered by worker ID.
    ///
    /// # Errors
    ///
    /// Returns the errors documented by [`Self::retire_in_tx`], including
    /// corruption detected while decoding incarnation ownership.
    pub async fn retire_live_for_incarnation_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        incarnation_id: NodeIncarnationId,
        now: OffsetDateTime,
    ) -> Result<Vec<Worker>, VoomError> {
        let rows = sqlx::query(
            "SELECT id FROM workers \
             WHERE node_incarnation_id = ? AND status != 'retired' ORDER BY id ASC",
        )
        .bind(incarnation_id.to_string())
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("worker incarnation live list", error))?;
        let mut retired = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row
                .try_get("id")
                .map_err(|error| map_row_err("worker incarnation worker id", error))?;
            let id = WorkerId(u64_from_i64(id, "worker incarnation worker id")?);
            let worker = get_in_tx(tx, id).await?.ok_or_else(|| {
                VoomError::database(format!(
                    "worker {id} vanished from incarnation {incarnation_id}"
                ))
            })?;
            retired.push(self.retire_in_tx(tx, id, worker.epoch, now).await?);
        }
        Ok(retired)
    }

    /// Delete retired workers for an incarnation when no audit/reference row retains them.
    ///
    /// Scheduler decisions are explicit retention holds even though their foreign keys use
    /// `SET NULL`. Other references are retained by `SQLite` `RESTRICT`; capability and grant
    /// ownership rows cascade with an eligible worker.
    ///
    /// # Errors
    ///
    /// Returns database errors for query failures and corrupt worker identifiers/counts.
    pub async fn prune_retired_for_incarnation_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        incarnation_id: NodeIncarnationId,
    ) -> Result<u32, VoomError> {
        let rows = sqlx::query(
            "SELECT id FROM workers \
             WHERE node_incarnation_id = ? AND status = 'retired' ORDER BY id ASC",
        )
        .bind(incarnation_id.to_string())
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("worker activation-history prune list", error)
        })?;
        let mut deleted = 0_u32;
        for row in rows {
            let raw_id: i64 = row
                .try_get("id")
                .map_err(|error| map_row_err("worker activation-history prune id", error))?;
            let id = WorkerId(u64_from_i64(raw_id, "worker activation-history prune id")?);
            let worker = get_in_tx(tx, id).await?.ok_or_else(|| {
                VoomError::database(format!(
                    "worker activation-history prune candidate {id} vanished"
                ))
            })?;
            if worker.status != WorkerStatus::Retired
                || worker.node_incarnation_id != Some(incarnation_id)
            {
                return Err(VoomError::database(format!(
                    "worker activation-history prune candidate {id} changed classification"
                )));
            }
            let scheduler_hold: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM scheduler_decisions \
                 WHERE request_worker_id = ? OR selected_worker_id = ?",
            )
            .bind(raw_id)
            .bind(raw_id)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|error| {
                VoomError::database_context("worker activation-history prune scheduler hold", error)
            })?;
            if scheduler_hold != 0 {
                continue;
            }
            match sqlx::query("DELETE FROM workers WHERE id = ? AND status = 'retired'")
                .bind(raw_id)
                .execute(tx.raw_conn())
                .await
            {
                Ok(result) => {
                    let affected = u32::try_from(result.rows_affected()).map_err(|_| {
                        VoomError::database(format!(
                            "worker activation-history prune count overflow for {id}"
                        ))
                    })?;
                    deleted = deleted.checked_add(affected).ok_or_else(|| {
                        VoomError::database("worker activation-history prune count overflow")
                    })?;
                }
                Err(error)
                    if error.as_database_error().is_some_and(|database| {
                        database.kind() == ErrorKind::ForeignKeyViolation
                            || database.message() == "FOREIGN KEY constraint failed"
                    }) => {}
                Err(error) => {
                    return Err(VoomError::database_context(
                        "worker activation-history prune delete",
                        error,
                    ));
                }
            }
        }
        Ok(deleted)
    }

    /// Record a worker capability in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the row cannot be inserted, and
    /// [`VoomError::Internal`] if capability fields cannot be serialized.
    pub async fn record_capability_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: NewCapability,
    ) -> Result<Capability, VoomError> {
        let codecs = serialize_json(&input.codecs, "codecs")?;
        let hw = serialize_json(&input.hardware, "hardware")?;
        let access = serialize_json(&input.artifact_access, "artifact_access")?;
        let extra = serialize_json(&input.extra, "extra")?;
        let res = sqlx::query(
            "INSERT INTO worker_capabilities \
             (worker_id, operation, codecs, hardware, artifact_access, extra) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            input.worker_id.0,
            concat!(module_path!(), ": ", stringify!(input.worker_id.0)),
        )?)
        .bind(input.operation.as_str())
        .bind(codecs)
        .bind(hw)
        .bind(access)
        .bind(extra)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker_capabilities insert", e))?;
        Ok(Capability {
            id: u64_from_i64(
                res.last_insert_rowid(),
                concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
            )?,
            worker_id: input.worker_id,
            operation: input.operation,
        })
    }

    /// Record and commit a worker capability.
    ///
    /// # Errors
    ///
    /// Returns the errors documented by [`Self::record_capability_in_tx`], or
    /// [`VoomError::Database`] if the transaction cannot begin or commit.
    pub async fn record_capability(&self, input: NewCapability) -> Result<Capability, VoomError> {
        let mut tx =
            begin_write_first(&StorePool::wrap(&self.pool), "workers: record_capability").await?;
        let out = self.record_capability_in_tx(&mut tx, input).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// Record worker grants in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the row cannot be inserted, and
    /// [`VoomError::Internal`] if grant fields cannot be serialized.
    pub async fn record_grant_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: NewGrant,
    ) -> Result<Grant, VoomError> {
        let ce = serialize_json(&input.can_execute, "can_execute")?;
        let cr = serialize_json(&input.can_access_read, "can_access_read")?;
        let cw = serialize_json(&input.can_access_write, "can_access_write")?;
        let d = serialize_json(&input.denies, "denies")?;
        let mp = serialize_json(&input.max_parallel, "max_parallel")?;
        let res = sqlx::query(
            "INSERT INTO worker_grants \
             (worker_id, can_execute, can_access_read, can_access_write, denies, max_parallel) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            input.worker_id.0,
            concat!(module_path!(), ": ", stringify!(input.worker_id.0)),
        )?)
        .bind(ce)
        .bind(cr)
        .bind(cw)
        .bind(d)
        .bind(mp)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker_grants insert", e))?;
        Ok(Grant {
            id: u64_from_i64(
                res.last_insert_rowid(),
                concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
            )?,
            worker_id: input.worker_id,
        })
    }

    /// Record and commit worker grants.
    ///
    /// # Errors
    ///
    /// Returns the errors documented by [`Self::record_grant_in_tx`], or
    /// [`VoomError::Database`] if the transaction cannot begin or commit.
    pub async fn record_grant(&self, input: NewGrant) -> Result<Grant, VoomError> {
        let mut tx =
            begin_write_first(&StorePool::wrap(&self.pool), "workers: record_grant").await?;
        let out = self.record_grant_in_tx(&mut tx, input).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// Retire a worker when its epoch still matches the caller's observation.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::NotFound`] when the worker does not exist,
    /// [`VoomError::Conflict`] when it is retired or its epoch changes,
    /// [`VoomError::Database`] for storage failures, and [`VoomError::Internal`]
    /// if the updated row cannot be encoded or re-read.
    pub async fn retire_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: WorkerId,
        expected_epoch: u64,
        now: OffsetDateTime,
    ) -> Result<Worker, VoomError> {
        let current = get_in_tx(tx, id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("workers retire: id={id} not found")))?;
        if current.status == WorkerStatus::Retired {
            return Err(VoomError::Conflict(format!(
                "workers retire rejected: id={id} already retired"
            )));
        }
        if current.epoch != expected_epoch {
            return Err(VoomError::Conflict(format!(
                "workers retire rejected: id={id} expected_epoch={expected_epoch} \
                 actual_epoch={}",
                current.epoch
            )));
        }
        let ts = iso8601(now)?;
        sqlx::query("DELETE FROM accelerator_claims WHERE worker_id = ?")
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .execute(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("accelerator_claims release", e))?;
        let res = sqlx::query(
            "UPDATE workers \
             SET status = 'retired', retired_at = ?, last_seen_at = ?, epoch = epoch + 1 \
             WHERE id = ? AND epoch = ? AND status != 'retired'",
        )
        .bind(&ts)
        .bind(&ts)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .bind(i64_from_u64(
            expected_epoch,
            concat!(module_path!(), ": ", stringify!(expected_epoch)),
        )?)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("workers update", e))?;
        if res.rows_affected() == 0 {
            return Err(VoomError::Conflict(format!(
                "workers retire rejected: id={id} expected_epoch={expected_epoch} \
                 changed during update"
            )));
        }
        // Re-read inside the same transaction so the caller sees the updated
        // row. A pool-side `get` would query a different connection and miss
        // the uncommitted write.
        get_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("workers retire: row vanished post-update id={id}"))
        })
    }

    /// Retire and commit a worker at an expected epoch.
    ///
    /// # Errors
    ///
    /// Returns the errors documented by [`Self::retire_in_tx`], or
    /// [`VoomError::Database`] if the transaction cannot begin or commit.
    pub async fn retire(
        &self,
        id: WorkerId,
        expected_epoch: u64,
        now: OffsetDateTime,
    ) -> Result<Worker, VoomError> {
        let mut tx = begin_read_then_write(&StorePool::wrap(&self.pool), "workers: retire").await?;
        let out = self.retire_in_tx(&mut tx, id, expected_epoch, now).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// Look up a worker by id.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails.
    pub async fn get(&self, id: WorkerId) -> Result<Option<Worker>, VoomError> {
        let row = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id \
             FROM workers w \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE w.id = ?",
        )
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("workers get", e))?;
        row.as_ref().map(row_to_worker).transpose()
    }

    /// Look up a worker by id in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] when the row cannot be read or decoded.
    pub async fn get_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: WorkerId,
    ) -> Result<Option<Worker>, VoomError> {
        get_in_tx(tx, id).await
    }

    /// Look up a worker by name in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails.
    pub async fn get_by_name_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        name: &str,
    ) -> Result<Option<Worker>, VoomError> {
        get_by_name_in_tx(tx, name).await
    }

    /// Look up and commit a worker-by-name read.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the transaction, query, or row
    /// decoding fails.
    pub async fn get_by_name(&self, name: &str) -> Result<Option<Worker>, VoomError> {
        let mut tx = begin_read_only(&StorePool::wrap(&self.pool), "workers: get_by_name").await?;
        let out = self.get_by_name_in_tx(&mut tx, name).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// List live workers in an exact legacy-name or incarnation namespace.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails.
    pub async fn list_live_by_name_namespace_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        legacy_name: &str,
        incarnation_prefix: &str,
    ) -> Result<Vec<Worker>, VoomError> {
        let rows = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id \
             FROM workers w \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE (w.name = ? OR substr(w.name, 1, length(?)) = ?) \
               AND w.status IN ('registered', 'active') \
             ORDER BY w.registered_at ASC, w.id ASC",
        )
        .bind(legacy_name)
        .bind(incarnation_prefix)
        .bind(incarnation_prefix)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("workers list live name namespace", e))?;
        rows.iter().map(row_to_worker).collect()
    }

    /// List every worker in an exact legacy-name or incarnation-prefix namespace.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] when the query or row decoding fails.
    pub async fn list_by_name_namespace(
        &self,
        legacy_name: &str,
        incarnation_prefix: &str,
    ) -> Result<Vec<Worker>, VoomError> {
        let rows = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id \
             FROM workers w \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE w.name = ? OR substr(w.name, 1, length(?)) = ? \
             ORDER BY w.registered_at ASC, w.id ASC",
        )
        .bind(legacy_name)
        .bind(incarnation_prefix)
        .bind(incarnation_prefix)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("workers list name namespace", e))?;
        rows.iter().map(row_to_worker).collect()
    }

    /// Read a worker together with its optional node context.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails,
    /// including when a worker references a missing node.
    pub async fn get_inspection(
        &self,
        id: WorkerId,
    ) -> Result<Option<WorkerInspection>, VoomError> {
        let row = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id, \
             n.id AS node_context_id, n.name AS node_context_name, \
             n.kind AS node_context_kind, n.status AS node_context_status, \
             n.last_seen_at AS node_context_last_seen_at \
             FROM workers w LEFT JOIN nodes n ON n.id = w.node_id \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE w.id = ?",
        )
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("workers inspection get", e))?;
        row.as_ref().map(row_to_inspection).transpose()
    }

    /// List workers in one status.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails.
    pub async fn list_by_status(
        &self,
        status: WorkerStatus,
        limit: u32,
    ) -> Result<Vec<Worker>, VoomError> {
        let rows = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id \
             FROM workers w \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE w.status = ? \
             ORDER BY w.registered_at ASC, w.id ASC LIMIT ?",
        )
        .bind(status.as_str())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("workers list", e))?;
        rows.iter().map(row_to_worker).collect()
    }

    /// List every worker owned by one node, in any status.
    ///
    /// Owner-scoped tool readiness classifies these rows against the node's
    /// active incarnation itself, so the query deliberately does not filter by
    /// status or bound incarnation.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails.
    pub async fn list_by_node(&self, node_id: NodeId) -> Result<Vec<Worker>, VoomError> {
        let rows = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id \
             FROM workers w \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE w.node_id = ? \
             ORDER BY w.registered_at ASC, w.id ASC",
        )
        .bind(i64_from_u64(
            node_id.0,
            concat!(module_path!(), ": ", stringify!(node_id)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("workers list by node", e))?;
        rows.iter().map(row_to_worker).collect()
    }

    /// List workers and their optional node context.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the query or row decoding fails,
    /// including when a worker references a missing node.
    pub async fn list_inspections(
        &self,
        status: Option<WorkerStatus>,
        limit: u32,
    ) -> Result<Vec<WorkerInspection>, VoomError> {
        let status = status.map(WorkerStatus::as_str);
        let rows = sqlx::query(
            "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
             w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
             ni.node_id AS incarnation_node_id, \
             n.id AS node_context_id, n.name AS node_context_name, \
             n.kind AS node_context_kind, n.status AS node_context_status, \
             n.last_seen_at AS node_context_last_seen_at \
             FROM workers w LEFT JOIN nodes n ON n.id = w.node_id \
             LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
             WHERE (? IS NULL OR w.status = ?) \
             ORDER BY w.registered_at ASC, w.id ASC LIMIT ?",
        )
        .bind(status)
        .bind(status)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("workers inspection list", e))?;
        rows.iter().map(row_to_inspection).collect()
    }

    /// Evaluate whether a worker may execute an operation in this transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if worker, capability, or grant rows
    /// cannot be queried or decoded.
    pub async fn operation_eligibility_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        operation: &TicketOperation,
    ) -> Result<WorkerOperationEligibility, VoomError> {
        let operations = operation.normalize().matching_tokens();
        let worker = get_in_tx(tx, worker_id).await?;
        let worker_status = worker.as_ref().map(|worker| worker.status);
        let worker_kind = worker.as_ref().map(|worker| worker.kind);
        let capability_rows = sqlx::query(
            "SELECT artifact_access FROM worker_capabilities \
             WHERE worker_id = ? AND operation IN (?, ?) ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            worker_id.0,
            concat!(module_path!(), ": ", stringify!(worker_id.0)),
        )?)
        .bind(operations.first().map(TicketOperation::as_str))
        .bind(operations.get(1).map(TicketOperation::as_str))
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker_capabilities eligibility", e))?;

        let mut artifact_access = Vec::new();
        for row in &capability_rows {
            let access: String = row
                .try_get("artifact_access")
                .map_err(|e| map_row_err("worker_capabilities eligibility", e))?;
            artifact_access.extend(parse_string_array_json(&access, "artifact_access")?);
        }

        let grant_rows = sqlx::query(
            "SELECT can_execute, denies FROM worker_grants WHERE worker_id = ? ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            worker_id.0,
            concat!(module_path!(), ": ", stringify!(worker_id.0)),
        )?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker_grants eligibility", e))?;

        let mut has_grant = false;
        let mut is_denied = false;
        for row in &grant_rows {
            let can_execute: String = row
                .try_get("can_execute")
                .map_err(|e| map_row_err("worker_grants eligibility", e))?;
            let denies: String = row
                .try_get("denies")
                .map_err(|e| map_row_err("worker_grants eligibility", e))?;
            has_grant |= parse_operation_array_json(&can_execute, "can_execute")?
                .iter()
                .any(|item| operations.contains(item));
            is_denied |= parse_operation_array_json(&denies, "denies")?
                .iter()
                .any(|item| operations.contains(item));
        }

        Ok(WorkerOperationEligibility {
            worker_status,
            worker_kind,
            has_capability: !capability_rows.is_empty(),
            has_grant,
            is_denied,
            artifact_access,
        })
    }

    /// Evaluate whether a worker may execute an operation.
    ///
    /// # Errors
    ///
    /// Returns the errors documented by [`Self::operation_eligibility_in_tx`],
    /// or [`VoomError::Database`] if the transaction cannot begin or commit.
    pub async fn operation_eligibility(
        &self,
        worker_id: WorkerId,
        operation: &TicketOperation,
    ) -> Result<WorkerOperationEligibility, VoomError> {
        let mut tx = begin_read_only(
            &StorePool::wrap(&self.pool),
            "workers: operation_eligibility",
        )
        .await?;
        let out = self
            .operation_eligibility_in_tx(&mut tx, worker_id, operation)
            .await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// Return this worker's candidate operations from capabilities and grants.
    ///
    /// Denials override either source. The decoded result is sorted and unique.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if durable rows cannot be queried and
    /// [`VoomError::Database`] when an operation is outside the stored vocabulary.
    pub async fn candidate_operations_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
    ) -> Result<Vec<TicketOperation>, VoomError> {
        let worker_id = i64_from_u64(worker_id.0, "worker candidate operations.worker_id")?;
        let capabilities = sqlx::query_scalar::<_, String>(
            "SELECT operation FROM worker_capabilities WHERE worker_id = ? ORDER BY id",
        )
        .bind(worker_id)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker candidate operations", e))?;
        let mut operations = BTreeSet::new();
        for raw in capabilities {
            let operation =
                TicketOperation::from_stored(raw, "worker candidate operations.operation")?;
            operations.extend(operation.normalize().matching_tokens().into_iter().take(1));
        }
        let grants = sqlx::query(
            "SELECT can_execute, denies FROM worker_grants WHERE worker_id = ? ORDER BY id",
        )
        .bind(worker_id)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker candidate grants", e))?;
        let mut denied = BTreeSet::new();
        for row in grants {
            let raw: String = row
                .try_get("can_execute")
                .map_err(|e| map_row_err("candidate grants", e))?;
            let can_execute = parse_operation_array_json(&raw, "can_execute")?;
            let raw: String = row
                .try_get("denies")
                .map_err(|e| map_row_err("candidate denies", e))?;
            let denies = parse_operation_array_json(&raw, "denies")?;
            for operation in can_execute {
                operations.extend(operation.normalize().matching_tokens().into_iter().take(1));
            }
            for operation in denies {
                denied.extend(operation.normalize().matching_tokens().into_iter().take(1));
            }
        }
        Ok(operations.difference(&denied).cloned().collect())
    }

    /// Return a worker only if its kind-specific lifecycle state permits new work.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::NotFound`] for a missing worker, [`VoomError::Conflict`]
    /// for a not-ready, stale, or retired worker, and [`VoomError::Database`] if it
    /// cannot be read.
    pub async fn require_live_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
    ) -> Result<Worker, VoomError> {
        let worker = get_in_tx(tx, worker_id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("worker {worker_id}")))?;
        if worker.accepts_new_work() {
            return Ok(worker);
        }
        Err(VoomError::Conflict(format!(
            "worker {worker_id} is {:?} {:?}, not ready for new work",
            worker.kind, worker.status
        )))
    }

    /// Read the effective held-lease count and grant limit for one worker
    /// operation in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if operation, capability, grant, or lease
    /// state cannot be queried or decoded, and [`VoomError::Config`] when an
    /// accelerator capability omits its required hardware token.
    pub async fn operation_capacity_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        operation: &TicketOperation,
    ) -> Result<WorkerOperationCapacity, VoomError> {
        let normalized = operation.normalize();
        let operation = normalized.matching_token();
        if operation == TicketOperation::from(OperationKind::TranscodeVideo)
            && let Some(capacity) = accelerator_operation_capacity(tx, worker_id).await?
        {
            return Ok(capacity);
        }
        // A known operation's leases are held under either encoding, so both are
        // counted. For anything else the token is already exactly what a ticket
        // carries, and re-prefixing it would build a kind nothing can hold.
        let workflow_operation = match normalized {
            NormalizedTicketOperation::Known { .. } => {
                format!("{WORKFLOW_OPERATION_NAMESPACE}{}", operation.as_str())
            }
            NormalizedTicketOperation::CustomLocal(_)
            | NormalizedTicketOperation::UnknownNamespaced(_) => operation.as_str().to_owned(),
        };
        let active_leases = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) \
             FROM leases \
             JOIN tickets ON tickets.id = leases.ticket_id \
             WHERE leases.state = 'held' AND leases.worker_id = ? \
               AND (tickets.kind = ? OR tickets.kind = ?)",
        )
        .bind(i64_from_u64(
            worker_id.0,
            concat!(module_path!(), ": ", stringify!(worker_id.0)),
        )?)
        .bind(operation.as_str())
        .bind(workflow_operation)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("worker operation active lease count", e))?;
        Ok(WorkerOperationCapacity {
            active_leases: u32_from_i64(active_leases)?,
            max_parallel: max_parallel_in_tx(tx, worker_id, &operation).await?,
        })
    }

    /// Read the hardware tokens and capability details one worker declares for an
    /// operation, whatever the worker's status.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if the rows cannot be queried or decoded.
    pub async fn operation_capability_details_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        operation: &TicketOperation,
    ) -> Result<(Vec<String>, Vec<JsonValue>), VoomError> {
        operation_capability_details_in_tx(tx, worker_id, operation).await
    }

    /// List workers whose effective capability and grants allow an operation.
    ///
    /// Each worker appears at most once. The result is observational; lease
    /// acquisition must recheck eligibility in its write transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] when worker, lease, capability, or grant
    /// rows cannot be read or decoded, and [`VoomError::Config`] when an
    /// accelerator capability omits its required hardware token.
    pub async fn operation_candidates(
        &self,
        operation: &TicketOperation,
    ) -> Result<Vec<WorkerOperationCandidate>, VoomError> {
        let mut tx = begin_read_only(
            &StorePool::wrap(&self.pool),
            "workers: operation_candidates",
        )
        .await?;
        let out = self.operation_candidates_in_tx(&mut tx, operation).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    /// Lists every durable capability declaration for an operation, including
    /// declarations owned by stale or retired workers.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] if capability rows cannot be queried or
    /// decoded.
    pub async fn operation_capability_history(
        &self,
        operation: &TicketOperation,
    ) -> Result<Vec<WorkerOperationCapability>, VoomError> {
        let operations = operation.normalize().matching_tokens();
        let rows = sqlx::query(
            "SELECT worker_id, hardware, extra FROM worker_capabilities \
             WHERE operation IN (?, ?) ORDER BY id ASC",
        )
        .bind(operations.first().map(TicketOperation::as_str))
        .bind(operations.get(1).map(TicketOperation::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("worker capability history", error))?;
        let mut capabilities = Vec::with_capacity(rows.len());
        for row in rows {
            let worker_id: i64 = row
                .try_get("worker_id")
                .map_err(|error| map_row_err("worker capability history worker", error))?;
            let hardware: String = row
                .try_get("hardware")
                .map_err(|error| map_row_err("worker capability history hardware", error))?;
            let extra: String = row
                .try_get("extra")
                .map_err(|error| map_row_err("worker capability history extra", error))?;
            capabilities.push(WorkerOperationCapability {
                worker_id: WorkerId(u64_from_i64(
                    worker_id,
                    concat!(module_path!(), ": ", stringify!(worker_id)),
                )?),
                hardware: parse_string_array_json(&hardware, "hardware")?,
                extra: serde_json::from_str(&extra).map_err(|error| {
                    VoomError::database_context("parse worker capability history extra", error)
                })?,
            });
        }
        Ok(capabilities)
    }

    /// [`Self::operation_candidates`] in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Database`] when the rows cannot be read or decoded.
    pub async fn operation_candidates_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        operation: &TicketOperation,
    ) -> Result<Vec<WorkerOperationCandidate>, VoomError> {
        let rows = sqlx::query("SELECT id AS worker_id FROM workers ORDER BY id ASC")
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("worker operation candidates", e))?;
        let mut candidates = Vec::new();
        for row in rows {
            let worker_id = worker_candidate_id(&row)?;
            let eligibility = self
                .operation_eligibility_in_tx(tx, worker_id, operation)
                .await?;
            if !eligibility.is_eligible() {
                continue;
            }
            let capacity = self
                .operation_capacity_in_tx(tx, worker_id, operation)
                .await?;
            let (hardware, capability_extra) =
                operation_capability_details_in_tx(tx, worker_id, operation).await?;
            candidates.push(WorkerOperationCandidate {
                worker_id,
                active_leases: capacity.active_leases,
                max_parallel: capacity.max_parallel,
                hardware,
                capability_extra,
            });
        }
        Ok(candidates)
    }

    /// Return a non-retired worker owned by the supplied node.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::NotFound`] when the worker does not exist,
    /// [`VoomError::Conflict`] when another node owns it or it is retired, and
    /// [`VoomError::Database`] if the row cannot be queried or decoded.
    pub async fn node_owned_worker_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        node_id: NodeId,
    ) -> Result<Worker, VoomError> {
        let worker = self.worker_of_node_in_tx(tx, worker_id, node_id).await?;
        if worker.status == WorkerStatus::Retired {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} is retired"
            )));
        }
        Ok(worker)
    }

    /// Return a worker, live or retired, only when it belongs to `node_id`.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::NotFound`] when the worker is absent and
    /// [`VoomError::Conflict`] when another node owns it.
    pub async fn worker_of_node_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        node_id: NodeId,
    ) -> Result<Worker, VoomError> {
        let worker = get_in_tx(tx, worker_id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("worker {worker_id}")))?;
        if worker.node_id != Some(node_id) {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} is not owned by node {node_id}"
            )));
        }
        Ok(worker)
    }

    /// Return a live worker only when both its logical node and incarnation match.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::NotFound`] when the worker is absent,
    /// [`VoomError::Conflict`] for a caller-supplied fence mismatch, and
    /// [`VoomError::Database`] when persisted ownership is corrupt.
    pub async fn incarnation_owned_worker_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        node_id: NodeId,
        incarnation_id: NodeIncarnationId,
    ) -> Result<Worker, VoomError> {
        let worker = self.node_owned_worker_in_tx(tx, worker_id, node_id).await?;
        if worker.node_incarnation_id != Some(incarnation_id) {
            return Err(VoomError::Conflict(format!(
                "worker {worker_id} does not belong to node incarnation {incarnation_id}"
            )));
        }
        Ok(worker)
    }
}

/// Held `transcode_video` leases on one accelerator device, counting both the
/// exact kind and the namespaced kind a workflow renders.
///
/// A `const` rather than an inline literal because the namespaced form embeds
/// [`WORKFLOW_OPERATION_NAMESPACE`] in SQL, where no Rust constant can be
/// interpolated at compile time. `accelerator_sql_matches_the_namespace_constant`
/// asserts the two agree, so renaming the namespace fails a test instead of
/// silently counting nothing here.
const ACCELERATOR_ACTIVE_LEASES_SQL: &str = "SELECT COUNT(DISTINCT leases.id) FROM leases \
     JOIN tickets ON tickets.id = leases.ticket_id \
     JOIN worker_capabilities ON worker_capabilities.worker_id = leases.worker_id \
     WHERE leases.state = 'held' \
       AND (tickets.kind = 'transcode_video' \
            OR tickets.kind = 'synthetic.workflow.operation.transcode_video') \
       AND worker_capabilities.operation IN ('transcode_video', \
            'synthetic.workflow.operation.transcode_video') \
       AND json_extract(worker_capabilities.hardware, '$[0]') = ?";

/// Per-device `transcode_video` capacity for an accelerator-bound worker.
///
/// The device is keyed off the capability's own `hardware` token rather than a
/// token repeated inside `extra.accelerator`. Only the NVIDIA descriptor carries a
/// `hardware_token` field; reading the key from the descriptor would silently yield
/// no capacity row for any other backend, so the bound device would never receive
/// work. `hardware` is where ADR 0049 §4 puts the stable token, and ADR 0049 §6
/// defines capacity across "every worker advertising the same stable hardware
/// token", so it is also the correct grouping key.
async fn accelerator_operation_capacity(
    tx: &mut StoreTx<'_>,
    worker_id: WorkerId,
) -> Result<Option<WorkerOperationCapacity>, VoomError> {
    let row = sqlx::query(
        "SELECT json_extract(hardware, '$[0]') AS hardware_token \
         FROM worker_capabilities \
         WHERE worker_id = ? AND operation IN ('transcode_video', \
            'synthetic.workflow.operation.transcode_video') \
           AND json_type(extra, '$.accelerator') = 'object' \
         ORDER BY id ASC LIMIT 1",
    )
    .bind(i64_from_u64(
        worker_id.0,
        concat!(module_path!(), ": ", stringify!(worker_id.0)),
    )?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("accelerator capacity descriptor", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let hardware_token: Option<String> = row
        .try_get("hardware_token")
        .map_err(|error| map_row_err("accelerator hardware token", error))?;
    let hardware_token = hardware_token.ok_or_else(|| {
        VoomError::Config(format!(
            "worker {worker_id} advertises a transcode_video accelerator descriptor but no \
             hardware token; the capability must carry the device token so per-device capacity \
             can be counted"
        ))
    })?;
    let max_parallel = sqlx::query_scalar::<_, i64>(
        "SELECT MIN(CAST(json_extract(extra, '$.accelerator.max_sessions') AS INTEGER)) \
         FROM worker_capabilities \
         JOIN workers ON workers.id = worker_capabilities.worker_id \
         WHERE operation IN ('transcode_video', \
            'synthetic.workflow.operation.transcode_video') AND workers.status != 'retired' \
           AND json_extract(hardware, '$[0]') = ?",
    )
    .bind(&hardware_token)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("accelerator capacity limit", error))?;
    let active_leases = sqlx::query_scalar::<_, i64>(ACCELERATOR_ACTIVE_LEASES_SQL)
        .bind(hardware_token)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("accelerator active lease count", error))?;
    Ok(Some(WorkerOperationCapacity {
        active_leases: u32_from_i64(active_leases)?,
        max_parallel: u32_from_i64(max_parallel)?,
    }))
}

async fn operation_capability_details_in_tx(
    tx: &mut StoreTx<'_>,
    worker_id: WorkerId,
    operation: &TicketOperation,
) -> Result<(Vec<String>, Vec<JsonValue>), VoomError> {
    let operations = operation.normalize().matching_tokens();
    let rows = sqlx::query(
        "SELECT hardware, extra FROM worker_capabilities \
         WHERE worker_id = ? AND operation IN (?, ?) ORDER BY id ASC",
    )
    .bind(i64_from_u64(
        worker_id.0,
        concat!(module_path!(), ": ", stringify!(worker_id.0)),
    )?)
    .bind(operations.first().map(TicketOperation::as_str))
    .bind(operations.get(1).map(TicketOperation::as_str))
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("worker capability details", error))?;
    let mut hardware = Vec::new();
    let mut extra = Vec::with_capacity(rows.len());
    for row in rows {
        let encoded_hardware: String = row
            .try_get("hardware")
            .map_err(|error| map_row_err("worker capability hardware", error))?;
        hardware.extend(parse_string_array_json(&encoded_hardware, "hardware")?);
        let encoded_extra: String = row
            .try_get("extra")
            .map_err(|error| map_row_err("worker capability extra", error))?;
        extra.push(serde_json::from_str(&encoded_extra).map_err(|error| {
            VoomError::database_context("parse worker capability extra", error)
        })?);
    }
    Ok((hardware, extra))
}

fn worker_candidate_id(row: &sqlx::sqlite::SqliteRow) -> Result<WorkerId, VoomError> {
    let worker_id: i64 = row
        .try_get("worker_id")
        .map_err(|e| map_row_err("worker operation candidates", e))?;
    Ok(WorkerId(u64_from_i64(
        worker_id,
        concat!(module_path!(), ": ", stringify!(worker_id)),
    )?))
}

async fn max_parallel_in_tx(
    tx: &mut StoreTx<'_>,
    worker_id: WorkerId,
    operation: &TicketOperation,
) -> Result<u32, VoomError> {
    let rows =
        sqlx::query("SELECT max_parallel FROM worker_grants WHERE worker_id = ? ORDER BY id")
            .bind(i64_from_u64(
                worker_id.0,
                concat!(module_path!(), ": ", stringify!(worker_id.0)),
            )?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("worker max_parallel read", e))?;
    let mut operation_limit = None;
    let mut wildcard_limit = None;
    for row in rows {
        let raw: String = row
            .try_get("max_parallel")
            .map_err(|e| map_row_err("worker max_parallel", e))?;
        let value: JsonValue = serde_json::from_str(&raw)
            .map_err(|e| VoomError::database_context("parse worker max_parallel", e))?;
        for alias in operation.normalize().matching_tokens() {
            operation_limit = max_limit(
                operation_limit,
                positive_u32(value.get(alias.as_str()), "max_parallel operation")?,
            );
        }
        wildcard_limit = max_limit(
            wildcard_limit,
            positive_u32(value.get("*"), "max_parallel wildcard")?,
        );
    }
    Ok(operation_limit.or(wildcard_limit).unwrap_or(1))
}

fn max_limit(current: Option<u32>, candidate: Option<u32>) -> Option<u32> {
    match (current, candidate) {
        (Some(current), Some(candidate)) => Some(current.max(candidate)),
        (Some(current), None) => Some(current),
        (None, Some(candidate)) => Some(candidate),
        (None, None) => None,
    }
}

fn positive_u32(value: Option<&JsonValue>, field: &'static str) -> Result<Option<u32>, VoomError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(limit) = value.as_u64() else {
        return Err(VoomError::database(format!("{field} must be an integer")));
    };
    if limit == 0 {
        return Err(VoomError::database(format!("{field} must be positive")));
    }
    u32::try_from(limit)
        .map(Some)
        .map_err(|_| VoomError::database(format!("{field} does not fit u32")))
}

async fn get_in_tx(tx: &mut StoreTx<'_>, id: WorkerId) -> Result<Option<Worker>, VoomError> {
    let row = sqlx::query(
        "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
         w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
         ni.node_id AS incarnation_node_id \
         FROM workers w \
         LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
         WHERE w.id = ?",
    )
    .bind(i64_from_u64(
        id.0,
        concat!(module_path!(), ": ", stringify!(id.0)),
    )?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("workers reload", e))?;
    row.as_ref().map(row_to_worker).transpose()
}

async fn get_by_name_in_tx(tx: &mut StoreTx<'_>, name: &str) -> Result<Option<Worker>, VoomError> {
    let row = sqlx::query(
        "SELECT w.id, w.node_id, w.name, w.kind, w.status, w.registered_at, \
         w.last_seen_at, w.retired_at, w.epoch, w.node_incarnation_id, \
         ni.node_id AS incarnation_node_id \
         FROM workers w \
         LEFT JOIN node_incarnations ni ON ni.incarnation_id = w.node_incarnation_id \
         WHERE w.name = ?",
    )
    .bind(name)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("workers get by name", e))?;
    row.as_ref().map(row_to_worker).transpose()
}

fn row_to_worker(row: &sqlx::sqlite::SqliteRow) -> Result<Worker, VoomError> {
    let id: i64 = row.try_get("id").map_err(|e| map_row_err("workers", e))?;
    let node_id: Option<i64> = row
        .try_get("node_id")
        .map_err(|e| map_row_err("workers", e))?;
    let node_incarnation_id: Option<String> = row
        .try_get("node_incarnation_id")
        .map_err(|error| map_row_err("workers node incarnation id", error))?;
    let incarnation_node_id: Option<i64> = row
        .try_get("incarnation_node_id")
        .map_err(|error| map_row_err("workers incarnation owner", error))?;
    let name: String = row.try_get("name").map_err(|e| map_row_err("workers", e))?;
    let kind: String = row.try_get("kind").map_err(|e| map_row_err("workers", e))?;
    let status: String = row
        .try_get("status")
        .map_err(|e| map_row_err("workers", e))?;
    let registered: String = row
        .try_get("registered_at")
        .map_err(|e| map_row_err("workers", e))?;
    let last_seen: String = row
        .try_get("last_seen_at")
        .map_err(|e| map_row_err("workers", e))?;
    let retired: Option<String> = row
        .try_get("retired_at")
        .map_err(|e| map_row_err("workers", e))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|e| map_row_err("workers", e))?;
    let (node_id, node_incarnation_id) =
        worker_incarnation_projection(node_id, node_incarnation_id, incarnation_node_id)?;
    let status = WorkerStatus::parse_database("workers.status", &status)?;
    let retired_at = retired.map(|value| parse_iso8601(&value)).transpose()?;
    if (status == WorkerStatus::Retired) != retired_at.is_some() {
        return Err(VoomError::database(
            "workers status/retired timestamp pair is invalid",
        ));
    }
    Ok(Worker {
        id: WorkerId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        node_id,
        node_incarnation_id,
        name,
        kind: WorkerKind::parse_database("workers.kind", &kind)?,
        status,
        registered_at: parse_iso8601(&registered)?,
        last_seen_at: parse_iso8601(&last_seen)?,
        retired_at,
        epoch: u64_from_i64(epoch, concat!(module_path!(), ": ", stringify!(epoch)))?,
    })
}

fn worker_incarnation_projection(
    node_id: Option<i64>,
    incarnation_id: Option<String>,
    incarnation_node_id: Option<i64>,
) -> Result<(Option<NodeId>, Option<NodeIncarnationId>), VoomError> {
    let node_id = node_id
        .map(|id| u64_from_i64(id, "workers.node_id").map(NodeId))
        .transpose()?;
    let incarnation_id = incarnation_id
        .map(|id| NodeIncarnationId::parse_database("workers node incarnation id", &id))
        .transpose()?;
    let incarnation_node_id = incarnation_node_id
        .map(|id| u64_from_i64(id, "workers incarnation owner").map(NodeId))
        .transpose()?;
    match (incarnation_id, node_id, incarnation_node_id) {
        (None, _, None) => {}
        (None, _, Some(owner)) => {
            return Err(VoomError::database(format!(
                "worker without an incarnation resolved incarnation owner {owner}"
            )));
        }
        (Some(_), Some(node), Some(owner)) if node == owner => {}
        (Some(incarnation), Some(node), Some(owner)) => {
            return Err(VoomError::database(format!(
                "worker node {node} disagrees with incarnation owner {owner} for {incarnation}"
            )));
        }
        (Some(incarnation), None, _) => {
            return Err(VoomError::database(format!(
                "worker incarnation {incarnation} has no worker node owner"
            )));
        }
        (Some(incarnation), Some(node), None) => {
            return Err(VoomError::database(format!(
                "worker incarnation {incarnation} does not resolve for node {node}"
            )));
        }
    }
    Ok((node_id, incarnation_id))
}

fn row_to_inspection(row: &sqlx::sqlite::SqliteRow) -> Result<WorkerInspection, VoomError> {
    let worker = row_to_worker(row)?;
    let node_id: Option<i64> = row
        .try_get("node_context_id")
        .map_err(|e| map_row_err("workers inspection", e))?;
    if let (Some(worker_node_id), None) = (worker.node_id, node_id) {
        return Err(VoomError::database(format!(
            "workers inspection missing node context: worker_id={} node_id={}",
            worker.id, worker_node_id
        )));
    }
    let node = node_id
        .map(|id| {
            let name: String = row
                .try_get("node_context_name")
                .map_err(|e| map_row_err("workers inspection", e))?;
            let kind: String = row
                .try_get("node_context_kind")
                .map_err(|e| map_row_err("workers inspection", e))?;
            let status: String = row
                .try_get("node_context_status")
                .map_err(|e| map_row_err("workers inspection", e))?;
            let last_seen: String = row
                .try_get("node_context_last_seen_at")
                .map_err(|e| map_row_err("workers inspection", e))?;
            Ok(WorkerNodeContext {
                id: NodeId(u64_from_i64(
                    id,
                    concat!(module_path!(), ": ", stringify!(id)),
                )?),
                name,
                kind: NodeKind::parse_database("nodes.kind", &kind)?,
                status: NodeStatus::parse_database("nodes.status", &status)?,
                last_seen_at: parse_iso8601(&last_seen)?,
            })
        })
        .transpose()?;
    Ok(WorkerInspection { worker, node })
}

fn parse_string_array_json(input: &str, field: &'static str) -> Result<Vec<String>, VoomError> {
    serde_json::from_str(input)
        .map_err(|e| VoomError::database_context(format!("parse worker {field}"), e))
}

fn parse_operation_array_json(
    input: &str,
    field: &'static str,
) -> Result<Vec<TicketOperation>, VoomError> {
    let raw = parse_string_array_json(input, field)?;
    raw.into_iter()
        .map(|operation| TicketOperation::from_stored(operation, field))
        .collect()
}

#[cfg(test)]
#[path = "workers_test.rs"]
mod tests;
