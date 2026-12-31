//! `voom scan --root <id>`: request a durable scan run and, unless
//! `--no-wait`, poll it to a terminal state. The bytes are read by the owner
//! node's workers (ADR 0077); the CLI only talks to the control plane.

use std::io;
use std::time::Duration;

use crate::cli::InventoryCommand;
use crate::commands::common::emit_voom_error;
use crate::envelope::emit_ok_page;
use serde::Serialize;
use voom_control_plane::scan::{RootScanBlocked, ScanRequest, ScanRunOutcome};
use voom_core::{
    ErrorCode, InventoryEntryId, ScanRequestId, ScanRequestStatus as Status, ScanScope,
    ScanSessionId, StorageRootId, VoomError,
};

use crate::commands::common::open_control_plane;
use crate::commands::scan_session::RETAINED_SCAN_WARNING;
use crate::envelope::{Local, emit_err_with_data_and_warnings, emit_ok};

/// Idle timeout granted to the requested session; the agent-side pump must
/// make progress well inside it.
const DEFAULT_IDLE_TIMEOUT_SECONDS: u32 = 600;
/// How often the CLI re-reads the session while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long after its deadline a session may still end.
const PUBLICATION_GRACE: Duration = Duration::from_mins(1);
const RETAINED_INVENTORY_WARNING: &str =
    "Accepted sightings remain visible. No absence was inferred.";

/// The request outcome: the durable session and its ready ticket.
#[derive(Debug, Serialize)]
pub struct ScanRequestData {
    pub scan_session_id: u64,
    pub ticket_id: u64,
}

/// The waited outcome: the session's terminal state and publication counters.
#[derive(Debug, Serialize)]
pub struct ScanOutcomeData {
    pub scan_session_id: u64,
    pub status: String,
    pub observation_count: u64,
    pub retired_location_count: u64,
}

/// A blocked root: nothing was requested.
#[derive(Debug, Serialize)]
pub struct BlockedData {
    pub status: &'static str,
    pub reason: &'static str,
    pub library_id: u64,
    pub storage_root_id: u64,
    pub provider_locator: String,
}

impl From<RootScanBlocked> for BlockedData {
    fn from(blocked: RootScanBlocked) -> Self {
        Self {
            status: "blocked",
            reason: blocked.reason.as_str(),
            library_id: blocked.library_id.0,
            storage_root_id: blocked.storage_root_id.0,
            provider_locator: blocked.provider_locator,
        }
    }
}

fn inventory_result(
    label: &'static str,
    local: Local,
    result: Result<impl Serialize, VoomError>,
) -> io::Result<i32> {
    match result {
        Ok(data) => emit_ok(label, data, Some(local), Vec::new()).map(|()| 0),
        Err(e) => emit_voom_error(label, &e, local),
    }
}

