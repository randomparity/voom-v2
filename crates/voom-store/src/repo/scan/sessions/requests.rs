//! Persist intent and validate committed request histories (ADR 0192). Live root eligibility,
//! proposed leases and dispatch decisions belong to the control plane.
use sqlx::{Row, sqlite::SqliteRow};
use voom_core::{
    InventoryEntryId, InventoryGroup, LeaseId, OperationKind, ScanRequestId,
    ScanRequestStatus as Status, ScanScope, ScanSessionId, ScanSessionStatus as SessionStatus,
    ScanTerminalReason, StorageRootId, TicketId, VoomError,
};

use super::{
    ScanSession, SqliteScanSessionRepo, StorePool, StoreTx, checked_u32, checked_u64, i64_from_u64,
    inventory::{decode_scope, publication_value},
    optional_scan_session_id, optional_u64_column, string_column,
    validate_completion_high_watermark_in_tx, validate_completion_ledger_in_tx,
    validate_scan_session_integrity,
};
use crate::repo::execution::{
    leases::{LeaseState, ReleaseReason, SqliteLeaseRepo},
    tickets::{SqliteTicketRepo, Ticket, TicketState, row_to_ticket, ticket_row_in_tx},
};

/// Request plus the latest attempt. A retry retains its interrupted attempt
/// until admission links a new one. Both attempts are checked on every read.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScanRequest {
    pub request_id: ScanRequestId,
    pub storage_root_id: StorageRootId,
    pub scope: ScanScope,
    pub entry_id: Option<InventoryEntryId>,
    pub expected_inventory_id: Option<ScanSessionId>,
    pub waiting_for_session_id: Option<ScanSessionId>,
    pub status: Status,
    pub reason: Option<String>,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
    pub scan_session_id: Option<ScanSessionId>,
    pub ticket_id: Option<TicketId>,
    pub membership_session_id: Option<ScanSessionId>,
    pub observation_count: u64,
    #[serde(skip)]
    pub idle_timeout_seconds: u32,
}

struct HistoricalRevision {
    source: ScanSession,
    group: InventoryGroup,
    digest: [u8; 32],
}

fn database(e: sqlx::Error) -> VoomError {
    VoomError::database_context("scan request", e)
}

fn invalid() -> VoomError {
    VoomError::database("invalid scan request or attempt linkage")
}

