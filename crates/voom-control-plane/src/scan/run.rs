//! `request_scan_run`: mint one durable scan session plus its ready
//! `scan_library` ticket (ADR 0077).
//!
//! The control plane never touches the root's bytes here: it fail-closes on
//! effective-root availability, requests the session against the root's owner
//! node and current epoch, and creates exactly one ready namespaced
//! `scan_library` ticket whose payload carries the session id and the canonical
//! whole-root read declaration. The owner node's agent acquires the ticket and
//! drives the session from there.

use serde_json::json;
use voom_core::{InventoryEntryId, ScanPatterns, ScanScope, ScanSessionStatus};
use voom_core::{ScanRequestId, ScanRequestStatus as Status};
use voom_store::repo::scan::sessions::{InventoryEntry, SqliteScanSessionRepo, group_digest};
use voom_store::repo::scan::sessions::{NewScanRequest, ScanRequest};

use voom_core::{
    LibraryId, OperationKind, ScanSessionId, StorageRootId, TicketId, TicketOperation, VoomError,
    WORKFLOW_OPERATION_NAMESPACE,
};
use voom_store::repo::execution::leases::{Lease, LeaseState};
use voom_store::repo::execution::tickets::{NewTicket, Ticket, TicketState};
use voom_store::repo::execution::workers::Worker;
use voom_store::repo::library::library_roots::LibraryRoot;
use voom_store::repo::scan::sessions::NewScanSession;

use voom_store::repo::library::library_roots::RootAvailabilityReason;

use super::sessions::{append_lifecycle_event, progress_deadline, validate_idle_timeout};

use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::cases::execution::remote_execution::is_remote_replayable_error;
use crate::workflow::execution::timing::EffectiveTiming;
use crate::workflow::plan::access_declaration::{TicketStorageSource, declaration_for};
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;
use voom_store::tx::begin_read_then_write;

enum Selection {
    Full(StorageRootId),
    Inventory(StorageRootId),
    Verify(InventoryEntryId),
}

/// Ticket-kind suffix for scan runs. The ticket kind itself MUST be the
/// namespaced form `{WORKFLOW_OPERATION_NAMESPACE}.scan_library`:
/// `WorkflowTicketPayload::parse_ticket` accepts only namespaced kinds, and a
/// bare `scan_library` kind would silently degrade acquire gating to
/// `NoDeclaration`.
pub(crate) const SCAN_RUN_TICKET_KIND: &str = "scan_library";

/// One requested run: the durable session plus its ready routing ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRunRequested {
    pub request_id: Option<ScanRequestId>,
    pub status: Status,
    pub scan_session_id: ScanSessionId,
    pub ticket_id: TicketId,
    pub membership_session_id: Option<ScanSessionId>,
}

/// Outcome of `request_scan_run`. `Blocked` means nothing was created because
/// the root (or its library) is not available.
#[derive(Debug)]
pub enum ScanRunOutcome {
    Requested(ScanRunRequested),
    Queued(ScanRequest),
    Blocked(RootScanBlocked),
}

impl ScanRunRequested {
    fn from_admitted(request: &ScanRequest) -> Result<Self, VoomError> {
        Ok(Self {
            request_id: Some(request.request_id),
            status: request.status,
            scan_session_id: request
                .scan_session_id
                .ok_or_else(|| VoomError::database("missing request session"))?,
            ticket_id: request
                .ticket_id
                .ok_or_else(|| VoomError::database("missing request ticket"))?,
            membership_session_id: request.membership_session_id,
        })
    }
}

impl ControlPlane {
    /// Request a scan run for a storage root: fail-closed on availability,
    /// then session + ready ticket in one transaction.
    ///
    /// # Errors
    /// Returns `NOT_FOUND` for a missing root and propagates store or payload
    /// encoding errors; a duplicate active session conflicts without a ticket.
    pub async fn request_scan_run(
        &self,
        storage_root_id: StorageRootId,
        idle_timeout_seconds: u32,
    ) -> Result<ScanRunOutcome, VoomError> {
        self.request_selected_scan(Selection::Full(storage_root_id), idle_timeout_seconds)
            .await
    }

    pub async fn request_inventory(
        &self,
        root: StorageRootId,
        idle: u32,
    ) -> Result<ScanRunOutcome, VoomError> {
        self.request_selected_scan(Selection::Inventory(root), idle)
            .await
    }

