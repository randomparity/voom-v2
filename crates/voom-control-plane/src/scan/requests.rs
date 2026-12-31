//! Explicit scan admission. A request reserves no worker or root capacity
//! until its session, ticket and attempt link commit together.
use time::OffsetDateTime;
use voom_core::{
    FailureClass, ScanRequestId, ScanRequestStatus as Status, ScanSessionStatus as SessionStatus,
    ScanTerminalReason, VoomError,
};
use voom_events::{Event, SubjectType, payload::ScanRequestChangedPayload};
use voom_store::StoreTx;
use voom_store::repo::execution::tickets::TicketState;
use voom_store::repo::scan::sessions::{
    NewScanRequest, ScanRequest, ScanSession, SqliteScanSessionRepo as Repo, VerificationLimits,
};
use voom_store::tx::{begin_read_only, begin_read_then_write, begin_savepoint};

use super::RootBlockReason;
use crate::{
    ControlPlane,
    cases::{append_event, commit_tx},
};

impl ControlPlane {
    pub async fn scan_request(&self, id: ScanRequestId) -> Result<ScanRequest, VoomError> {
        let mut tx = begin_read_only(&self.pool, "inspect scan request").await?;
        let result = self.scan_session_repo().request_in_tx(&mut tx, id).await?;
        commit_tx(tx).await?;
        Ok(result)
    }