impl SqliteScanSessionRepo {
    /// Return the same history for either attempt. An unlinked session
    /// predating the migration or created directly has no request.
    pub async fn request_for_session_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: ScanSessionId,
    ) -> Result<Option<ScanRequest>, VoomError> {
        let absent = || VoomError::NotFound(format!("scan session {session} not found"));
        let row = sqlx::query(
            "SELECT s.id, s.request_id, a.request_id AS attempt_request
             FROM (SELECT ? AS id) k LEFT JOIN scan_sessions s ON s.id=k.id
             LEFT JOIN scan_request_attempts a ON a.session_id=k.id",
        )
        .bind(i64::try_from(session.0).map_err(|_| absent())?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(database)?;
        let id = optional_u64_column(&row, "request_id")?.map(ScanRequestId);
        if id != optional_u64_column(&row, "attempt_request")?.map(ScanRequestId) {
            return Err(invalid());
        }
        if optional_scan_session_id(&row, "id")?.is_none() {
            return Err(absent());
        }
        let Some(id) = id else { return Ok(None) };
        self.request_in_tx(tx, id).await.map(Some)
    }

    /// Inspect a request without consulting current group eligibility.
    pub async fn request_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: ScanRequestId,
    ) -> Result<ScanRequest, VoomError> {
        let absent = || VoomError::NotFound(format!("scan request {id} not found"));
        let key = i64::try_from(id.0).map_err(|_| absent())?;
        let row = sqlx::query(
            "SELECT r.*,i.provider_relative_locator AS target_locator,
                i.storage_root_id AS entry_root, root.id AS linked_root,
                (SELECT count(*) FROM scan_sessions WHERE request_id=r.id) AS linked_sessions
             FROM scan_requests r LEFT JOIN inventory_entries i ON i.id=r.entry_id
             LEFT JOIN library_roots root ON root.id=r.storage_root_id WHERE r.id=?",
        )
        .bind(key)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(database)?;
        let Some(row) = row else {
            // A missing parent is a storage fault even when reached by ID.
            let referenced: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM scan_sessions WHERE request_id=?)
                 OR EXISTS(SELECT 1 FROM scan_request_attempts WHERE request_id=?)",
            )
            .bind(key)
            .bind(key)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(database)?;
            return Err(if referenced { invalid() } else { absent() });
        };
        let mut request = decode_request(&row)?;
        let linked = checked_u32(&row, "linked_sessions")?;
        let attempts = sqlx::query(
            "SELECT a.*,s.request_id AS session_request,
                (SELECT COUNT(*) FROM file_locations
                 WHERE retired_by_scan_session_id=a.session_id) AS attributed_location_count
             FROM scan_request_attempts a LEFT JOIN scan_sessions s ON s.id=a.session_id
             WHERE a.request_id=? ORDER BY a.attempt",
        )
        .bind(key)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
        // Each attempt must point back to a distinct linked session. Check
        // the reverse count too, so a lost attempt cannot hide publication.
        if usize::try_from(linked).ok() != Some(attempts.len()) {
            return Err(invalid());
        }
        validate_count(&request, linked)?;
        let revision = self.revision_in_tx(tx, &request, linked).await?;
        for attempt in &attempts {
            self.read_attempt_in_tx(tx, &mut request, attempt, revision.as_ref(), linked)
                .await?;
        }
        self.check_dependency_in_tx(tx, &request).await?;
        Ok(request)
    }

    // Validate the revision even while waiting. Only linked attempts pin
    // a historical group. Both attempts must match the same digest.
    async fn revision_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &ScanRequest,
        count: u32,
    ) -> Result<Option<HistoricalRevision>, VoomError> {
        let Some(id) = request.expected_inventory_id else {
            return Ok(None);
        };
        let source = self
            .mutation_session_in_tx(tx, id)
            .await?
            .ok_or_else(invalid)?;
        let provisional = request.waiting_for_session_id == Some(id) && count == 0;
        if id.0 == 0
            || source.storage_root_id != request.storage_root_id
            || source.scope != ScanScope::Inventory
            || request.waiting_for_session_id.is_some_and(|walk| walk < id)
            || (!provisional && source.status != SessionStatus::Succeeded)
            || (count != 0 && self.inventory_lease_in_tx(tx, &source).await?.is_none())
        {
            return Err(invalid());
        }
        if count == 0 {
            return Ok(None);
        }
        let ScanScope::Verify(path) = &request.scope else {
            return Err(invalid());
        };
        let group = super::membership::historical_group_in_tx(tx, &source, path, false).await?;
        let digest = super::group_digest(source.id, &group)?;
        Ok(Some(HistoricalRevision {
            source,
            group,
            digest,
        }))
    }

    async fn check_dependency_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &ScanRequest,
    ) -> Result<(), VoomError> {
        let Some(id) = request.waiting_for_session_id else {
            return Ok(());
        };
        let walk = self
            .mutation_session_in_tx(tx, id)
            .await?
            .ok_or_else(invalid)?;
        validate_dependency(request, &walk)
    }

    async fn read_attempt_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &mut ScanRequest,
        row: &SqliteRow,
        revision: Option<&HistoricalRevision>,
        total: u32,
    ) -> Result<(), VoomError> {
        let session_id = ScanSessionId(checked_u64(row, "session_id")?);
        let ticket_id = TicketId(checked_u64(row, "ticket_id")?);
        let n = checked_u32(row, "attempt")?;
        let session = self
            .mutation_session_in_tx(tx, session_id)
            .await?
            .ok_or_else(invalid)?;
        if n != request.attempts + 1
            || session_id.0 == 0
            || ticket_id.0 == 0
            || request
                .scan_session_id
                .is_some_and(|previous| previous >= session_id)
            || ScanRequestId(checked_u64(row, "session_request")?) != request.request_id
            || session.storage_root_id != request.storage_root_id
            || session.scope != request.scope
            || session.idle_timeout_seconds != request.idle_timeout_seconds
            || (session.started_at.is_none() && session.observation_count != 0)
        {
            return Err(invalid());
        }
        validate_scan_session_integrity(&session, checked_u64(row, "attributed_location_count")?)?;
        validate_completion_high_watermark_in_tx(tx, &session).await?;
        let ticket = SqliteTicketRepo::new(StorePool::wrap(&self.pool))
            .get_in_tx(tx, ticket_id)
            .await?
            .ok_or_else(invalid)?;
        check_ticket(&ticket, &session)?;
        // Check accepted counts even for interrupted walks. Full scans can
        // have unpublished evidence and keep their own completion semantics.
        let unpublished =
            validate_completion_ledger_in_tx(tx, &session, revision.map(|r| &r.group)).await?;
        let pin = Self::verification_pin_in_tx(tx, &session).await?;
        let inventory_lease = self.inventory_lease_in_tx(tx, &session).await?;
        let bound = pin.as_ref().and_then(|p| p.lease_id).or(inventory_lease);
        Self::held_scan_lease_in_tx(tx, &ticket, bound, false).await?;
        match &session.scope {
            ScanScope::Verify(_) => {
                let HistoricalRevision { source, digest, .. } = revision.ok_or_else(invalid)?;
                let pin = pin.ok_or_else(invalid)?;
                if pin.ticket_id != ticket_id
                    || pin.inventory_session_id != source.id
                    || &pin.digest != digest
                    || source.id >= session_id
                    || source.owner_node_id != session.owner_node_id
                    || source.root_epoch != session.root_epoch
                    || session.observation_count > 1
                    || (session.status == SessionStatus::Succeeded
                        && session.observation_count != 1)
                    || !unpublished.is_empty()
                {
                    return Err(invalid());
                }
                request.membership_session_id = Some(source.id);
            }
            ScanScope::Inventory => {
                if inventory_lease.is_some() != session.started_at.is_some() {
                    return Err(invalid());
                }
                if let Some(lease) = inventory_lease {
                    let lease = SqliteLeaseRepo::new(StorePool::wrap(&self.pool))
                        .get_in_tx(tx, lease)
                        .await?
                        .ok_or_else(invalid)?;
                    if lease.ticket_id != ticket_id {
                        return Err(invalid());
                    }
                }
            }
            ScanScope::Full => {}
        }
        if validate_outcome(request, &session, &ticket, row, n == total)? {
            request.retry_reason = session
                .terminal_reason
                .as_ref()
                .map(|r| r.as_str().to_owned());
        }
        request.attempts = n;
        request.scan_session_id = Some(session_id);
        request.ticket_id = Some(ticket_id);
        request.observation_count = session.observation_count;
        if request.status == Status::Admitted && session.status == SessionStatus::Running {
            request.status = Status::Running;
        }
        Ok(())
    }
}

// Check the scan identity and single-dispatch budget before any increment.
// The control plane owns validation of the full workflow and access policy.
fn check_ticket(ticket: &Ticket, session: &ScanSession) -> Result<(), VoomError> {
    let payload = &ticket.payload;
    let rendered = &payload["rendered_payload"];
    let scan = OperationKind::ScanLibrary.as_str();
    if ticket.kind.as_str() != "synthetic.workflow.operation.scan_library"
        || ticket.job_id.is_some()
        || ticket.max_attempts != 1
        || ticket.attempt > ticket.max_attempts
        || (ticket.state == TicketState::Ready && ticket.attempt != 0)
        || (ticket.state == TicketState::Leased && ticket.attempt != 1)
        || ticket.state == TicketState::Pending
        || session.owner_node_id.0 == 0
        || payload["workflow_id"] != "scan-run"
        || payload["operation"] != scan
        || rendered["operation"] != scan
        || payload["plan_id"] != session.id.to_string()
        || payload["branch_id"] != format!("scan-run-{}", session.id)
        || payload["node_id"] != session.owner_node_id.to_string()
        || rendered["scan_session_id"] != session.id.to_string()
        || rendered["source_storage_root_id"].as_u64() != Some(session.storage_root_id.0)
        || rendered["scope"]
            != serde_json::to_value(&session.scope)
                .map_err(|e| VoomError::database_context("scan request scope", e))?
    {
        return Err(invalid());
    }
    Ok(())
}