    pub async fn request_inventory_verification(
        &self,
        id: InventoryEntryId,
        idle: u32,
    ) -> Result<ScanRunOutcome, VoomError> {
        self.request_selected_scan(Selection::Verify(id), idle)
            .await
    }

    pub async fn inventory_page(
        &self,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        limit: u32,
    ) -> Result<Vec<InventoryEntry>, VoomError> {
        self.scan_session_repo()
            .inventory_page(root, after, limit)
            .await
    }

    /// Compare the entire canonical routing declaration with the session and
    /// the active root, including the provider, scope and extension policy.
    pub(super) async fn require_scan_lease_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        session: &super::ScanSession,
        incarnation: voom_core::NodeIncarnationId,
        starting: Option<voom_core::LeaseId>,
        now: time::OffsetDateTime,
    ) -> Result<Option<voom_core::InventoryGroup>, VoomError> {
        let repo = self.scan_session_repo();
        if session.scope == ScanScope::Full {
            self.require_full_scan_authority_in_tx(tx, session, incarnation, starting, now)
                .await?;
            return Ok(None);
        }
        let linked_ticket = if matches!(session.scope, ScanScope::Verify(_)) {
            repo.request_for_session_in_tx(tx, session.id)
                .await?
                .and_then(|r| r.ticket_id)
        } else {
            repo.admitted_attempt_in_tx(tx, session)
                .await?
                .map(|a| a.ticket.id)
        };
        let pin = SqliteScanSessionRepo::verification_pin_in_tx(tx, session).await?;
        if matches!(session.scope, ScanScope::Verify(_)) && pin.is_none() {
            return Err(VoomError::Conflict(
                "verification requires a completed inventory binding".to_owned(),
            ));
        }
        let bound = match &pin {
            Some(pin) => pin.lease_id,
            None => repo.inventory_lease_in_tx(tx, session).await?,
        };
        let ((ScanSessionStatus::Requested, Some(lease_id), None)
        | (ScanSessionStatus::Running, None, Some(lease_id))) = (session.status, starting, bound)
        else {
            return Err(owner_conflict());
        };
        let (lease, worker) = self
            .scan_lease_worker_in_tx(tx, lease_id)
            .await?
            .ok_or_else(owner_conflict)?;
        let ticket_id = lease.ticket_id;
        let ticket = self
            .tickets()
            .get_in_tx(tx, ticket_id)
            .await?
            .ok_or_else(|| VoomError::database("scan lease references missing ticket"))?;
        self.validate_scan_ticket_in_tx(tx, session, &ticket, starting.is_some())
            .await?;
        if linked_ticket.is_some_and(|id| id != ticket_id) {
            return Err(if starting.is_some() {
                owner_conflict()
            } else {
                VoomError::database("bound lease differs from request ticket")
            });
        }
        let group = if let Some(pin) = &pin {
            if ticket_id != pin.ticket_id {
                return Err(VoomError::database(
                    "verification ticket differs from the pin",
                ));
            }
            let (group, _) = repo
                .pinned_group_in_tx(tx, session, pin.inventory_session_id)
                .await?;
            if group_digest(pin.inventory_session_id, &group)? != pin.digest {
                return Err(VoomError::database("pinned inventory member facts changed"));
            }
            Some(group)
        } else {
            None
        };
        if ticket.state != TicketState::Leased
            || !active_owner(&lease, &worker, session, incarnation, now)
        {
            return Err(owner_conflict());
        }
        if starting.is_some() {
            if pin.is_some() {
                SqliteScanSessionRepo::bind_verification_lease_in_tx(tx, session.id, lease_id)
                    .await?;
            } else {
                repo.bind_inventory_lease_in_tx(tx, session.id, lease_id)
                    .await?;
            }
        }
        Ok(group)
    }

    async fn require_full_scan_authority_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        session: &super::ScanSession,
        incarnation: voom_core::NodeIncarnationId,
        starting: Option<voom_core::LeaseId>,
        now: time::OffsetDateTime,
    ) -> Result<(), VoomError> {
        let linked = self
            .scan_session_repo()
            .admitted_attempt_in_tx(tx, session)
            .await?;
        if let Some(attempt) = &linked {
            self.validate_scan_ticket_in_tx(tx, session, &attempt.ticket, false)
                .await?;
        }
        // Detect a contradictory stored pin before classifying a missing lease.
        SqliteScanSessionRepo::verification_pin_in_tx(tx, session).await?;
        if starting.is_some() {
            return Err(VoomError::Conflict(
                "unexpected scoped scan lease".to_owned(),
            ));
        }
        let Some(attempt) = linked else {
            // Manual and legacy full sessions have no request link.
            return Ok(());
        };
        // The full walk wire format carries no scoped lease. The linked
        // single-attempt ticket identifies its only possible owner lease.
        let id = attempt.held_lease.ok_or_else(owner_conflict)?;
        let (lease, worker) = self
            .scan_lease_worker_in_tx(tx, id)
            .await?
            .ok_or_else(|| VoomError::database("missing linked full scan lease"))?;
        if lease.ticket_id != attempt.ticket.id {
            return Err(VoomError::database(
                "full scan lease differs from request ticket",
            ));
        }
        if !active_owner(&lease, &worker, session, incarnation, now) {
            return Err(owner_conflict());
        }
        Ok(())
    }

    async fn scan_lease_worker_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        id: voom_core::LeaseId,
    ) -> Result<Option<(Lease, Worker)>, VoomError> {
        let Some(lease) = self.leases().get_in_tx(tx, id).await? else {
            return Ok(None);
        };
        let worker = self
            .workers()
            .get_in_tx(tx, lease.worker_id)
            .await?
            .ok_or_else(|| VoomError::database("scan lease references missing worker"))?;
        Ok(Some((lease, worker)))
    }

    async fn validate_scan_ticket_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        session: &super::ScanSession,
        ticket: &Ticket,
        proposed: bool,
    ) -> Result<(), VoomError> {
        let effective = self
            .libraries()
            .effective_library_root_in_tx(tx, session.storage_root_id)
            .await?
            .ok_or_else(|| VoomError::database("missing storage root for scoped scan"))?;
        validate_scan_ticket(ticket, session, &effective.root, proposed)
    }

    async fn create_scan_ticket_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        session: &super::ScanSession,
        root: &LibraryRoot,
        now: time::OffsetDateTime,
    ) -> Result<Ticket, VoomError> {
        let kind = TicketOperation::new(format!(
            "{WORKFLOW_OPERATION_NAMESPACE}{SCAN_RUN_TICKET_KIND}"
        ))?;
        let payload = scan_run_ticket_payload(
            session,
            session.owner_node_id,
            session.storage_root_id,
            session.idle_timeout_seconds,
            root.provider_locator.as_str(),
            root.extension_allowlist.as_slice(),
            &scan_patterns(root)?,
        )?;
        self.create_ticket_in_tx(
            tx,
            NewTicket {
                job_id: None,
                kind,
                priority: 0,
                payload,
                max_attempts: 1,
                created_at: now,
            },
        )
        .await
    }

    async fn request_selected_scan(
        &self,
        selection: Selection,
        idle_timeout_seconds: u32,
    ) -> Result<ScanRunOutcome, VoomError> {
        validate_idle_timeout(idle_timeout_seconds)?;
        let mut tx = begin_read_then_write(&self.pool, "run: request_scan_run").await?;
        let repo = self.scan_session_repo();
        let now = self.clock().now();
        let expired = repo.stale_expired_in_tx(&mut tx, now).await?;
        for session in &expired {
            append_lifecycle_event(self, &mut tx, session, now).await?;
        }
        let input = self
            .resolve_selection_in_tx(&mut tx, selection, idle_timeout_seconds)
            .await?;
        let storage_root_id = input.root;
        let effective = self
            .libraries()
            .effective_library_root_in_tx(&mut tx, storage_root_id)
            .await?;
        let Some(effective) = effective else {
            commit_tx(tx).await?;
            return Err(VoomError::NotFound(format!(
                "library root {storage_root_id} not found"
            )));
        };
        if let Some(reason) = RootBlockReason::from_availability(effective.reason) {
            commit_tx(tx).await?;
            return Ok(ScanRunOutcome::Blocked(RootScanBlocked {
                library_id: effective.root.library_id,
                storage_root_id,
                reason,
                provider_locator: effective.root.provider_locator.as_str().to_owned(),
            }));
        }
        let active = repo.active_for_root_in_tx(&mut tx, storage_root_id).await?;
        let prior = repo.next_request_in_tx(&mut tx, storage_root_id).await?;
        let walk = input.entry.is_none();
        if walk
            && (active
                .as_ref()
                .is_some_and(|s| !matches!(s.scope, ScanScope::Verify(_)))
                || prior.as_ref().is_some_and(|item| item.entry_id.is_none()))
        {
            commit_tx(tx).await?;
            return Err(VoomError::Conflict(format!(
                "scan already active or queued for root {storage_root_id}"
            )));
        }
        // Preserve direct walk admission and its existing response. Only
        // traversals behind verification need an independent request.
        let outcome = if walk && active.is_none() {
            let mut admission =
                voom_store::tx::begin_savepoint(&mut tx, "direct walk admission").await?;
            match self
                .admit_scan_in_tx(&mut admission, &effective.root, &input, None, now)
                .await
            {
                Ok(run) => {
                    commit_tx(admission).await?;
                    ScanRunOutcome::Requested(run)
                }
                Err(error) if is_remote_replayable_error(&error) => {
                    admission
                        .rollback()
                        .await
                        .map_err(|e| VoomError::database_context("rollback direct walk", e))?;
                    commit_tx(tx).await?;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        } else {
            let (mut request, new) = repo.enqueue_in_tx(&mut tx, &input).await?;
            let configured = !walk
                && SqliteScanSessionRepo::limits_in_tx(&mut tx, storage_root_id)
                    .await?
                    .is_some();
            if configured {
                SqliteScanSessionRepo::set_priority_in_tx(&mut tx, &request, false).await?;
                request.background = false;
            }
            if new {
                self.append_request_event_in_tx(&mut tx, &request, now)
                    .await?;
            }
            if matches!(request.status, Status::Admitted | Status::Running) {
                ScanRunOutcome::Requested(ScanRunRequested::from_admitted(&request)?)
            } else if configured || active.is_some() || prior.is_some() || !new {
                ScanRunOutcome::Queued(request)
            } else {
                ScanRunOutcome::Requested(
                    self.admit_scan_in_tx(&mut tx, &effective.root, &input, Some(&request), now)
                        .await?,
                )
            }
        };
        commit_tx(tx).await?;
        Ok(outcome)
    }

    async fn resolve_selection_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        selection: Selection,
        idle: u32,
    ) -> Result<NewScanRequest, VoomError> {
        let (root, scope, entry, revision, walk) = match selection {
            Selection::Full(root) => (root, ScanScope::Full, None, None, None),
            Selection::Inventory(root) => (root, ScanScope::Inventory, None, None, None),
            Selection::Verify(id) => {
                let (item, historical) =
                    SqliteScanSessionRepo::inventory_selection_in_tx(tx, id).await?;
                let root = item.storage_root_id;
                let active = self
                    .scan_session_repo()
                    .active_for_root_in_tx(tx, root)
                    .await?;
                let walk = active.filter(|s| !matches!(s.scope, ScanScope::Verify(_)));
                let revision = match walk.as_ref().map(|s| &s.scope) {
                    Some(ScanScope::Inventory) => walk.as_ref().map(|s| s.id),
                    Some(ScanScope::Full) => historical,
                    _ => item.membership_session_id,
                };
                if item.stale_root || item.missing || (walk.is_none() && revision.is_none()) {
                    return Err(VoomError::Conflict(format!(
                        "inventory entry {id} is missing, stale or has no current group. Run scan --root {root} --inventory-only and inventory list --root {root}"
                    )));
                }
                (
                    root,
                    ScanScope::Verify(item.provider_relative_locator),
                    Some(id),
                    revision,
                    walk.map(|s| s.id),
                )
            }
        };
        Ok(NewScanRequest {
            root,
            scope,
            entry,
            revision,
            walk,
            idle,
        })
    }

    pub(super) async fn admit_scan_in_tx(
        &self,
        tx: &mut voom_store::StoreTx<'_>,
        root: &LibraryRoot,
        input: &NewScanRequest,
        request: Option<&ScanRequest>,
        now: time::OffsetDateTime,
    ) -> Result<ScanRunRequested, VoomError> {
        let storage_root_id = root.id;
        let idle_timeout_seconds = input.idle;
        let owner_node_id = root.owner_node_id.ok_or_else(|| {
            VoomError::database(format!(
                "available storage root {storage_root_id} has no owner"
            ))
        })?;
        let session = self
            .scan_session_repo()
            .insert_scoped_in_tx(
                tx,
                NewScanSession {
                    storage_root_id,
                    root_epoch: root.root_epoch,
                    owner_node_id,
                    idle_timeout_seconds,
                    progress_deadline_at: progress_deadline(now, idle_timeout_seconds)?,
                    requested_at: now,
                },
                &input.scope,
            )
            .await?;
        let ticket = self
            .create_scan_ticket_in_tx(tx, &session, root, now)
            .await?;
        if let Some(revision) = input.revision {
            let repo = self.scan_session_repo();
            let (group, last_sighting) = repo.pinned_group_in_tx(tx, &session, revision).await?;
            repo.pin_membership_in_tx(
                tx,
                &session,
                revision,
                last_sighting,
                ticket.id,
                &group_digest(revision, &group)?,
            )
            .await?;
        }
        self.mark_ready_if_unblocked_in_tx(tx, ticket.id, now)
            .await?;
        append_lifecycle_event(self, tx, &session, now).await?;
        if let Some(request) = request {
            SqliteScanSessionRepo::link_request_in_tx(tx, request, session.id, ticket.id).await?;
            self.change_request_in_tx(tx, request.request_id, Status::Admitted, None, now)
                .await?;
        }
        Ok(ScanRunRequested {
            request_id: request.map(|r| r.request_id),
            status: Status::Admitted,
            scan_session_id: session.id,
            ticket_id: ticket.id,
            membership_session_id: input.revision,
        })
    }
}
/// Why a root scan was refused, plus the identifiers an operator needs.
#[derive(Debug)]
pub struct RootScanBlocked {
    pub library_id: LibraryId,
    pub storage_root_id: StorageRootId,
    pub reason: RootBlockReason,
    pub provider_locator: String,
}