pub async fn inventory(
    database_url: &str,
    local: Local,
    command: InventoryCommand,
) -> io::Result<i32> {
    let label = match command {
        InventoryCommand::Drain { .. } => "inventory drain",
        InventoryCommand::Pause { .. } => "inventory pause",
        InventoryCommand::Resume { .. } => "inventory resume",
        InventoryCommand::Coverage { .. } => "inventory coverage",
        InventoryCommand::List { .. } => "inventory list",
        InventoryCommand::Verify { .. } => "inventory verify",
        InventoryCommand::Status { .. } => "inventory status",
        InventoryCommand::Cancel { .. } => "inventory cancel",
    };
    let cp = match open_control_plane(label, database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    match command {
        InventoryCommand::List {
            root,
            after_id,
            limit,
            path,
            state,
        } => {
            match cp
                .inventory_listing(
                    StorageRootId(root),
                    after_id.map(InventoryEntryId),
                    limit + 1,
                    path.as_deref(),
                    state.as_deref(),
                )
                .await
            {
                Ok(mut items) => {
                    let cursor = if items.len() > limit as usize {
                        items.pop();
                        items.last().map(|item| item.entry.id.0)
                    } else {
                        None
                    };
                    emit_ok_page(label, items, cursor, Some(local), Vec::new()).map(|()| 0)
                }
                Err(e) => emit_voom_error(label, &e, local),
            }
        }
        InventoryCommand::Drain {
            root,
            inventory_id,
            budget_bytes,
            window_seconds,
        } => inventory_result(
            label,
            local,
            cp.drain_inventory(
                StorageRootId(root),
                ScanSessionId(inventory_id),
                budget_bytes,
                window_seconds,
            )
            .await,
        ),
        InventoryCommand::Pause { root } => inventory_result(
            label,
            local,
            cp.pause_inventory(StorageRootId(root), true, None).await,
        ),
        InventoryCommand::Resume { root, budget_bytes } => inventory_result(
            label,
            local,
            cp.pause_inventory(StorageRootId(root), false, budget_bytes)
                .await,
        ),
        InventoryCommand::Coverage { root } => inventory_result(
            label,
            local,
            cp.inventory_coverage(StorageRootId(root)).await,
        ),
        InventoryCommand::Status { request_id } | InventoryCommand::Cancel { request_id } => {
            let id = ScanRequestId(request_id);
            let cancel = matches!(command, InventoryCommand::Cancel { .. });
            inventory_request(&cp, id, cancel, label, local).await
        }
        InventoryCommand::Verify { id } => {
            inventory_verify(&cp, InventoryEntryId(id), label, local).await
        }
    }
}

async fn inventory_verify(
    cp: &voom_control_plane::ControlPlane,
    id: InventoryEntryId,
    label: &'static str,
    local: Local,
) -> io::Result<i32> {
    match cp
        .request_inventory_verification(id, DEFAULT_IDLE_TIMEOUT_SECONDS)
        .await
    {
        Ok(ScanRunOutcome::Queued(request)) => {
            emit_ok(label, request, Some(local), Vec::new()).map(|()| 0)
        }
        Ok(ScanRunOutcome::Requested(r)) => emit_ok(
            label,
            serde_json::json!({
                "request_id":r.request_id,
                "status":r.status,
                "scan_session_id":r.scan_session_id,
                "ticket_id":r.ticket_id,
                "membership_session_id":r.membership_session_id,
            }),
            Some(local),
            Vec::new(),
        )
        .map(|()| 0),
        Ok(ScanRunOutcome::Blocked(blocked)) => {
            emit_err_with_data_and_warnings(
                label,
                BlockedData::from(blocked),
                ErrorCode::Blocked.as_str(),
                "verification root is blocked".to_owned(),
                None,
                Some(local),
                Vec::new(),
            )?;
            Ok(2)
        }
        Err(e) => emit_voom_error(label, &e, local),
    }
}

async fn inventory_request(
    cp: &voom_control_plane::ControlPlane,
    id: ScanRequestId,
    cancel: bool,
    label: &'static str,
    local: Local,
) -> io::Result<i32> {
    let result = if cancel {
        cp.cancel_scan_request(id).await
    } else {
        cp.scan_request(id).await
    };
    match result {
        Ok(request) => {
            emit_ok(label, &request, Some(local), request_warnings(&request)).map(|()| 0)
        }
        // Cancellation may have committed a stale outcome before
        // reporting conflict. Show the same evidence as status.
        Err(e @ VoomError::Conflict(_)) if cancel => {
            let request = match cp.scan_request(id).await {
                Ok(request) => request,
                Err(read_error) => return emit_voom_error(label, &read_error, local),
            };
            emit_err_with_data_and_warnings(
                label,
                &request,
                e.code(),
                e.to_string(),
                None,
                Some(local),
                request_warnings(&request),
            )?;
            Ok(2)
        }
        Err(e) => emit_voom_error(label, &e, local),
    }
}

fn request_warnings(request: &ScanRequest) -> Vec<String> {
    match (request.status, request.scan_session_id) {
        (Status::Failed | Status::Cancelled, Some(_)) => match request.scope {
            ScanScope::Inventory => vec![RETAINED_INVENTORY_WARNING.to_owned()],
            _ => vec![RETAINED_SCAN_WARNING.to_owned()],
        },
        _ => Vec::new(),
    }
}

pub async fn run(
    database_url: &str,
    local: Local,
    root: u64,
    no_wait: bool,
    inventory_only: bool,
) -> io::Result<i32> {
    let root_id = StorageRootId(root);
    let cp = match open_control_plane("scan", database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    let outcome = if inventory_only {
        cp.request_inventory(root_id, DEFAULT_IDLE_TIMEOUT_SECONDS)
            .await
    } else {
        cp.request_scan_run(root_id, DEFAULT_IDLE_TIMEOUT_SECONDS)
            .await
    };
    match outcome {
        Ok(ScanRunOutcome::Queued(request)) => {
            if no_wait {
                return emit_ok("scan", request, Some(local), Vec::new()).map(|()| 0);
            }
            wait_for_admission(&cp, local, request.request_id).await
        }
        Ok(ScanRunOutcome::Requested(requested)) => {
            if no_wait {
                return emit_ok(
                    "scan",
                    ScanRequestData {
                        scan_session_id: requested.scan_session_id.0,
                        ticket_id: requested.ticket_id.0,
                    },
                    Some(local),
                    Vec::new(),
                )
                .map(|()| 0);
            }
            wait_for_terminal(&cp, local, requested.scan_session_id.0).await
        }
        Ok(ScanRunOutcome::Blocked(blocked)) => {
            let message = format!(
                "library root {} is blocked ({}); scan not requested",
                blocked.storage_root_id,
                blocked.reason.as_str()
            );
            emit_err_with_data_and_warnings(
                "scan",
                BlockedData::from(blocked),
                ErrorCode::Blocked.as_str(),
                message,
                None,
                Some(local),
                Vec::new(),
            )?;
            Ok(2)
        }
        Err(err) => {
            let message = err.to_string();
            emit_err_with_data_and_warnings(
                "scan",
                serde_json::json!({ "storage_root_id": root_id.0 }),
                err.code(),
                message,
                None,
                Some(local),
                Vec::new(),
            )?;
            Ok(2)
        }
    }
}

async fn wait_for_admission(
    cp: &voom_control_plane::ControlPlane,
    local: Local,
    id: ScanRequestId,
) -> io::Result<i32> {
    loop {
        let request = match cp.scan_request(id).await {
            Ok(request) => request,
            Err(e) => return emit_voom_error("scan", &e, local),
        };
        if let Some(session) = request.scan_session_id {
            return wait_for_terminal(cp, local, session.0).await;
        }
        if request.status != Status::Waiting {
            let message = format!(
                "scan request {id} ended before admission ({})",
                request.status.as_str()
            );
            emit_err_with_data_and_warnings(
                "scan",
                request,
                ErrorCode::Blocked.as_str(),
                message,
                None,
                Some(local),
                Vec::new(),
            )?;
            return Ok(2);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Poll the session until it reaches a terminal state, or until its deadline
/// has passed by a publication grace window. Work on the scan moves the deadline.
async fn wait_for_terminal(
    cp: &voom_control_plane::ControlPlane,
    local: Local,
    scan_session_id: u64,
) -> io::Result<i32> {
    let session_id = voom_core::ScanSessionId(scan_session_id);
    loop {
        let progress_deadline = match cp.scan_session(session_id).await {
            Ok(session) => {
                if is_terminal(session.status) {
                    let status = session.status.as_str().to_owned();
                    let succeeded = status == "succeeded";
                    if session.scope == voom_core::ScanScope::Inventory {
                        let data = serde_json::json!({
                            "scan_session_id":scan_session_id,
                            "scope":"inventory",
                            "status":status,
                            "observation_count":session.observation_count,
                            "retired_location_count":0,
                            "coverage_complete":succeeded,
                        });
                        if succeeded {
                            return emit_ok("scan", data, Some(local), Vec::new()).map(|()| 0);
                        }
                        let detail = session
                            .terminal_reason
                            .as_ref()
                            .map_or("incomplete inventory", |reason| reason.as_str());
                        return emit_err_with_data_and_warnings(
                            "scan",
                            data,
                            ErrorCode::Blocked.as_str(),
                            detail.to_owned(),
                            None,
                            Some(local),
                            vec![RETAINED_INVENTORY_WARNING.to_owned()],
                        )
                        .map(|()| 2);
                    }
                    let warnings = if succeeded {
                        Vec::new()
                    } else {
                        vec![RETAINED_SCAN_WARNING.to_owned()]
                    };
                    return emit_ok(
                        "scan",
                        ScanOutcomeData {
                            scan_session_id,
                            status,
                            observation_count: session.observation_count,
                            retired_location_count: session.retired_location_count,
                        },
                        Some(local),
                        warnings,
                    )
                    .map(|()| if succeeded { 0 } else { 2 });
                }
                session.progress_deadline_at
            }
            Err(err) => {
                let message = err.to_string();
                emit_err_with_data_and_warnings(
                    "scan",
                    serde_json::json!({ "scan_session_id": scan_session_id }),
                    err.code(),
                    message,
                    None,
                    Some(local),
                    Vec::new(),
                )?;
                return Ok(2);
            }
        };
        if cp.clock().now() >= progress_deadline + PUBLICATION_GRACE {
            emit_err_with_data_and_warnings(
                "scan",
                serde_json::json!({ "scan_session_id": scan_session_id }),
                ErrorCode::RequestTimeout.as_str(),
                format!("scan session {scan_session_id} did not reach a terminal state in time"),
                None,
                Some(local),
                Vec::new(),
            )?;
            return Ok(2);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Terminal scan-session statuses (mirrors the store's state machine).
fn is_terminal(status: voom_core::ScanSessionStatus) -> bool {
    matches!(
        status,
        voom_core::ScanSessionStatus::Succeeded
            | voom_core::ScanSessionStatus::Failed
            | voom_core::ScanSessionStatus::Cancelled
            | voom_core::ScanSessionStatus::Stale
    )
}

#[cfg(test)]
#[path = "scan_test.rs"]
mod tests;