fn decode_request(row: &SqliteRow) -> Result<ScanRequest, VoomError> {
    let scope = decode_scope(row)?;
    let root = StorageRootId(checked_u64(row, "storage_root_id")?);
    let entry = optional_u64_column(row, "entry_id")?.map(InventoryEntryId);
    let revision = optional_scan_session_id(row, "revision_id")?;
    let walk = optional_scan_session_id(row, "walk_id")?;
    let idle = checked_u32(row, "idle_timeout_seconds")?;
    let status = Status::parse_database("scan_requests.status", string_column(row, "status")?)?;
    let id = ScanRequestId(checked_u64(row, "id")?);
    if id.0 == 0
        || root.0 == 0
        || checked_u64(row, "linked_root")? != root.0
        || !(1..=86400).contains(&idle)
        || status == Status::Running
        || entry.is_some() != matches!(scope, ScanScope::Verify(_))
        || entry.is_some() != revision.or(walk).is_some()
        || entry.is_some()
            && (checked_u64(row, "entry_root")? != root.0 || entry == Some(InventoryEntryId(0)))
    {
        return Err(invalid());
    }
    Ok(ScanRequest {
        request_id: id,
        storage_root_id: root,
        scope,
        entry_id: entry,
        expected_inventory_id: revision,
        waiting_for_session_id: walk,
        status,
        reason: row.try_get("reason").map_err(database)?,
        attempts: 0,
        retry_reason: None,
        scan_session_id: None,
        ticket_id: None,
        membership_session_id: None,
        observation_count: 0,
        idle_timeout_seconds: idle,
    })
}