/// The disabled resource that blocked the scan request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootBlockReason {
    LibraryDisabled,
    RootDisabled,
    RootUnassigned,
    RootNotActive,
    OwnerRegistered,
    OwnerStale,
    OwnerRetired,
    LocalNodeUnconfigured,
    OwnerNotLocal,
}

impl RootBlockReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RootDisabled => "root_disabled",
            Self::LibraryDisabled => "library_disabled",
            Self::RootUnassigned => "root_unassigned",
            Self::RootNotActive => "root_not_active",
            Self::OwnerRegistered => "owner_registered",
            Self::OwnerStale => "owner_stale",
            Self::OwnerRetired => "owner_retired",
            Self::LocalNodeUnconfigured => "local_node_unconfigured",
            Self::OwnerNotLocal => "owner_not_local",
        }
    }

    pub(crate) fn from_availability(reason: RootAvailabilityReason) -> Option<Self> {
        match reason {
            RootAvailabilityReason::Available => None,
            RootAvailabilityReason::LibraryDisabled => Some(Self::LibraryDisabled),
            RootAvailabilityReason::RootDisabled => Some(Self::RootDisabled),
            RootAvailabilityReason::RootUnassigned => Some(Self::RootUnassigned),
            RootAvailabilityReason::RootNotActive => Some(Self::RootNotActive),
            RootAvailabilityReason::OwnerRegistered => Some(Self::OwnerRegistered),
            RootAvailabilityReason::OwnerStale => Some(Self::OwnerStale),
            RootAvailabilityReason::OwnerRetired => Some(Self::OwnerRetired),
        }
    }
}