    pub async fn cancel_scan_request(&self, id: ScanRequestId) -> Result<ScanRequest, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "cancel scan request").await?;
        let now = self.clock().now();
        let repo = self.scan_session_repo();
        let request = repo.request_in_tx(&mut tx, id).await?;
        let reason = "cancelled by operator";
        match request.status {
            Status::Admitted | Status::Running => {
                let session_id = request
                    .scan_session_id
                    .ok_or_else(|| VoomError::database("missing admitted session"))?;
                let (_, conflict) = self
                    .cancel_scan_session_in_tx(
                        &mut tx,
                        session_id,
                        ScanTerminalReason::new(reason)?,
                        now,
                    )
                    .await?;
                if let Some(error) = conflict {
                    commit_tx(tx).await?;
                    return Err(error);
                }
            }
            Status::Waiting | Status::Retry => {
                self.change_request_in_tx(&mut tx, id, Status::Cancelled, Some(reason), now)
                    .await?;
            }
            Status::Cancelled => {}
            _ => {
                return Err(VoomError::Conflict(format!(
                    "scan request {id} is already terminal"
                )));
            }
        }
        let result = repo.request_in_tx(&mut tx, id).await?;
        commit_tx(tx).await?;
        Ok(result)
    }

    pub(super) async fn append_request_event_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        r: &ScanRequest,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        append_event(
            &self.events(),
            tx,
            SubjectType::StorageRoot,
            Some(r.storage_root_id.0),
            now,
            Event::ScanRequestChanged(ScanRequestChangedPayload {
                scan_request_id: r.request_id,
                storage_root_id: r.storage_root_id,
                status: r.status,
                scan_session_id: r.scan_session_id,
                ticket_id: r.ticket_id,
            }),
        )
        .await
    }

    pub(super) async fn change_request_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: ScanRequestId,
        status: Status,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        Repo::set_request_status_in_tx(tx, id, status, reason).await?;
        let request = self.scan_session_repo().request_in_tx(tx, id).await?;
        self.append_request_event_in_tx(tx, &request, now).await
    }

    pub(super) async fn finish_scan_request_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
        now: OffsetDateTime,
        failed_routing: Option<voom_core::TicketId>,
    ) -> Result<(), VoomError> {
        let repo = self.scan_session_repo();
        let Some(attempt) = repo.admitted_attempt_in_tx(tx, session).await? else {
            // Direct traversals and attempts from before migration 0067.
            return Ok(());
        };
        let ticket = &attempt.ticket;
        if let Some(id) = failed_routing {
            if id != ticket.id {
                return Err(VoomError::database(
                    "failed routing differs from admitted ticket",
                ));
            }
            Repo::record_routing_failure_in_tx(tx, session.id, id).await?;
        }
        let interrupted = session.status == SessionStatus::Stale || failed_routing.is_some();
        let reason = session
            .terminal_reason
            .as_ref()
            .map(ScanTerminalReason::as_str);
        let status = match session.status {
            SessionStatus::Succeeded => Status::Succeeded,
            SessionStatus::Cancelled => Status::Cancelled,
            SessionStatus::Failed | SessionStatus::Stale
                if interrupted
                    && matches!(session.scope, voom_core::ScanScope::Verify(_))
                    && attempt.number == 1
                    && session.observation_count == 0 =>
            {
                Status::Retry
            }
            SessionStatus::Failed | SessionStatus::Stale => Status::Failed,
            _ => {
                return Err(VoomError::database(
                    "active session cannot finish a request",
                ));
            }
        };
        // Normal owner outcomes keep their existing release handshake.
        // A local cancellation or stale fence has no owner to acknowledge it.
        if matches!(
            session.status,
            SessionStatus::Cancelled | SessionStatus::Stale
        ) {
            let class = if session.status == SessionStatus::Cancelled {
                FailureClass::UserCancellation
            } else {
                FailureClass::WorkerTimeout
            };
            let detail = reason.unwrap_or("scan no longer active");
            match ticket.state {
                TicketState::Ready => {
                    let failed = attempt.retire_ready_in_tx(tx, now).await?;
                    self.record_pre_lease_failure_in_tx(tx, &failed, detail, class, now)
                        .await?;
                }
                TicketState::Leased => {
                    let lease = attempt
                        .held_lease
                        .ok_or_else(|| VoomError::database("missing held scan lease"))?;
                    self.fail_lease_in_tx(tx, lease, detail.to_owned(), class, now)
                        .await?;
                }
                TicketState::Succeeded | TicketState::Failed => {}
                TicketState::Pending => {
                    return Err(VoomError::database("admitted scan ticket still pending"));
                }
            }
        }
        Repo::set_request_status_in_tx(tx, attempt.request_id, status, reason).await?;
        let sealed = repo.request_in_tx(tx, attempt.request_id).await?;
        if sealed.scan_session_id != Some(session.id) || sealed.ticket_id != Some(ticket.id) {
            return Err(VoomError::database(
                "scan outcome differs from latest attempt",
            ));
        }
        self.append_request_event_in_tx(tx, &sealed, now).await
    }

    /// One head per idle root per pass. Recheck the slot after taking
    /// the writer reservation, including when two API processes recover.
    pub(crate) async fn recover_scan_requests(
        &self,
        cutoff: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let mut tx = begin_read_only(&self.pool, "list waiting scans").await?;
        let roots = Repo::request_heads_in_tx(&mut tx).await?;
        commit_tx(tx).await?;
        for root in roots {
            self.admit_waiting_scan(root, cutoff).await?;
        }
        Ok(())
    }

    pub(super) async fn admit_waiting_scan(
        &self,
        root: voom_core::StorageRootId,
        cutoff: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "admit waiting scan").await?;
        let repo = self.scan_session_repo();
        if repo.active_for_root_in_tx(&mut tx, root).await?.is_none() {
            // Waiting for the writer must not consume the new idle interval.
            // The recovery cutoff is not a clock for replenishing the budget.
            let clock = self.clock().now();
            let now = clock.max(cutoff);
            let head = repo.next_request_in_tx(&mut tx, root).await?;
            let limits = Repo::limits_in_tx(&mut tx, root).await?;
            if head.as_ref().is_some_and(|r| r.entry_id.is_none()) || limits.is_none() {
                if let Some(request) = head {
                    self.recover_request_in_tx(&mut tx, &request, now, None)
                        .await?;
                }
            } else if let Some(mut limits) = limits
                && !limits.paused
            {
                limits.at(clock)?;
                if limits.foreground != 3 || !limits.searching() {
                    self.select_page_in_tx(&mut tx, root, now).await?;
                }
                self.admit_priced_in_tx(&mut tx, &mut limits, now).await?;
            }
        }
        commit_tx(tx).await
    }

    async fn admit_priced_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        limits: &mut VerificationLimits,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let repo = self.scan_session_repo();
        let mut remaining = 32;
        let reserved = limits.foreground == 3;
        for background in [reserved, !reserved] {
            let candidates =
                Repo::priced_candidates_in_tx(tx, limits, background, remaining).await?;
            for id in candidates {
                let request = repo.request_in_tx(tx, id).await?;
                self.recover_request_in_tx(tx, &request, now, Some(limits))
                    .await?;
                if repo
                    .active_for_root_in_tx(tx, limits.storage_root_id)
                    .await?
                    .is_some()
                {
                    return Ok(());
                }
                limits.advance(background, id);
                remaining -= 1;
                if remaining == 0 {
                    return limits.save_search_in_tx(tx).await;
                }
            }
        }
        limits.reset();
        limits.save_search_in_tx(tx).await
    }

    async fn recover_request_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        r: &ScanRequest,
        now: OffsetDateTime,
        limits: Option<&mut VerificationLimits>,
    ) -> Result<(), VoomError> {
        let root = r.storage_root_id;
        let id = r.request_id;
        let effective = self
            .libraries()
            .effective_library_root_in_tx(tx, root)
            .await?
            .ok_or_else(|| VoomError::database("scan request references missing root"))?;
        if let Some(entry) = r.entry_id {
            let (item, _) = Repo::inventory_selection_in_tx(tx, entry).await?;
            if let Some(walk) = r.waiting_for_session_id {
                let dependency = self
                    .scan_session_repo()
                    .get_in_tx(tx, walk)
                    .await?
                    .ok_or_else(|| VoomError::database("missing scan dependency"))?;
                if dependency.status != SessionStatus::Succeeded {
                    return self
                        .change_request_in_tx(
                            tx,
                            id,
                            Status::Blocked,
                            Some("walk failed or interrupted; run inventory again"),
                            now,
                        )
                        .await;
                }
            }
            if item.membership_session_id.is_none()
                || item.membership_session_id != r.expected_inventory_id
            {
                return self
                    .change_request_in_tx(
                        tx,
                        id,
                        Status::Superseded,
                        Some("inventory group no longer current"),
                        now,
                    )
                    .await;
            }
        }
        if let Some(reason) = RootBlockReason::from_availability(effective.reason) {
            return self
                .change_request_in_tx(tx, id, Status::Blocked, Some(reason.as_str()), now)
                .await;
        }
        let price = if let Some(window) = limits.as_ref() {
            let price = self
                .scan_session_repo()
                .verification_cost_in_tx(tx, r)
                .await?;
            if price > u128::from(window.budget_bytes - window.used_bytes) {
                return Ok(());
            }
            u64::try_from(price).map_err(|_| VoomError::database("invalid reservation"))?
        } else {
            0
        };
        let input = NewScanRequest {
            root,
            scope: r.scope.clone(),
            entry: r.entry_id,
            revision: r.expected_inventory_id,
            walk: r.waiting_for_session_id,
            idle: r.idle_timeout_seconds,
        };
        let mut admission = begin_savepoint(tx, "queued scan admission").await?;
        match self
            .admit_scan_in_tx(&mut admission, &effective.root, &input, Some(r), now)
            .await
        {
            Ok(_) => {
                if let Some(window) = limits {
                    window.reset();
                    window.used_bytes += price;
                    window.foreground = if r.background {
                        0
                    } else {
                        (window.foreground + 1).min(3)
                    };
                    window.save_in_tx(&mut admission).await?;
                }
                commit_tx(admission).await
            }
            Err(VoomError::Conflict(reason)) => {
                admission
                    .rollback()
                    .await
                    .map_err(|e| VoomError::database_context("rollback rejected admission", e))?;
                self.change_request_in_tx(tx, id, Status::Blocked, Some(&reason), now)
                    .await
            }
            Err(e) => Err(e),
        }
    }
}