fn validate_count(request: &ScanRequest, n: u32) -> Result<(), VoomError> {
    let file = request.entry_id.is_some();
    let valid = match request.status {
        Status::Waiting => n == 0,
        Status::Retry => file && n == 1,
        Status::Blocked => n == 0 || (file && n == 1),
        Status::Superseded => file && n <= 1,
        Status::Cancelled => true,
        Status::Admitted | Status::Running | Status::Succeeded | Status::Failed => n != 0,
    };
    let needs_reason = !matches!(
        request.status,
        Status::Waiting | Status::Admitted | Status::Succeeded
    );
    if !valid
        || n > if file { 2 } else { 1 }
        || request.reason.is_some() != needs_reason
        || request
            .reason
            .as_ref()
            .is_some_and(|reason| reason.trim_ascii().is_empty() || reason.contains('\0'))
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_dependency(request: &ScanRequest, walk: &ScanSession) -> Result<(), VoomError> {
    if walk.id.0 == 0
        || request.waiting_for_session_id != Some(walk.id)
        || walk.storage_root_id != request.storage_root_id
        || matches!(walk.scope, ScanScope::Verify(_))
        || (request.expected_inventory_id.is_none() && walk.scope != ScanScope::Full)
        || request
            .expected_inventory_id
            .is_some_and(|revision| walk.id < revision)
        || ((request.status == Status::Superseded
            || request
                .scan_session_id
                .is_some_and(|attempt| walk.id < attempt))
            && walk.status != SessionStatus::Succeeded)
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_outcome(
    request: &ScanRequest,
    session: &ScanSession,
    ticket: &Ticket,
    attempt: &SqliteRow,
    current: bool,
) -> Result<bool, VoomError> {
    let routing = match checked_u32(attempt, "failed_by_routing")? {
        0 => false,
        1 => true,
        _ => return Err(invalid()),
    };
    let reason = session
        .terminal_reason
        .as_ref()
        .map(ScanTerminalReason::as_str);
    let stale = session.status == SessionStatus::Stale;
    let failed = session.status == SessionStatus::Failed;
    // The owner can supply any valid failure text. Only the stored origin
    // distinguishes rejection from failed routing after lease settlement.
    if routing
        && (!failed
            || ticket.state != TicketState::Failed
            || reason != Some(format!("routing ticket {} failed", ticket.id).as_str()))
    {
        return Err(invalid());
    }
    let retryable = (stale || routing)
        && session.observation_count == 0
        && request.entry_id.is_some()
        && request.attempts == 0;
    // Only an interrupted first attempt can acquire a later dependency.
    if request
        .waiting_for_session_id
        .is_some_and(|id| id > session.id)
        && !retryable
    {
        return Err(invalid());
    }
    let same_reason = reason == request.reason.as_deref();
    let valid = if current {
        match request.status {
            Status::Admitted => matches!(
                session.status,
                SessionStatus::Requested | SessionStatus::Running
            ),
            Status::Succeeded => session.status == SessionStatus::Succeeded,
            Status::Failed => (failed || stale) && same_reason && !retryable,
            Status::Cancelled => {
                (session.status == SessionStatus::Cancelled && same_reason) || retryable
            }
            Status::Retry => retryable && same_reason,
            Status::Blocked | Status::Superseded => retryable,
            Status::Running | Status::Waiting => false,
        }
    } else {
        retryable
    };
    if valid { Ok(retryable) } else { Err(invalid()) }
}

/// The active link used within a transition. A terminal change must be
/// followed by a checked request read before committing the transaction.
#[derive(Debug)]
pub struct AdmittedScanAttempt {
    pub request_id: ScanRequestId,
    pub number: u32,
    pub ticket: Ticket,
    pub held_lease: Option<LeaseId>,
}

impl AdmittedScanAttempt {
    /// Retire a checked, never-dispatched attempt under its original writer
    /// reservation. A local stop can precede dispatch eligibility after a
    /// backward clock adjustment.
    pub async fn retire_ready_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        now: time::OffsetDateTime,
    ) -> Result<Ticket, VoomError> {
        if self.ticket.state != TicketState::Ready || self.held_lease.is_some() {
            return Err(invalid());
        }
        SqliteTicketRepo::write_ready_failure_in_tx(tx, self.ticket.id, 0, 1, &super::iso8601(now)?)
            .await
    }
}

// Every request permits at most two attempts. Three links are already
// contradictory, even when the reverse session index has many more.
pub(super) const EVIDENCE_ATTEMPTS_SQL: &str = "SELECT s.id AS source_session, s.request_id, s.scoped_lease_id, l.ticket_id AS lease_ticket, a.request_id AS parent,
            a.attempt, a.ticket_id, a.failed_by_routing, p.ticket_id AS pin_ticket,
            EXISTS (SELECT 1 FROM inventory_groups WHERE session_id=s.id) AS has_groups,
            r.*, i.provider_relative_locator AS target_locator, i.storage_root_id AS entry_root,
            root.id AS linked_root, owner.owner_node_id AS root_owner, owner.root_epoch AS current_epoch,
            (SELECT count(*) FROM (SELECT 1 FROM scan_sessions WHERE request_id=r.id LIMIT 3)) AS linked_sessions,
            (SELECT count(*) FROM scan_request_attempts WHERE request_id=r.id) AS attempts
         FROM json_each(?) k CROSS JOIN scan_sessions s ON s.id=k.value
         LEFT JOIN scan_request_attempts a ON a.session_id=s.id
         LEFT JOIN leases l ON l.id=s.scoped_lease_id
         LEFT JOIN verification_membership p ON p.session_id=s.id
         LEFT JOIN scan_requests r ON r.id=a.request_id
         LEFT JOIN inventory_entries i ON i.id=r.entry_id
         LEFT JOIN library_roots root ON root.id=r.storage_root_id
         LEFT JOIN library_roots owner ON owner.id=s.storage_root_id ORDER BY k.key";

async fn attempt_rows(
    tx: &mut StoreTx<'_>,
    ids: &[ScanSessionId],
) -> Result<Vec<SqliteRow>, VoomError> {
    let keys = ids
        .iter()
        .map(|id| i64_from_u64(id.0, "request session"))
        .collect::<Result<Vec<_>, _>>()?;
    let rows = sqlx::query(EVIDENCE_ATTEMPTS_SQL)
        .bind(super::serialize_json(&keys, "request sessions")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
    if rows.len() != ids.len() {
        return Err(invalid());
    }
    for (row, id) in rows.iter().zip(ids) {
        if ScanSessionId(checked_u64(row, "source_session")?) != *id {
            return Err(invalid());
        }
    }
    Ok(rows)
}

async fn attempt_row(tx: &mut StoreTx<'_>, session: &ScanSession) -> Result<SqliteRow, VoomError> {
    attempt_rows(tx, &[session.id])
        .await?
        .pop()
        .ok_or_else(invalid)
}

// Keep explicit ticket columns so a broken schema fails on fetch.
// Two lease rows prove ambiguity even if the first is the expected one.
pub(super) const DISPATCH_SQL: &str = "SELECT t.id,t.job_id,t.kind,t.state,t.priority,
    t.payload,t.result,t.attempt,t.max_attempts,t.next_eligible_at,t.created_at,
    t.state_changed_at,t.epoch,l.id AS dispatch_lease,l.state AS lease_state,
    l.release_reason,l.released_at
    FROM json_each(?) k LEFT JOIN tickets t ON t.id=k.value
    LEFT JOIN leases l ON l.id IN (
       SELECT id FROM leases WHERE ticket_id=t.id ORDER BY id LIMIT 2)
    ORDER BY k.key";

pub(super) const PRIOR_WALKS_SQL: &str = "SELECT w.*,
        CASE WHEN w.owner_incarnation_id IS NULL OR c.node_id=w.owner_node_id
             THEN 1 ELSE 0 END AS owner_incarnation_valid
    FROM json_each(?) k CROSS JOIN scan_sessions w ON w.id=k.value
    LEFT JOIN node_incarnations c ON c.incarnation_id=w.owner_incarnation_id
    ORDER BY k.key";

async fn check_prior_walks(
    tx: &mut StoreTx<'_>,
    waits: &[(ScanSessionId, ScanRequest)],
) -> Result<(), VoomError> {
    if waits.is_empty() {
        return Ok(());
    }
    let ids = waits
        .iter()
        .map(|(id, _)| i64_from_u64(id.0, "prior walk"))
        .collect::<Result<Vec<_>, _>>()?;
    let walks = sqlx::query(PRIOR_WALKS_SQL)
        .bind(super::serialize_json(&ids, "prior walks")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
    if walks.len() != waits.len() {
        return Err(invalid());
    }
    for ((_, request), row) in waits.iter().zip(&walks) {
        let walk = publication_value(super::row_to_mutation_session(row))?;
        validate_dependency(request, &walk)?;
    }
    Ok(())
}

// The only predecessor allowed by 0067 is attempt one. It has no
// sighting, but its terminal outcome must have authorized the retry.
pub(super) const FIRST_ATTEMPTS_SQL: &str = "SELECT s.*, p.*, g.digest,
        a.ticket_id AS attempt_ticket, a.failed_by_routing,
        t.id AS linked_ticket, l.ticket_id AS lease_ticket,
        CASE WHEN s.owner_incarnation_id IS NULL OR c.node_id=s.owner_node_id
             THEN 1 ELSE 0 END AS owner_incarnation_valid,
        EXISTS(SELECT 1 FROM inventory_groups WHERE session_id=s.id) AS has_groups,
        EXISTS(SELECT 1 FROM scan_observation_batches b WHERE b.scan_session_id=s.id)
        OR EXISTS(SELECT 1 FROM scan_observations d WHERE d.scan_session_id=s.id)
            AS has_ledger,
        EXISTS(SELECT 1 FROM file_locations f WHERE f.retired_by_scan_session_id=s.id)
            AS has_retirements,
        mark.storage_root_id AS watermark_root
    FROM json_each(?) k
    CROSS JOIN scan_request_attempts a ON a.request_id=k.value AND a.attempt=1
    CROSS JOIN scan_sessions s ON s.id=a.session_id
    LEFT JOIN node_incarnations c ON c.incarnation_id=s.owner_incarnation_id
    LEFT JOIN file_locations mark ON mark.id=s.location_high_watermark_id
    LEFT JOIN verification_membership p ON p.session_id=s.id
    LEFT JOIN verification_groups g ON g.inventory_session_id=p.inventory_session_id
        AND g.primary_locator=p.primary_locator
    LEFT JOIN tickets t ON t.id=p.ticket_id
    LEFT JOIN leases l ON l.id=p.lease_id
    ORDER BY k.key";

async fn dispatch_rows(tx: &mut StoreTx<'_>, keys: &[i64]) -> Result<Vec<SqliteRow>, VoomError> {
    let rows = sqlx::query(DISPATCH_SQL)
        .bind(super::serialize_json(&keys, "prior verification tickets")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
    // The left join always returns a row per key. A duplicate lease
    // increases that count even when another ticket has no lease.
    if rows.len() != keys.len() {
        return Err(invalid());
    }
    Ok(rows)
}

struct PriorRetry<'a> {
    request: ScanRequest,
    session: &'a ScanSession,
    pin: &'a super::VerificationPin,
}

async fn check_predecessors(
    tx: &mut StoreTx<'_>,
    retries: &[PriorRetry<'_>],
) -> Result<(), VoomError> {
    if retries.is_empty() {
        return Ok(());
    }
    let ids = retries
        .iter()
        .map(|retry| i64_from_u64(retry.request.request_id.0, "prior request"))
        .collect::<Result<Vec<_>, _>>()?;
    let attempts = sqlx::query(FIRST_ATTEMPTS_SQL)
        .bind(super::serialize_json(&ids, "prior requests")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
    if attempts.len() != retries.len() {
        return Err(invalid());
    }
    let tickets = attempts
        .iter()
        .map(|row| i64_from_u64(checked_u64(row, "attempt_ticket")?, "first ticket"))
        .collect::<Result<Vec<_>, _>>()?;
    let dispatches = dispatch_rows(tx, &tickets).await?;
    for ((retry, row), dispatch) in retries.iter().zip(&attempts).zip(&dispatches) {
        publication_value(validate_predecessor(retry, row, dispatch))?;
    }
    Ok(())
}

fn validate_predecessor(
    retry: &PriorRetry<'_>,
    row: &SqliteRow,
    dispatch: &SqliteRow,
) -> Result<(), VoomError> {
    let first = super::row_to_mutation_session(row)?;
    super::inventory::validate_direct_scope(row, &first)?;
    super::inventory::validate_prior_locations(row, &first)?;
    let pin =
        SqliteScanSessionRepo::decode_verification_pin(Some(row), &first)?.ok_or_else(invalid)?;
    let ticket = row_to_ticket(dispatch)?;
    if ScanRequestId(checked_u64(row, "request_id")?) != retry.request.request_id
        || first.storage_root_id != retry.request.storage_root_id
        || first.scope != retry.request.scope
        || first.idle_timeout_seconds != retry.request.idle_timeout_seconds
        || first.owner_node_id != retry.session.owner_node_id
        || first.root_epoch != retry.session.root_epoch
        || first.id <= retry.pin.inventory_session_id
        || first.id >= retry.session.id
        || first.observation_count != 0
        || checked_u64(row, "has_ledger")? != 0
        || pin.inventory_session_id != retry.pin.inventory_session_id
        || pin.digest != retry.pin.digest
        || ticket.id.0 == 0
        || ticket.id != pin.ticket_id
        || ticket.id != TicketId(checked_u64(row, "attempt_ticket")?)
    {
        return Err(invalid());
    }
    check_ticket(&ticket, &first)?;
    // A first attempt can expire before dispatch. Match the ordinary
    // request reader even when no lease was acquired.
    let leases = if optional_u64_column(dispatch, "dispatch_lease")?.is_some() {
        std::slice::from_ref(dispatch)
    } else {
        &[]
    };
    SqliteScanSessionRepo::check_scan_lease(leases, &ticket, pin.lease_id, false)?;
    validate_outcome(&retry.request, &first, &ticket, row, false).map(|_| ())
}

pub(super) async fn check_prior_dispatches(
    tx: &mut StoreTx<'_>,
    page: &[(ScanSession, super::VerificationPin)],
) -> Result<(), VoomError> {
    let ids: Vec<_> = page.iter().map(|(s, _)| s.id).collect();
    let attempts = attempt_rows(tx, &ids).await?;
    let keys = page
        .iter()
        .map(|(_, pin)| i64_from_u64(pin.ticket_id.0, "prior verification ticket"))
        .collect::<Result<Vec<_>, _>>()?;
    let rows = dispatch_rows(tx, &keys).await?;
    let mut retries = Vec::new();
    let mut waits = Vec::new();
    for (((session, pin), attempt), row) in page.iter().zip(&attempts).zip(&rows) {
        let binding =
            publication_value(decode_evidence_binding(attempt, session))?.ok_or_else(invalid)?;
        binding.check_pin(pin)?;
        let ticket = publication_value(row_to_ticket(row))?;
        if ticket.id != pin.ticket_id {
            return Err(invalid());
        }
        check_publisher_ticket(&ticket, session)?;
        publication_value(SqliteScanSessionRepo::check_scan_lease(
            std::slice::from_ref(row),
            &ticket,
            pin.lease_id,
            true,
        ))?;
        if let Some(mut request) = binding.request {
            // Match the ordinary reader's count before this attempt. Only
            // an empty first attempt can be retried, so a sighting is final.
            let number = checked_u32(attempt, "attempt")?;
            let total = checked_u32(attempt, "attempts")?;
            if number == 2 {
                retries.push(PriorRetry {
                    request: request.clone(),
                    session,
                    pin,
                });
            }
            request.attempts = number.checked_sub(1).ok_or_else(invalid)?;
            publication_value(validate_outcome(
                &request,
                session,
                &ticket,
                attempt,
                number == total,
            ))?;
            if let Some(walk) = request.waiting_for_session_id {
                request.scan_session_id = Some(session.id);
                waits.push((walk, request));
            }
        }
    }
    check_predecessors(tx, &retries).await?;
    check_prior_walks(tx, &waits).await
}

struct EvidenceBinding {
    ticket_id: TicketId,
    lease: Option<LeaseId>,
    pinned: bool,
    request: Option<ScanRequest>,
}

impl EvidenceBinding {
    fn check_pin(&self, pin: &super::VerificationPin) -> Result<(), VoomError> {
        if !self.pinned
            || pin.ticket_id != self.ticket_id
            || self
                .request
                .as_ref()
                .is_some_and(|r| Some(pin.inventory_session_id) != r.expected_inventory_id)
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn check_publisher_ticket(ticket: &Ticket, session: &ScanSession) -> Result<(), VoomError> {
    publication_value(check_ticket(ticket, session))?;
    if session.started_at.is_some() && ticket.attempt != 1 {
        return Err(invalid());
    }
    Ok(())
}

fn decode_evidence_binding(
    row: &SqliteRow,
    session: &ScanSession,
) -> Result<Option<EvidenceBinding>, VoomError> {
    super::inventory::validate_direct_scope(row, session)?;
    let id = optional_u64_column(row, "request_id")?.map(ScanRequestId);
    if id != optional_u64_column(row, "parent")?.map(ScanRequestId)
        || voom_core::NodeId(checked_u64(row, "root_owner")?) != session.owner_node_id
        || session.root_epoch > checked_u64(row, "current_epoch")?
    {
        return Err(invalid());
    }
    let lease = optional_u64_column(row, "scoped_lease_id")?.map(LeaseId);
    if session.scope == ScanScope::Inventory
        && lease.is_none()
        && checked_u64(row, "has_groups")? != 0
    {
        return Err(VoomError::database("unbound inventory has groups"));
    }
    let (attempt, request) = if let Some(id) = id {
        let request = decode_request(row)?;
        let attempts = checked_u32(row, "attempts")?;
        let number = checked_u32(row, "attempt")?;
        validate_count(&request, attempts)?;
        if request.request_id != id
            || request.storage_root_id != session.storage_root_id
            || request.scope != session.scope
            || request.idle_timeout_seconds != session.idle_timeout_seconds
            || checked_u32(row, "linked_sessions")? != attempts
            || !(1..=attempts).contains(&number)
        {
            return Err(invalid());
        }
        let ticket_id = TicketId(checked_u64(row, "ticket_id")?);
        (Some(ticket_id), Some(request))
    } else {
        (None, None)
    };

    // Direct inventories have leases without attempts. Verification pins
    // also predate requests (0066). Look for all three even on a walk:
    // the pin's foreign key alone cannot enforce its session scope.
    let scoped = lease
        .map(|_| checked_u64(row, "lease_ticket").map(TicketId))
        .transpose()?;
    let pinned = optional_u64_column(row, "pin_ticket")?.map(TicketId);
    let Some(ticket_id) = attempt.or(scoped).or(pinned) else {
        return Ok(None);
    };
    if ticket_id.0 == 0
        || scoped.is_some_and(|id| id != ticket_id)
        || pinned.is_some_and(|id| id != ticket_id)
    {
        return Err(invalid());
    }
    Ok(Some(EvidenceBinding {
        ticket_id,
        lease,
        pinned: pinned.is_some(),
        request,
    }))
}

// Proof may outlive the attempt, its lease and its root epoch. The root owner
// is fixed, and a linked attempt still identifies the only permitted ticket.
// Keep this indexed lookup independent of the full request history reader.
pub(super) async fn check_evidence_binding(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
) -> Result<Option<super::VerificationPin>, VoomError> {
    let row = attempt_row(tx, session).await?;
    let Some(binding) = publication_value(decode_evidence_binding(&row, session))? else {
        return Ok(None);
    };
    let row = ticket_row_in_tx(tx, binding.ticket_id)
        .await?
        .ok_or_else(invalid)?;
    let ticket = publication_value(row_to_ticket(&row))?;
    check_publisher_ticket(&ticket, session)?;
    if binding.lease.is_some()
        != (session.scope == ScanScope::Inventory && session.started_at.is_some())
    {
        return Err(invalid());
    }
    let pin = if binding.pinned || matches!(session.scope, ScanScope::Verify(_)) {
        let row = SqliteScanSessionRepo::verification_pin_row_in_tx(tx, session).await?;
        let pin = publication_value(SqliteScanSessionRepo::decode_verification_pin(
            row.as_ref(),
            session,
        ))?
        .ok_or_else(invalid)?;
        binding.check_pin(&pin)?;
        Some(pin)
    } else {
        None
    };
    let bound = pin.as_ref().and_then(|pin| pin.lease_id).or(binding.lease);
    // A linked full publisher must have dispatched despite lacking a scoped ID.
    SqliteScanSessionRepo::held_scan_lease_in_tx(tx, &ticket, bound, session.started_at.is_some())
        .await?;
    Ok(pin)
}

impl SqliteScanSessionRepo {
    /// Check linkage without rescanning a traversal's observation ledger
    /// on every batch. The session may have just reached its terminal state,
    /// while the request must still name this attempt as admitted.
    pub async fn admitted_attempt_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
    ) -> Result<Option<AdmittedScanAttempt>, VoomError> {
        let row = attempt_row(tx, session).await?;
        let id = optional_u64_column(&row, "request_id")?.map(ScanRequestId);
        if id != optional_u64_column(&row, "parent")?.map(ScanRequestId) {
            return Err(invalid());
        }
        let Some(request_id) = id else {
            return Ok(None);
        };
        let request = decode_request(&row)?;
        let number = checked_u32(&row, "attempt")?;
        validate_count(&request, number)?;
        let inventory_lease = optional_u64_column(&row, "scoped_lease_id")?.map(LeaseId);
        // A broken inventory binding must not consume a start or batch replay key.
        if inventory_lease.is_some()
            != (session.scope == ScanScope::Inventory && session.started_at.is_some())
        {
            return Err(invalid());
        }
        if request.status != Status::Admitted
            || request.request_id != request_id
            || checked_u32(&row, "failed_by_routing")? != 0
            || checked_u32(&row, "linked_sessions")? != number
            || checked_u32(&row, "attempts")? != number
            || request.storage_root_id != session.storage_root_id
            || request.scope != session.scope
            || request.idle_timeout_seconds != session.idle_timeout_seconds
        {
            return Err(invalid());
        }
        let ticket = SqliteTicketRepo::new(StorePool::wrap(&self.pool))
            .get_in_tx(tx, TicketId(checked_u64(&row, "ticket_id")?))
            .await?
            .ok_or_else(invalid)?;
        check_ticket(&ticket, session)?;
        let bound = if matches!(session.scope, ScanScope::Verify(_)) {
            Self::verification_pin_in_tx(tx, session)
                .await?
                .ok_or_else(invalid)?
                .lease_id
        } else {
            inventory_lease
        };
        let held_lease = Self::held_scan_lease_in_tx(tx, &ticket, bound, false).await?;
        Ok(Some(AdmittedScanAttempt {
            request_id,
            number,
            ticket,
            held_lease,
        }))
    }

    pub async fn record_routing_failure_in_tx(
        tx: &mut StoreTx<'_>,
        session: ScanSessionId,
        ticket: TicketId,
    ) -> Result<(), VoomError> {
        let changed = sqlx::query(
            "UPDATE scan_request_attempts SET failed_by_routing=1
             WHERE session_id=? AND ticket_id=? AND failed_by_routing=0",
        )
        .bind(i64_from_u64(session.0, "failed session")?)
        .bind(i64_from_u64(ticket.0, "failed routing ticket")?)
        .execute(tx.raw_conn())
        .await
        .map_err(database)?
        .rows_affected();
        if changed != 1 {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct NewScanRequest {
    pub root: StorageRootId,
    pub scope: ScanScope,
    pub entry: Option<InventoryEntryId>,
    pub revision: Option<ScanSessionId>,
    pub walk: Option<ScanSessionId>,
    pub idle: u32,
}
fn optional(id: Option<ScanSessionId>) -> Result<Option<i64>, VoomError> {
    id.map(|v| i64_from_u64(v.0, "scan request session"))
        .transpose()
}

impl SqliteScanSessionRepo {
    /// Caller holds the writer reservation through admission. Return whether
    /// a new request was inserted, so a duplicate emits no second fact.
    pub async fn enqueue_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &NewScanRequest,
    ) -> Result<(ScanRequest, bool), VoomError> {
        let root = i64_from_u64(input.root.0, "scan request root")?;
        let entry = input
            .entry
            .map(|id| i64_from_u64(id.0, "scan request entry"))
            .transpose()?;
        let revision = optional(input.revision)?;
        let walk = optional(input.walk)?;
        if let Some(entry) = entry {
            let existing: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM scan_requests WHERE storage_root_id=? AND entry_id=?
                 AND scope='verify' AND coalesce(revision_id,walk_id)=?
                 AND status IN ('waiting','retry','admitted')",
            )
            .bind(root)
            .bind(entry)
            .bind(revision.or(walk))
            .fetch_optional(tx.raw_conn())
            .await
            .map_err(database)?;
            if let Some(id) = existing {
                let id = ScanRequestId(super::u64_from_i64(id, "scan request id")?);
                return Ok((self.request_in_tx(tx, id).await?, false));
            }
        }
        let id = sqlx::query(
            "INSERT INTO scan_requests(storage_root_id,scope,entry_id,revision_id,
             walk_id,idle_timeout_seconds,status) VALUES(?,?,?,?,?,?,'waiting') RETURNING id",
        )
        .bind(root)
        .bind(input.scope.as_str())
        .bind(entry)
        .bind(revision)
        .bind(walk)
        .bind(input.idle)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(database)?;
        Ok((
            self.request_in_tx(tx, ScanRequestId(checked_u64(&id, "id")?))
                .await?,
            true,
        ))
    }

    pub async fn request_heads_in_tx(
        tx: &mut StoreTx<'_>,
    ) -> Result<Vec<StorageRootId>, VoomError> {
        let rows = sqlx::query(
            "SELECT DISTINCT storage_root_id FROM scan_requests r
             WHERE status IN ('waiting','retry') AND NOT EXISTS (
                SELECT 1 FROM scan_sessions s WHERE s.storage_root_id=r.storage_root_id
                AND s.status IN ('requested','running'))
             ORDER BY storage_root_id",
        )
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
        rows.iter()
            .map(|r| checked_u64(r, "storage_root_id").map(StorageRootId))
            .collect()
    }

    pub async fn next_request_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<Option<ScanRequest>, VoomError> {
        let row = sqlx::query(
            "SELECT id FROM scan_requests WHERE storage_root_id=? AND status IN ('waiting','retry')
             ORDER BY scope='verify', id LIMIT 1",
        )
        .bind(i64_from_u64(root.0, "scan request root")?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(database)?;
        let Some(row) = row else { return Ok(None) };
        self.request_in_tx(tx, ScanRequestId(checked_u64(&row, "id")?))
            .await
            .map(Some)
    }

    /// Preserve a failed dependency even if another traversal starts
    /// before recovery visits the waiting item. Without a saved revision
    /// the original full walk itself keys the request until it ends.
    pub async fn wait_for_walk_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
    ) -> Result<(), VoomError> {
        let rows = sqlx::query(
            "SELECT id FROM scan_requests WHERE storage_root_id=? AND scope='verify'
             AND status IN ('waiting','retry') ORDER BY id",
        )
        .bind(i64_from_u64(session.storage_root_id.0, "walk root")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
        for row in rows {
            self.request_in_tx(tx, ScanRequestId(checked_u64(&row, "id")?))
                .await?;
        }
        sqlx::query(
            "UPDATE scan_requests SET walk_id=? WHERE storage_root_id=? AND scope='verify'
            AND revision_id IS NOT NULL AND status IN ('waiting','retry')
            AND (walk_id IS NULL OR
              EXISTS(SELECT 1 FROM scan_sessions WHERE id=walk_id AND status='succeeded'))",
        )
        .bind(i64_from_u64(session.id.0, "blocking walk")?)
        .bind(i64_from_u64(session.storage_root_id.0, "walk root")?)
        .execute(tx.raw_conn())
        .await
        .map_err(database)?;
        Ok(())
    }

    pub async fn link_request_in_tx(
        tx: &mut StoreTx<'_>,
        request: &ScanRequest,
        session: ScanSessionId,
        ticket: TicketId,
    ) -> Result<(), VoomError> {
        let request_id = i64_from_u64(request.request_id.0, "request")?;
        let session_id = i64_from_u64(session.0, "request session")?;
        let changed =
            sqlx::query("UPDATE scan_sessions SET request_id=? WHERE id=? AND request_id IS NULL")
                .bind(request_id)
                .bind(session_id)
                .execute(tx.raw_conn())
                .await
                .map_err(database)?
                .rows_affected();
        if changed != 1 {
            return Err(invalid());
        }
        sqlx::query(
            "INSERT INTO scan_request_attempts(request_id,attempt,session_id,ticket_id)
             VALUES(?,?,?,?)",
        )
        .bind(request_id)
        .bind(request.attempts + 1)
        .bind(session_id)
        .bind(i64_from_u64(ticket.0, "request ticket")?)
        .execute(tx.raw_conn())
        .await
        .map_err(database)?;
        Ok(())
    }

    pub async fn set_request_status_in_tx(
        tx: &mut StoreTx<'_>,
        id: ScanRequestId,
        status: Status,
        reason: Option<&str>,
    ) -> Result<(), VoomError> {
        let changed = sqlx::query(
            "UPDATE scan_requests SET status=?,reason=?
             WHERE id=? AND status IN ('waiting','admitted','retry')",
        )
        .bind(status.as_str())
        .bind(reason)
        .bind(i64_from_u64(id.0, "scan request")?)
        .execute(tx.raw_conn())
        .await
        .map_err(database)?
        .rows_affected();
        if changed != 1 {
            return Err(invalid());
        }
        Ok(())
    }

    // A one-attempt ticket can have only one lease, even after settlement.
    // Read at most two rows to distinguish a unique link from ambiguity.
    async fn held_scan_lease_in_tx(
        tx: &mut StoreTx<'_>,
        ticket: &Ticket,
        bound: Option<LeaseId>,
        dispatched: bool,
    ) -> Result<Option<LeaseId>, VoomError> {
        let rows = sqlx::query(
            "SELECT id AS dispatch_lease,state AS lease_state,release_reason,released_at FROM leases
             WHERE ticket_id=? ORDER BY id LIMIT 2",
        )
        .bind(i64_from_u64(ticket.id.0, "request ticket")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(database)?;
        let held = Self::check_scan_lease(&rows, ticket, bound, dispatched);
        if dispatched {
            publication_value(held)
        } else {
            held
        }
    }

    fn check_scan_lease(
        rows: &[SqliteRow],
        ticket: &Ticket,
        bound: Option<LeaseId>,
        dispatched: bool,
    ) -> Result<Option<LeaseId>, VoomError> {
        let held = match rows {
            [] if bound.is_none() && !dispatched => None,
            [row] if ticket.state != TicketState::Ready => {
                let id = LeaseId(checked_u64(row, "dispatch_lease")?);
                if id.0 == 0 || bound.is_some_and(|lease| lease != id) {
                    return Err(invalid());
                }
                let state = LeaseState::parse(&string_column(row, "lease_state")?)?;
                if dispatched {
                    check_publisher_settlement(row, ticket, state)?;
                }
                (state == LeaseState::Held).then_some(id)
            }
            _ => return Err(invalid()),
        };
        if held.is_some() != (ticket.state == TicketState::Leased) {
            return Err(invalid());
        }
        Ok(held)
    }
}

// A single dispatch exhausts the ticket. The lease writers record the
// reason and ticket transition at the same instant in one transaction.
fn check_publisher_settlement(
    row: &SqliteRow,
    ticket: &Ticket,
    state: LeaseState,
) -> Result<(), VoomError> {
    let expected = match (ticket.state, state) {
        (TicketState::Leased, LeaseState::Held) => None,
        (TicketState::Succeeded, LeaseState::Released) => Some(ReleaseReason::Released),
        (TicketState::Failed, LeaseState::Released) => Some(ReleaseReason::FailedTerminal),
        (TicketState::Failed, LeaseState::Expired) => Some(ReleaseReason::IssuerLost),
        (TicketState::Failed, LeaseState::ForceReleased) => Some(ReleaseReason::ForceReleased),
        _ => return Err(invalid()),
    };
    let reason: Option<&str> = row.try_get("release_reason").map_err(database)?;
    if reason != expected.map(ReleaseReason::as_str)
        || super::optional_timestamp_column(row, "released_at")?
            != expected.map(|_| ticket.state_changed_at)
    {
        return Err(invalid());
    }
    Ok(())
}