fn owner_conflict() -> VoomError {
    VoomError::Conflict("scan requires its active owner lease".to_owned())
}

fn active_owner(
    lease: &Lease,
    worker: &Worker,
    session: &super::ScanSession,
    incarnation: voom_core::NodeIncarnationId,
    now: time::OffsetDateTime,
) -> bool {
    lease.state == LeaseState::Held
        && lease.expires_at > now
        && worker.node_id == Some(session.owner_node_id)
        && worker.node_incarnation_id == Some(incarnation)
}

fn validate_scan_ticket(
    ticket: &Ticket,
    session: &super::ScanSession,
    root: &LibraryRoot,
    proposed: bool,
) -> Result<(), VoomError> {
    // A caller can propose a different lease. A stored binding cannot point elsewhere.
    let wrong_ticket = || {
        if proposed {
            VoomError::Conflict("lease does not belong to this scan".to_owned())
        } else {
            VoomError::database("bound scan lease references a different ticket")
        }
    };
    if ticket.kind.as_str() != format!("{WORKFLOW_OPERATION_NAMESPACE}{SCAN_RUN_TICKET_KIND}") {
        return Err(wrong_ticket());
    }
    let payload = WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone())
        .map_err(|e| VoomError::database_context("scoped scan ticket", e))?;
    if payload.workflow_id != "scan-run" {
        return Err(wrong_ticket());
    }
    let rendered = &payload.rendered_payload;
    let target = ScanSessionId(super::recovery::canonical_text_id(
        rendered["scan_session_id"].as_str(),
        "scoped scan ticket",
    )?);
    if payload.plan_id != target.to_string() || payload.branch_id != format!("scan-run-{target}") {
        return Err(VoomError::database("incoherent scan ticket linkage"));
    }
    if target != session.id {
        return Err(wrong_ticket());
    }
    // Filters can change without a root epoch change. Validate the original
    // declaration before comparing its settings to the current root.
    let patterns: ScanPatterns = serde_json::from_value(rendered["patterns"].clone())
        .map_err(|e| VoomError::database_context("scan ticket patterns", e))?;
    patterns
        .validate()
        .map_err(|e| VoomError::database_context("scan ticket patterns", e))?;
    let extensions: Vec<String> =
        serde_json::from_value(rendered["extension_allowlist"].clone())
            .map_err(|e| VoomError::database_context("scan ticket extensions", e))?;
    let expected = scan_run_ticket_payload(
        session,
        session.owner_node_id,
        session.storage_root_id,
        session.idle_timeout_seconds,
        root.provider_locator.as_str(),
        &extensions,
        &patterns,
    )?;
    if ticket.payload != expected {
        return Err(VoomError::database(format!(
            "scan routing ticket {} does not match session {}",
            ticket.id, session.id
        )));
    }
    let active_patterns =
        scan_patterns(root).map_err(|e| VoomError::database_context("scan root patterns", e))?;
    if extensions != root.extension_allowlist || patterns != active_patterns {
        return Err(VoomError::Conflict("scan root filters changed".to_owned()));
    }
    Ok(())
}

fn scan_patterns(root: &LibraryRoot) -> Result<ScanPatterns, VoomError> {
    let patterns = ScanPatterns {
        include: root.include_globs.clone(),
        exclude: root.exclude_globs.clone(),
    };
    patterns.validate()?;
    Ok(patterns)
}

/// Encode the scan-run ticket payload: strict `WorkflowTicketPayload` with the
/// session id in `rendered_payload`, no `source_location_id` (the declaration
/// addresses the whole root), and the canonical read-only declaration.
fn scan_run_ticket_payload(
    session: &super::ScanSession,
    owner_node_id: voom_core::NodeId,
    storage_root_id: StorageRootId,
    idle_timeout_seconds: u32,
    provider_locator: &str,
    extension_allowlist: &[String],
    patterns: &ScanPatterns,
) -> Result<serde_json::Value, VoomError> {
    let scan_session_id = session.id;
    let duration_ms = u64::from(idle_timeout_seconds) * 1_000;
    let declared_artifact_access = declaration_for(
        OperationKind::ScanLibrary,
        Some(&TicketStorageSource::Root { storage_root_id }),
        None,
    )?
    .ok_or_else(|| VoomError::database("scan_library is byte-touching and must declare access"))?;
    WorkflowTicketPayload {
        workflow_id: "scan-run".to_owned(),
        plan_id: scan_session_id.to_string(),
        node_id: owner_node_id.to_string(),
        branch_id: format!("scan-run-{scan_session_id}"),
        operation: OperationKind::ScanLibrary,
        rendered_payload: json!({
            "operation": "scan_library",
            "scope": session.scope,
            "source_storage_root_id": storage_root_id.0,
            "scan_session_id": scan_session_id.to_string(),
            "provider_locator": provider_locator,
            "extension_allowlist": extension_allowlist,
            "patterns": patterns,
        }),
        timing: EffectiveTiming {
            duration_ms,
            progress_interval_ms: 1_000,
        },
        source_file: None,
        declared_artifact_access: Some(declared_artifact_access),
    }
    .to_ticket_payload()
    .map_err(|error| VoomError::Config(error.to_string()))
}

#[cfg(test)]
#[path = "run_test.rs"]
mod tests;
