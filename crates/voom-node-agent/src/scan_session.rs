//! Agent-side scan-session pump (ADR 0077, design C4).
//!
//! One `scan_library` lease drives one durable scan session: start it on the
//! control plane and stream candidates from the scan worker's own child.
//! Inventory forwards metadata sightings then groups. Other scopes run each
//! candidate through a bounded hash→sidecar-hash→probe pipeline against the
//! cross-worker child-endpoint registry, and submit ordered idempotent
//! observation batches. Sessions never resume across agent restarts — a
//! re-delivered ticket whose session is no longer startable by this
//! incarnation fails closed rather than replaying accepted locators into
//! duplicate-locator conflicts.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize as _;
use serde_json::{Value as JsonValue, json};
use tokio::time::Instant;
use voom_core::{
    ArtifactAccessDeclaration, ArtifactAccessRight, ArtifactAccessTarget, ErrorCode, FailureClass,
    HashSource, InventoryGroup, LeaseId, MAX_EVIDENCE_BYTES, MAX_EVIDENCE_SIDECARS,
    NodeIncarnationId, OperationKind, ScanObservationEvidence, ScanPatterns, ScanScope,
    ScanSessionId, ScanSidecarEvidence, StorageRootId,
};
use voom_worker_protocol::{
    ClientHandle, HashFileRequest, HashFileResult, NdjsonOutcome, ObservedFileFacts,
    OperationRequest, ProbeFileRequest, ProbeFileResult, ProbeGuard, ProgressFrame, ScanCandidate,
    ScanCandidateFile, ScanLibraryRequest, ScanLibraryResult, WorkerCredentials,
};

use crate::client::{ControlPlaneClient, LeaseDispatch, RetryRequest, production_request_budget};
use crate::runtime::{ChildEndpoint, ChildEndpointRegistry, LeaseOutcome, stream_failure_class};
use crate::scan_client::{
    ScanBatchRequest, ScanCompleteRequest, ScanFailRequest, ScanGroupsRequest, ScanObservationWire,
    ScanStartRequest,
};
use crate::tool_runs::{ToolRunQueue, ToolRunScope};

/// Candidate pipelines in flight at once.
const MAX_IN_FLIGHT: usize = 4;
/// Observations buffered before a batch flush is forced.
const FLUSH_OBSERVATION_COUNT: usize = 1000;
/// Estimated serialized-batch bytes that force a flush before the API's
/// ~1 MiB request-body cap can reject the batch.
const FLUSH_ESTIMATED_BYTES: usize = 512 * 1024;
/// How long the pump waits for a hash/probe child to (re)appear before
/// failing the session. Child restarts take ~250 ms.
const ENDPOINT_WAIT: Duration = Duration::from_secs(2);

/// The runtime facts the pump needs beyond its transports.
#[derive(Debug, Clone)]
pub(crate) struct ScanPumpContext {
    pub node_id: u64,
    pub incarnation_id: NodeIncarnationId,
    pub lease_id: LeaseId,
    pub lease_ttl_ms: u32,
    pub progress_timeout: Duration,
    pub storage_roots: HashMap<u64, PathBuf>,
    /// Send the ADR 0120 reuse guard with each primary probe.
    pub probe_hash_reuse: bool,
    pub tool_runs: ToolRunQueue,
}

/// What one candidate contributed to the run counters.
#[derive(Default)]
struct CandidateContribution {
    observation: Option<ScanObservationWire>,
    failed_content: bool,
    degraded_evidence: bool,
}

/// A fatal pump condition: the durable session fails best-effort and the
/// lease settles `Fail`.
struct PumpFailure {
    class: FailureClass,
    reason: String,
    session: Option<ScanSessionId>,
}

impl PumpFailure {
    fn new(class: FailureClass, reason: impl Into<String>) -> Self {
        Self {
            class,
            reason: reason.into(),
            session: None,
        }
    }

    fn for_session(session: ScanSessionId, class: FailureClass, reason: impl Into<String>) -> Self {
        Self {
            class,
            reason: reason.into(),
            session: Some(session),
        }
    }
}

/// Decode the scan-run facts this pump needs from the ticket payload. The
/// agent deliberately does not depend on the control-plane payload type; the
/// fields are read strictly so a malformed ticket fails loudly.
fn parse_scan_ticket(payload: &JsonValue) -> Result<(ScanSessionId, ScanLibraryRequest), String> {
    let rendered = payload
        .get("rendered_payload")
        .ok_or("ticket payload has no rendered_payload")?;
    let session = rendered
        .get("scan_session_id")
        .and_then(JsonValue::as_str)
        .ok_or("ticket payload has no scan_session_id")?;
    let session = session
        .parse::<u64>()
        .map_err(|error| format!("scan_session_id {session:?} is not a session id: {error}"))?;
    let provider_locator = rendered
        .get("provider_locator")
        .and_then(JsonValue::as_str)
        .ok_or("scan ticket has no provider_locator")?
        .to_owned();
    let extension_allowlist = rendered
        .get("extension_allowlist")
        .and_then(JsonValue::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    entry
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "extension_allowlist entry is not a string".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    let patterns = match rendered.get("patterns") {
        Some(patterns) => ScanPatterns::deserialize(patterns)
            .map_err(|error| format!("scan ticket patterns: {error}"))?,
        None => ScanPatterns::default(),
    };
    let request = ScanLibraryRequest {
        membership: None,
        scope: ScanScope::default(),
        provider_locator,
        extension_allowlist,
        patterns,
    };
    Ok((ScanSessionId(session), request))
}

/// Bind the selected read intent to this owner's configured directory before discovery.
async fn validate_scan_access(
    dispatch: &LeaseDispatch,
    context: &ScanPumpContext,
    provider_locator: &str,
) -> Result<String, String> {
    let plan = &dispatch.artifact_access_plan;
    let payload = &dispatch.dispatch_payload;
    if plan.id == 0
        || context.node_id == 0
        || plan.owner_node_id != Some(context.node_id)
        || payload.get("node_id") != Some(&json!(context.node_id.to_string()))
    {
        return Err("scan access plan does not identify this owner".to_owned());
    }
    let evidence = plan
        .access_evidence
        .as_ref()
        .ok_or("scan access plan has no owner evidence")?;
    let root: StorageRootId =
        serde_json::from_value(payload["rendered_payload"]["source_storage_root_id"].clone())
            .map_err(|error| format!("scan source_storage_root_id is invalid: {error}"))?;
    let declaration: ArtifactAccessDeclaration =
        serde_json::from_value(payload["declared_artifact_access"].clone())
            .map_err(|error| format!("scan access declaration is invalid: {error}"))?;
    let entries = declaration.entries();
    if declaration != evidence.declaration
        || entries.len() != 1
        || !matches!(&entries[0].target, ArtifactAccessTarget::StorageRoot(target)
            if target.storage_root_id == root)
        || entries[0].rights != [ArtifactAccessRight::Read]
    {
        return Err(
            "scan access plan must match the source root's read-only declaration".to_owned(),
        );
    }
    let configured = crate::commit::canonical_root(&context.storage_roots, root)
        .await
        .map_err(|error| format!("resolve scan root: {error}"))?;
    let requested = tokio::fs::canonicalize(provider_locator)
        .await
        .map_err(|error| format!("resolve scan provider locator: {error}"))?;
    let metadata = tokio::fs::metadata(&configured)
        .await
        .map_err(|error| format!("inspect scan root: {error}"))?;
    if requested != configured || !metadata.is_dir() {
        return Err("scan provider locator must identify the configured root directory".to_owned());
    }
    configured
        .into_os_string()
        .into_string()
        .map_err(|_| "scan root is not UTF-8".to_owned())
}

fn scan_idempotency_key(context: &ScanPumpContext, session: ScanSessionId, suffix: &str) -> String {
    scan_idempotency_key_for_test(context, session, suffix)
}

fn scan_idempotency_key_for_test(
    context: &ScanPumpContext,
    session: ScanSessionId,
    suffix: &str,
) -> String {
    format!("{}-scan-{}-{suffix}", context.incarnation_id, session.0)
}

/// Entry point wired into `run_lease`: drive one scan session to its terminal
/// control-plane state, then settle the lease.
pub(crate) async fn pump_scan_session(
    dispatch: &LeaseDispatch,
    scan_child: Arc<dyn ClientHandle>,
    scan_credentials: &WorkerCredentials,
    registry: &ChildEndpointRegistry,
    scan_client: &ControlPlaneClient,
    context: &ScanPumpContext,
) -> LeaseOutcome {
    match run_pump(
        dispatch,
        scan_child,
        scan_credentials,
        registry,
        scan_client,
        context,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(failure) => {
            let scope = failure.session.and_then(|id| scan_scope(dispatch, id).ok());
            fail_session_best_effort(
                scan_client,
                context,
                failure.session,
                &failure.reason,
                scope,
            )
            .await;
            LeaseOutcome::Failure(failure.class, failure.reason, json!({}))
        }
    }
}

/// Start the durable session. A conflict means this ticket was re-delivered
/// after an agent restart and the session is no longer ours to drive — fail
/// closed rather than resuming mid-tree.
async fn start_scan_run(
    scan_client: &ControlPlaneClient,
    context: &ScanPumpContext,
    session: ScanSessionId,
    scope: &ScanScope,
) -> Result<Option<InventoryGroup>, PumpFailure> {
    let start_request = RetryRequest::new(
        scan_idempotency_key(context, session, "start"),
        &ScanStartRequest {
            lease_id: (*scope != ScanScope::Full).then_some(context.lease_id),
            incarnation_id: context.incarnation_id,
        },
    )
    .map_err(|error| {
        PumpFailure::for_session(
            session,
            FailureClass::MalformedWorkerResult,
            error.to_string(),
        )
    })?;
    match scan_client
        .start_scan_session(context.node_id, session, &start_request)
        .await
    {
        Ok(outcome)
            if outcome.status == voom_core::ScanSessionStatus::Running
                && outcome.scan_session_id == session
                && outcome.owner_incarnation_id == context.incarnation_id =>
        {
            match (scope, &outcome.membership) {
                (ScanScope::Verify(target), Some(group))
                    if &group.primary.provider_relative_locator == target
                        && group.validate().is_ok() =>
                {
                    Ok(outcome.membership)
                }
                (ScanScope::Full | ScanScope::Inventory, None) => Ok(None),
                _ => Err(PumpFailure::for_session(
                    session,
                    FailureClass::MalformedWorkerResult,
                    "scan start does not match requested membership",
                )),
            }
        }
        Ok(outcome) => Err(PumpFailure::for_session(
            session,
            FailureClass::ExternalSystemUnavailable,
            format!(
                "scan session {} started as {:?}, expected running",
                session.0, outcome.status
            ),
        )),
        Err(voom_core::VoomError::Conflict(message) | voom_core::VoomError::NotFound(message)) => {
            Err(PumpFailure::for_session(
                session,
                FailureClass::ExternalSystemUnavailable,
                format!(
                    "scan session {} could not be started by this agent incarnation \
                     (agent restarted mid-session; re-request the scan): {message}",
                    session.0
                ),
            ))
        }
        Err(error) => Err(PumpFailure::for_session(
            session,
            FailureClass::ExternalSystemUnavailable,
            format!("start scan session {}: {error}", session.0),
        )),
    }
}

fn scan_scope(dispatch: &LeaseDispatch, session: ScanSessionId) -> Result<ScanScope, PumpFailure> {
    Ok(dispatch.dispatch_payload["rendered_payload"]
        .get("scope")
        .map(|value| serde_json::from_value::<ScanScope>(value.clone()))
        .transpose()
        .map_err(|e| {
            PumpFailure::for_session(
                session,
                FailureClass::MalformedWorkerResult,
                format!("invalid scan scope: {e}"),
            )
        })?
        .unwrap_or_default())
}

async fn run_pump(
    dispatch: &LeaseDispatch,
    scan_child: Arc<dyn ClientHandle>,
    scan_credentials: &WorkerCredentials,
    registry: &ChildEndpointRegistry,
    scan_client: &ControlPlaneClient,
    context: &ScanPumpContext,
) -> Result<LeaseOutcome, PumpFailure> {
    let (session, mut request) = parse_scan_ticket(&dispatch.dispatch_payload)
        .map_err(|message| PumpFailure::new(FailureClass::MalformedWorkerResult, message))?;
    let requested_root = request.provider_locator;
    request.provider_locator = validate_scan_access(dispatch, context, &requested_root)
        .await
        .map_err(|message| PumpFailure::new(FailureClass::MalformedWorkerResult, message))?;

    request.scope = scan_scope(dispatch, session)?;
    let provider_locator = &request.provider_locator;
    let direct = matches!(request.scope, ScanScope::Verify(_));
    let root_before = root_device(provider_locator, direct).await;
    request.membership = start_scan_run(scan_client, context, session, &request.scope).await?;
    if direct && root_before.is_err() {
        return Err(PumpFailure::for_session(
            session,
            FailureClass::ExternalSystemUnavailable,
            "unreadable verification root",
        ));
    }
    let mut batches = BatchSubmitter::new(scan_client, context, session);
    let in_session = |mut failure: PumpFailure| {
        failure.session = Some(session);
        failure
    };
    let enumeration = dispatch_scan_library(
        scan_child.as_ref(),
        scan_credentials,
        context,
        &request,
        false,
        &mut batches,
    )
    .await
    .map_err(in_session)?;
    let (observed_count, failed_content_count, degraded_evidence_count) = process_candidates(
        enumeration.candidate_frames,
        registry,
        &request,
        context,
        &mut batches,
    )
    .await
    .map_err(in_session)?;
    if direct {
        // Distinct key forces a fresh observation after probing. The only
        // candidate stays buffered until this and the root recheck succeed.
        dispatch_scan_library(
            scan_child.as_ref(),
            scan_credentials,
            context,
            &request,
            true,
            &mut batches,
        )
        .await
        .map_err(in_session)?;
    }
    // Publish before claiming the selected plan was consumed.
    let unread = &enumeration.result.unread;
    if !unread.is_empty() {
        tracing::warn!(
            scan_session_id = %session,
            ?unread,
            "the scan could not read these files and folders; what is known in them stays"
        );
    }
    // Files on storage that went away look the same as deleted files.
    let root_after = root_device(provider_locator, direct).await;
    let rebound = direct
        && validate_scan_access(dispatch, context, &requested_root)
            .await
            .as_ref()
            .ok()
            != Some(provider_locator);
    if rebound || root_before.as_ref().ok() != root_after.as_ref().ok() || root_after.is_err() {
        return Err(PumpFailure::for_session(
            session,
            FailureClass::ExternalSystemUnavailable,
            format!(
                "the storage below {provider_locator} was changed or went away during the scan: \
                 {root_before:?} before, {root_after:?} after"
            ),
        ));
    }
    let skipped_count = enumeration.result.skipped_count;
    batches.complete_session(enumeration.result).await?;

    Ok(LeaseOutcome::Complete(json!({
        "scan_session_id": session.0.to_string(),
        "observed_count": observed_count,
        "failed_content_count": failed_content_count,
        "degraded_evidence_count": degraded_evidence_count,
        "skipped_count": skipped_count,
        "artifact_access": {
            "validated": true,
            "owner_node_id": dispatch.artifact_access_plan.owner_node_id,
            "access_evidence": dispatch.artifact_access_plan.access_evidence,
        },
    })))
}

/// Device of a folder whose entries can be read; a network file system can answer the rest from its
/// cache. It can also give the same folder a new inode number, so that number is not used.
async fn root_device(root: &str, direct: bool) -> std::io::Result<u64> {
    if direct {
        // Check directory read permission without enumerating even the first entry.
        let metadata = tokio::fs::File::open(root).await?.metadata().await?;
        if !metadata.is_dir() {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        return Ok(metadata.dev());
    }
    tokio::fs::read_dir(root).await?.next_entry().await?;
    Ok(tokio::fs::metadata(root).await?.dev())
}

async fn process_candidates(
    frames: Vec<Vec<ScanCandidate>>,
    registry: &ChildEndpointRegistry,
    scan: &ScanLibraryRequest,
    context: &ScanPumpContext,
    batches: &mut BatchSubmitter<'_>,
) -> Result<(u64, u64, u64), PumpFailure> {
    let direct = scan.membership.is_some();
    if direct {
        let candidate = frames.into_iter().flatten().next().ok_or_else(|| {
            PumpFailure::new(
                FailureClass::MalformedWorkerResult,
                "missing verification result",
            )
        })?;
        let contribution = process_candidate(
            registry.clone(),
            PathBuf::from(&scan.provider_locator),
            candidate,
            context.clone(),
            true,
        )
        .await?;
        let verified = contribution
            .observation
            .filter(|o| o.evidence.is_some())
            .ok_or_else(|| {
                PumpFailure::new(
                    FailureClass::ExternalSystemUnavailable,
                    "verification requires complete evidence, run scan --inventory-only again",
                )
            })?;
        batches.push(verified);
        return Ok((1, 0, 0));
    }
    let mut pipelines = tokio::task::JoinSet::new();
    let mut observed_count = batches.cumulative;
    let mut failed_content_count = 0_u64;
    let mut degraded_evidence_count = 0_u64;
    for frame in frames {
        for candidate in frame {
            while pipelines.len() >= MAX_IN_FLIGHT {
                record_contribution(
                    pipelines
                        .join_next()
                        .await
                        .unwrap_or_else(|| unreachable!("len() >= 1 guarantees a pending task")),
                    batches,
                    &mut observed_count,
                    &mut failed_content_count,
                    &mut degraded_evidence_count,
                )
                .await?;
            }
            pipelines.spawn(process_candidate(
                registry.clone(),
                PathBuf::from(&scan.provider_locator),
                candidate,
                context.clone(),
                false,
            ));
        }
    }
    while let Some(joined) = pipelines.join_next().await {
        record_contribution(
            joined,
            batches,
            &mut observed_count,
            &mut failed_content_count,
            &mut degraded_evidence_count,
        )
        .await?;
    }
    Ok((
        observed_count,
        failed_content_count,
        degraded_evidence_count,
    ))
}

/// Join one finished candidate pipeline into the counters and batch buffer.
async fn record_contribution(
    joined: Result<Result<CandidateContribution, PumpFailure>, tokio::task::JoinError>,
    batches: &mut BatchSubmitter<'_>,
    observed_count: &mut u64,
    failed_content_count: &mut u64,
    degraded_evidence_count: &mut u64,
) -> Result<(), PumpFailure> {
    let contribution = joined.map_err(|error| {
        PumpFailure::new(
            FailureClass::WorkerCrash,
            format!("candidate pipeline crashed: {error}"),
        )
    })??;
    if contribution.failed_content {
        *failed_content_count += 1;
    }
    if contribution.degraded_evidence {
        *degraded_evidence_count += 1;
    }
    if let Some(observation) = contribution.observation {
        *observed_count += 1;
        batches.push(observation);
        // Flush at the count or byte budget so a burst of evidence-dense
        // candidates never exceeds the API's request-body cap.
        while batches.should_flush() {
            batches.flush().await?;
        }
    }
    Ok(())
}

/// Best-effort terminal failure of the durable session. A rejected or lost
/// fail call must not mask the original failure: the lease still settles Fail.
async fn fail_session_best_effort(
    scan_client: &ControlPlaneClient,
    context: &ScanPumpContext,
    session: Option<ScanSessionId>,
    reason: &str,
    scope: Option<ScanScope>,
) {
    let Some(session) = session else {
        return;
    };
    let Ok(request) = RetryRequest::new(
        scan_idempotency_key(context, session, "fail"),
        &ScanFailRequest {
            incarnation_id: context.incarnation_id,
            reason: truncate_reason(reason),
        },
    ) else {
        return;
    };
    let client = scan_client.clone();
    let node_id = context.node_id;
    let report = async move {
        let _ = client.fail_scan_session(node_id, session, &request).await;
    };
    if matches!(scope, Some(ScanScope::Verify(_))) {
        // A known rejection must reach the session while we still hold the
        // lease. Bound the wait even for clients with unbounded retries.
        let _ = tokio::time::timeout(crate::client::REQUEST_TIMEOUT, report).await;
    } else {
        drop(tokio::spawn(report));
    }
}

/// Terminal reasons are bounded at 1024 bytes; keep the head, which carries
/// the classification.
fn truncate_reason(reason: &str) -> String {
    if reason.len() <= 1024 {
        return reason.to_owned();
    }
    let mut cut = 1024;
    while !reason.is_char_boundary(cut) {
        cut -= 1;
    }
    reason[..cut].to_owned()
}

/// One enumeration run: every candidate frame in arrival order plus the
/// worker's final tally.
struct Enumeration {
    candidate_frames: Vec<Vec<ScanCandidate>>,
    result: ScanLibraryResult,
}

fn inventory_group(candidate: ScanCandidate) -> Result<InventoryGroup, voom_core::VoomError> {
    let member = |file: ScanCandidateFile| -> Result<_, voom_core::VoomError> {
        Ok(voom_core::InventoryMember {
            provider_relative_locator: voom_core::ProviderRelativeLocator::new(
                file.provider_relative_locator,
            )?,
            provider_object_identity: file.provider_object_identity,
            size_bytes: file.size_bytes,
            modified_at: file.modified_at,
            kind: file.kind,
        })
    };
    let group = InventoryGroup {
        primary: member(candidate.primary)?,
        sidecars: candidate
            .sidecars
            .into_iter()
            .map(member)
            .collect::<Result<_, _>>()?,
    };
    group.validate()?;
    Ok(group)
}

impl Enumeration {
    async fn accept_candidates(
        &mut self,
        scope: &ScanScope,
        candidates: Vec<ScanCandidate>,
        batches: &mut BatchSubmitter<'_>,
        flushed: &mut Instant,
    ) -> Result<(), PumpFailure> {
        if *scope == ScanScope::Inventory {
            let mut groups = Vec::new();
            for candidate in candidates {
                let group = inventory_group(candidate).map_err(|error| {
                    PumpFailure::new(FailureClass::MalformedWorkerResult, error.to_string())
                })?;
                if !group.sidecars.is_empty() {
                    groups.push(group);
                    continue;
                }
                if batches.groups != 0 || !groups.is_empty() {
                    return Err(PumpFailure::new(
                        FailureClass::MalformedWorkerResult,
                        "inventory sighting after groups",
                    ));
                }
                // An instantaneous metadata sighting makes no stability or identity claim.
                let observed = voom_core::format_iso8601(time::OffsetDateTime::now_utc());
                let file = group.primary;
                batches.push(ScanObservationWire {
                    provider_relative_locator: file.provider_relative_locator.into_inner(),
                    provider_object_identity: file.provider_object_identity,
                    size_bytes: file.size_bytes,
                    modified_at: file.modified_at,
                    stability_started_at: observed.clone(),
                    stability_confirmed_at: observed,
                    evidence: None,
                });
                if batches.next_sequence == 0
                    || batches.buffer.len() >= 256
                    || batches.should_flush()
                    || flushed.elapsed() >= Duration::from_millis(500)
                {
                    batches.flush().await?;
                    *flushed = Instant::now();
                }
            }
            if !groups.is_empty() {
                batches.stage_groups(groups).await?;
            }
        } else {
            if let ScanScope::Verify(locator) = scope
                && candidates
                    .iter()
                    .any(|c| c.primary.provider_relative_locator != locator.as_str())
            {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "worker returned an unrequested verification target",
                ));
            }
            if !candidates.is_empty() {
                self.candidate_frames.push(candidates);
            }
        }
        Ok(())
    }

    async fn validate_result(
        &self,
        scan: &ScanLibraryRequest,
        batches: &mut BatchSubmitter<'_>,
    ) -> Result<(), PumpFailure> {
        let scope = &scan.scope;
        if *scope != ScanScope::Inventory && self.result.inventory_group_count.is_some() {
            return Err(PumpFailure::new(
                FailureClass::MalformedWorkerResult,
                "unexpected inventory group tally",
            ));
        }
        // Scoped scans need complete coverage for absence or sidecar grouping.
        // Reject a partial result before dispatching any content work.
        if *scope != ScanScope::Full && !self.result.unread.is_empty() {
            return Err(PumpFailure::new(
                FailureClass::MalformedWorkerResult,
                "scoped scan returned unread paths",
            ));
        }
        if *scope == ScanScope::Inventory {
            batches.flush_if_nonempty().await?;
            if batches.cumulative != self.result.discovered_count
                || Some(batches.groups) != self.result.inventory_group_count
            {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "inventory count differs from worker tally",
                ));
            }
        } else if let Some(expected) = &scan.membership {
            let mut candidates = self.candidate_frames.iter().flatten();
            if self.result.discovered_count != 1
                || self.result.skipped_count != 0
                || candidates
                    .next()
                    .is_none_or(|one| inventory_group(one.clone()).as_ref().ok() != Some(expected))
                || candidates.next().is_some()
            {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "verification requires exactly the pinned inventory group",
                ));
            }
        }
        Ok(())
    }
}

async fn dispatch_scan_library(
    scan_child: &dyn ClientHandle,
    credentials: &WorkerCredentials,
    context: &ScanPumpContext,
    request: &ScanLibraryRequest,
    recheck: bool,
    batches: &mut BatchSubmitter<'_>,
) -> Result<Enumeration, PumpFailure> {
    let payload = serde_json::to_value(request).map_err(|error| {
        PumpFailure::new(FailureClass::MalformedWorkerResult, error.to_string())
    })?;
    let operation = OperationRequest {
        operation: OperationKind::ScanLibrary,
        lease_id: context.lease_id,
        payload,
        heartbeat_deadline_ms: context.lease_ttl_ms,
        progress_idle_deadline_ms: duration_millis_u32(context.progress_timeout),
    };
    let key = format!(
        "{}-{}-scan-library{}",
        context.incarnation_id,
        context.lease_id.0,
        if recheck { "-recheck" } else { "" }
    );
    let mut stream = open_dispatch_stream(
        scan_child,
        credentials,
        &key,
        operation,
        context.progress_timeout,
    )
    .await?;
    let mut flushed = Instant::now();
    let mut enumeration = Enumeration {
        candidate_frames: Vec::new(),
        result: ScanLibraryResult::default(),
    };
    loop {
        let frame = tokio::time::timeout(context.progress_timeout, stream.next_frame()).await;
        match frame {
            Err(_) => {
                return Err(PumpFailure::new(
                    FailureClass::WorkerTimeout,
                    format!(
                        "scan worker made no progress for {:?}",
                        context.progress_timeout
                    ),
                ));
            }
            Ok(Err(error)) => {
                return Err(PumpFailure::new(
                    stream_failure_class(&error),
                    format!("scan worker stream failed: {error}"),
                ));
            }
            Ok(Ok(NdjsonOutcome::StreamEnd)) => {
                return Err(PumpFailure::new(
                    FailureClass::WorkerCrash,
                    "scan worker ended its stream before a terminal frame",
                ));
            }
            Ok(Ok(NdjsonOutcome::Frame(ProgressFrame::Progress { payload, .. }))) => {
                let candidates =
                    voom_worker_protocol::decode_candidate_progress(&payload.unwrap_or(json!({})))
                        .map_err(|error| {
                            PumpFailure::new(FailureClass::MalformedWorkerResult, error.to_string())
                        })?;
                enumeration
                    .accept_candidates(&request.scope, candidates, batches, &mut flushed)
                    .await?;
            }
            Ok(Ok(NdjsonOutcome::Frame(_))) => {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "scan worker emitted a terminal frame as non-terminal progress",
                ));
            }
            Ok(Ok(NdjsonOutcome::Terminated(
                ProgressFrame::Progress { .. } | ProgressFrame::ToolRun { .. },
            ))) => {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "scan worker terminated with a progress frame",
                ));
            }
            Ok(Ok(NdjsonOutcome::Terminated(ProgressFrame::Result { payload, .. }))) => {
                enumeration.result = serde_json::from_value(payload).map_err(|error| {
                    PumpFailure::new(
                        FailureClass::MalformedWorkerResult,
                        format!("decode scan_library result: {error}"),
                    )
                })?;
                enumeration.validate_result(request, batches).await?;
                return Ok(enumeration);
            }
            Ok(Ok(NdjsonOutcome::Terminated(ProgressFrame::Error { class, message, .. }))) => {
                // A fatal worker crash fails the whole session; the frame's own
                // classification rides through untouched.
                return Err(PumpFailure::new(
                    class,
                    format!("scan worker failed: {message}"),
                ));
            }
        }
    }
}

/// Terminal outcome of one single-file child dispatch.
enum WorkerTerminal {
    Result(JsonValue),
    Error(FailureClass, ErrorCode, String),
}

async fn dispatch_until_terminal(
    child: &dyn ClientHandle,
    credentials: &WorkerCredentials,
    request: OperationRequest,
    idempotency_key: &str,
    progress_timeout: Duration,
    tool_runs: &ToolRunScope,
) -> Result<WorkerTerminal, PumpFailure> {
    let mut stream = open_dispatch_stream(
        child,
        credentials,
        idempotency_key,
        request,
        progress_timeout,
    )
    .await?;
    loop {
        let frame = tokio::time::timeout(progress_timeout, stream.next_frame()).await;
        match frame {
            Err(_) => {
                return Err(PumpFailure::new(
                    FailureClass::WorkerTimeout,
                    format!("worker made no progress for {progress_timeout:?}"),
                ));
            }
            Ok(Err(error)) => {
                return Err(PumpFailure::new(
                    stream_failure_class(&error),
                    format!("worker stream failed: {error}"),
                ));
            }
            Ok(Ok(NdjsonOutcome::StreamEnd)) => {
                return Err(PumpFailure::new(
                    FailureClass::WorkerCrash,
                    "worker ended its stream before a terminal frame",
                ));
            }
            // Single-file operations carry no interesting progress frames.
            Ok(Ok(NdjsonOutcome::Frame(ProgressFrame::Progress { .. }))) => {}
            Ok(Ok(NdjsonOutcome::Frame(ProgressFrame::ToolRun { report, .. }))) => {
                tool_runs.report(report);
            }
            Ok(Ok(NdjsonOutcome::Frame(_))) => {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "worker emitted a terminal frame as non-terminal progress",
                ));
            }
            Ok(Ok(NdjsonOutcome::Terminated(
                ProgressFrame::Progress { .. } | ProgressFrame::ToolRun { .. },
            ))) => {
                return Err(PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    "worker terminated with a progress frame",
                ));
            }
            Ok(Ok(NdjsonOutcome::Terminated(ProgressFrame::Result { payload, .. }))) => {
                return Ok(WorkerTerminal::Result(payload));
            }
            Ok(Ok(NdjsonOutcome::Terminated(ProgressFrame::Error {
                class,
                code,
                message,
                ..
            }))) => return Ok(WorkerTerminal::Error(class, code, message)),
        }
    }
}

/// Open one child dispatch stream, bounded by the progress timeout.
async fn open_dispatch_stream(
    child: &dyn ClientHandle,
    credentials: &WorkerCredentials,
    idempotency_key: &str,
    request: OperationRequest,
    progress_timeout: Duration,
) -> Result<voom_worker_protocol::NdjsonStream, PumpFailure> {
    let dispatch = tokio::time::timeout(
        progress_timeout,
        child.dispatch(credentials, idempotency_key, request),
    )
    .await;
    match dispatch {
        Ok(Ok(stream)) => Ok(stream.frames),
        Ok(Err(error)) => Err(PumpFailure::new(
            stream_failure_class(&error),
            format!("worker dispatch failed: {error}"),
        )),
        Err(_) => Err(PumpFailure::new(
            FailureClass::WorkerTimeout,
            format!("worker dispatch did not start within {progress_timeout:?}"),
        )),
    }
}

/// Why one file produced no usable identity facts.
enum CandidateGap {
    /// `ArtifactUnavailable` + `NOT_FOUND`: absence is real.
    Vanished,
    /// Any other failure: existence recorded, identity not published.
    UnusableIdentity,
}

/// Classify a worker error frame by its `(class, code)` pair, never by text.
fn classify_single_file_error(
    class: FailureClass,
    code: ErrorCode,
    message: &str,
) -> Result<CandidateGap, PumpFailure> {
    match (class, code) {
        (FailureClass::ArtifactUnavailable, ErrorCode::NotFound) => Ok(CandidateGap::Vanished),
        (
            FailureClass::ArtifactChecksumMismatch
            | FailureClass::ArtifactUnavailable
            | FailureClass::MalformedMedia,
            _,
        ) => Ok(CandidateGap::UnusableIdentity),
        (class, code) => Err(PumpFailure::new(
            class,
            format!("single-file worker failed ({code:?}): {message}"),
        )),
    }
}

/// Hash one file through the registry-resolved hash worker. On success the
/// hash worker has already proven pre/post stat agreement, so the returned
/// facts are internally stable.
async fn hash_one(
    registry: &ChildEndpointRegistry,
    root_provider_locator: &str,
    relative_locator: &str,
    context: &ScanPumpContext,
    dispatch_tag: &str,
) -> Result<Result<HashFileResult, CandidateGap>, PumpFailure> {
    let Some(endpoint) = wait_for_endpoint(registry, OperationKind::HashFile).await else {
        return Err(PumpFailure::new(
            FailureClass::NoEligibleWorker,
            format!("no live hash_file worker endpoint for {dispatch_tag}"),
        ));
    };
    let request = OperationRequest {
        operation: OperationKind::HashFile,
        lease_id: context.lease_id,
        payload: json!(HashFileRequest {
            provider_locator: root_provider_locator.to_owned(),
            provider_relative_locator: relative_locator.to_owned(),
        }),
        heartbeat_deadline_ms: context.lease_ttl_ms,
        progress_idle_deadline_ms: duration_millis_u32(context.progress_timeout),
    };
    let key = format!("{dispatch_tag}-hash");
    match dispatch_until_terminal(
        endpoint.client.as_ref(),
        &endpoint.credentials,
        request,
        &key,
        context.progress_timeout,
        &context
            .tool_runs
            .clone()
            .scope(endpoint.credentials.worker_id, Some(context.lease_id))
            .for_scan_path(relative_locator),
    )
    .await
    {
        Ok(WorkerTerminal::Result(payload)) => {
            let result: HashFileResult = serde_json::from_value(payload).map_err(|error| {
                PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    format!("decode hash_file result: {error}"),
                )
            })?;
            Ok(Ok(result))
        }
        Ok(WorkerTerminal::Error(class, code, message)) => {
            Ok(Err(classify_single_file_error(class, code, &message)?))
        }
        Err(failure) => Err(failure),
    }
}

/// Probe outcome for the primary file.
enum ProbeOutcome {
    /// Probe agreed with the hash facts; the snapshot is identity evidence,
    /// and the source says whether the probe reused the owner hash.
    Snapshot(JsonValue, Option<HashSource>),
    /// Real absence: the primary is gone.
    Vanished,
    /// Probe ran but the facts disagree: identity unusable.
    Disagree,
}

/// Probe the primary against the agreed hash facts. The ffprobe worker
/// verifies size/hash at both probe points itself; the pump re-checks the
/// full fact set including modification time. With the reuse setting on, the
/// request carries the hash result's ctime and file key as the ADR 0120 guard.
async fn probe_primary(
    registry: &ChildEndpointRegistry,
    root: &std::path::Path,
    primary: &ScanCandidateFile,
    hash: &HashFileResult,
    context: &ScanPumpContext,
    dispatch_tag: &str,
) -> Result<ProbeOutcome, PumpFailure> {
    let Some(endpoint) = wait_for_endpoint(registry, OperationKind::ProbeFile).await else {
        return Err(PumpFailure::new(
            FailureClass::NoEligibleWorker,
            format!("no live probe_file worker endpoint for {dispatch_tag}"),
        ));
    };
    // Absolute canonical-root join, never option-like: argv arrays cannot be
    // injected, but the shape is asserted anyway.
    let path = root.join(primary.provider_relative_locator.as_str());
    let path_text = path.to_string_lossy().to_string();
    assert!(
        path.is_absolute() && !path_text.starts_with('-'),
        "probe paths must be absolute canonical-root joins, got {path_text}"
    );
    let guard = probe_guard(context, hash);
    let request = OperationRequest {
        operation: OperationKind::ProbeFile,
        lease_id: context.lease_id,
        payload: json!(ProbeFileRequest {
            path: path.to_string_lossy().to_string(),
            expected: voom_worker_protocol::ExpectedFileFacts {
                size_bytes: hash.size_bytes,
                content_hash: hash.content_hash.clone(),
                modified_at: Some(hash.modified_at.clone()),
                local_file_key: None,
            },
            guard,
        }),
        heartbeat_deadline_ms: context.lease_ttl_ms,
        progress_idle_deadline_ms: duration_millis_u32(context.progress_timeout),
    };
    let key = format!("{dispatch_tag}-probe");
    match dispatch_until_terminal(
        endpoint.client.as_ref(),
        &endpoint.credentials,
        request,
        &key,
        context.progress_timeout,
        &context
            .tool_runs
            .clone()
            .scope(endpoint.credentials.worker_id, Some(context.lease_id))
            .for_scan_path(primary.provider_relative_locator.as_str()),
    )
    .await
    {
        Ok(WorkerTerminal::Result(payload)) => {
            let result: ProbeFileResult = serde_json::from_value(payload).map_err(|error| {
                PumpFailure::new(
                    FailureClass::MalformedWorkerResult,
                    format!("decode probe_file result: {error}"),
                )
            })?;
            // ADR 0120 amends the ADR 0077 predicate: a reused hash counts
            // only when this pump asked for reuse by sending the guard.
            let reuse_allowed = result.hash_source.is_none() || guard.is_some();
            if reuse_allowed && agrees(&result.pre_probe, hash) && agrees(&result.post_probe, hash)
            {
                Ok(ProbeOutcome::Snapshot(result.snapshot, result.hash_source))
            } else {
                Ok(ProbeOutcome::Disagree)
            }
        }
        Ok(WorkerTerminal::Error(class, code, message)) => {
            Ok(match classify_single_file_error(class, code, &message)? {
                CandidateGap::Vanished => ProbeOutcome::Vanished,
                CandidateGap::UnusableIdentity => ProbeOutcome::Disagree,
            })
        }
        Err(failure) => Err(failure),
    }
}

/// The reuse guard for a primary probe: only with the owner-node setting on
/// and only when the hash result carried both the ctime and the file key.
fn probe_guard(context: &ScanPumpContext, hash: &HashFileResult) -> Option<ProbeGuard> {
    if !context.probe_hash_reuse {
        return None;
    }
    Some(ProbeGuard {
        changed_at_ns: hash.changed_at_ns?,
        file_key: hash.file_key?,
    })
}

fn require_inventory_facts(
    file: &ScanCandidateFile,
    hash: &HashFileResult,
) -> Result<(), PumpFailure> {
    if hash.size_bytes != file.size_bytes
        || hash.modified_at != file.modified_at
        || !hash.file_key.is_some_and(|key| {
            format!("dev={};ino={}", key.dev, key.ino) == file.provider_object_identity
        })
    {
        return Err(PumpFailure::new(
            FailureClass::ExternalSystemUnavailable,
            "inventory member changed during verification, run scan --inventory-only again",
        ));
    }
    Ok(())
}

/// The exact agreement predicate: probe-observed facts equal the agreed hash
/// facts, including modification time.
fn agrees(observed: &ObservedFileFacts, hash: &HashFileResult) -> bool {
    observed.size_bytes == hash.size_bytes
        && observed.content_hash == hash.content_hash
        && observed.modified_at.as_deref() == Some(hash.modified_at.as_str())
}

fn sidecar_evidence(
    sidecar: &ScanCandidateFile,
    sidecar_hash: &HashFileResult,
) -> Result<ScanSidecarEvidence, PumpFailure> {
    let Some(hex) = sidecar_hash.content_hash.strip_prefix("blake3:") else {
        return Err(PumpFailure::new(
            FailureClass::MalformedWorkerResult,
            format!(
                "sidecar {} produced a non-blake3 digest",
                sidecar.provider_relative_locator.as_str()
            ),
        ));
    };
    Ok(ScanSidecarEvidence {
        provider_relative_locator: sidecar.provider_relative_locator.as_str().to_owned(),
        role: sidecar.kind.clone().unwrap_or_else(|| "unknown".to_owned()),
        blake3_hex: hex.to_owned(),
        size_bytes: sidecar_hash.size_bytes,
    })
}

/// Run one candidate through hash → sidecar hashes → probe and produce at
/// most one observation. Any `NOT_FOUND` inside the candidate records real
/// absence (no observation); any other identity failure records existence
/// without evidence.
async fn process_candidate(
    registry: ChildEndpointRegistry,
    root: PathBuf,
    candidate: ScanCandidate,
    context: ScanPumpContext,
    direct: bool,
) -> Result<CandidateContribution, PumpFailure> {
    let mut contribution = CandidateContribution {
        observation: None,
        failed_content: false,
        degraded_evidence: false,
    };
    let primary = &candidate.primary;
    let locator = primary.provider_relative_locator.as_str();
    let root_str = root.to_string_lossy().to_string();
    // Locators are UTF-8 payloads, but HTTP idempotency keys must be ASCII.
    let locator_digest = blake3::hash(locator.as_bytes());
    let tag = format!(
        "{}-{}-{}",
        context.incarnation_id,
        context.lease_id.0,
        locator_digest.to_hex()
    );

    let hash = match hash_one(&registry, &root_str, locator, &context, &tag).await {
        Ok(Ok(hash)) => hash,
        Ok(Err(CandidateGap::Vanished)) => return Ok(contribution),
        Ok(Err(CandidateGap::UnusableIdentity)) => {
            return Ok(evidence_less(&mut contribution, primary));
        }
        Err(failure) => return Err(failure),
    };

    if direct {
        require_inventory_facts(primary, &hash)?;
    }
    let mut sidecars = Vec::with_capacity(candidate.sidecars.len());
    for sidecar in &candidate.sidecars {
        let sidecar_digest = blake3::hash(sidecar.provider_relative_locator.as_bytes());
        let sidecar_tag = format!("{tag}-{}", sidecar_digest.to_hex());
        match hash_one(
            &registry,
            &root_str,
            sidecar.provider_relative_locator.as_str(),
            &context,
            &sidecar_tag,
        )
        .await
        {
            Ok(Ok(sidecar_hash)) => {
                if direct {
                    require_inventory_facts(sidecar, &sidecar_hash)?;
                }
                sidecars.push(sidecar_evidence(sidecar, &sidecar_hash)?);
            }
            // A vanished sidecar is real absence for the sidecar only; the
            // still-existing primary must stay recorded (evidence-less) so
            // completion does not retire its location as absent.
            Ok(Err(CandidateGap::Vanished | CandidateGap::UnusableIdentity)) => {
                return Ok(evidence_less(&mut contribution, primary));
            }
            Err(failure) => return Err(failure),
        }
    }

    let (snapshot, hash_source) =
        match probe_primary(&registry, &root, primary, &hash, &context, &tag).await {
            Ok(ProbeOutcome::Snapshot(snapshot, hash_source)) => (snapshot, hash_source),
            Ok(ProbeOutcome::Vanished) => return Ok(contribution),
            Ok(ProbeOutcome::Disagree) => {
                return Ok(evidence_less(&mut contribution, primary));
            }
            Err(failure) => return Err(failure),
        };

    let evidence = ScanObservationEvidence {
        content_hash: hash.content_hash,
        size_bytes: hash.size_bytes,
        modified_at: hash.modified_at.clone(),
        file_key: hash.file_key,
        sidecars,
        probe_snapshot: snapshot,
        hash_source,
    };
    // ADR 0077 bounds; overflow degrades the whole observation to evidence-less.
    let over_bound = evidence.sidecars.len() > MAX_EVIDENCE_SIDECARS
        || serde_json::to_vec(&evidence).is_ok_and(|bytes| bytes.len() > MAX_EVIDENCE_BYTES);
    let evidence = if over_bound {
        contribution.degraded_evidence = true;
        None
    } else {
        Some(evidence)
    };
    contribution.observation = Some(ScanObservationWire {
        provider_relative_locator: locator.to_owned(),
        provider_object_identity: primary.provider_object_identity.clone(),
        size_bytes: primary.size_bytes,
        modified_at: primary.modified_at.clone(),
        stability_started_at: hash.stability_started_at,
        stability_confirmed_at: hash.stability_confirmed_at,
        evidence,
    });
    Ok(contribution)
}

/// Record an identity failure: the candidate existed at discovery time, so an
/// evidence-less observation protects its location from retirement.
fn evidence_less(
    contribution: &mut CandidateContribution,
    primary: &ScanCandidateFile,
) -> CandidateContribution {
    tracing::warn!(
        path = primary.provider_relative_locator.as_str(),
        "the scan got no usable facts from this file; what is known about it stays"
    );
    contribution.failed_content = true;
    contribution.observation = Some(ScanObservationWire {
        provider_relative_locator: primary.provider_relative_locator.as_str().to_owned(),
        provider_object_identity: primary.provider_object_identity.clone(),
        size_bytes: primary.size_bytes,
        modified_at: primary.modified_at.clone(),
        stability_started_at: primary.modified_at.clone(),
        stability_confirmed_at: primary.modified_at.clone(),
        evidence: None,
    });
    std::mem::take(contribution)
}

/// Wait a bounded time for a live child whose operations include `operation`.
async fn wait_for_endpoint(
    registry: &ChildEndpointRegistry,
    operation: OperationKind,
) -> Option<ChildEndpoint> {
    let deadline = Instant::now() + ENDPOINT_WAIT;
    loop {
        if let Some(endpoint) = registry.resolve(operation) {
            return Some(endpoint);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Ordered idempotent batch submission with a byte-aware flush rule.
struct BatchSubmitter<'a> {
    client: &'a ControlPlaneClient,
    context: &'a ScanPumpContext,
    session: ScanSessionId,
    next_sequence: u64,
    buffer: Vec<ScanObservationWire>,
    estimated_bytes: usize,
    cumulative: u64,
    groups: u64,
}

impl<'a> BatchSubmitter<'a> {
    fn new(
        client: &'a ControlPlaneClient,
        context: &'a ScanPumpContext,
        session: ScanSessionId,
    ) -> Self {
        Self {
            client,
            context,
            session,
            next_sequence: 0,
            buffer: Vec::new(),
            estimated_bytes: 0,
            cumulative: 0,
            groups: 0,
        }
    }

    fn push(&mut self, observation: ScanObservationWire) {
        self.estimated_bytes +=
            serde_json::to_vec(&observation).map_or(MAX_EVIDENCE_BYTES + 1024, |bytes| bytes.len());
        self.buffer.push(observation);
    }

    fn should_flush(&self) -> bool {
        self.buffer.len() >= FLUSH_OBSERVATION_COUNT
            || self.estimated_bytes >= FLUSH_ESTIMATED_BYTES
    }

    async fn flush_if_nonempty(&mut self) -> Result<(), PumpFailure> {
        if !self.buffer.is_empty() {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), PumpFailure> {
        // Publishing the batch gives the runs it holds their file version, so they go first.
        self.context
            .tool_runs
            .flush(production_request_budget())
            .await;
        let sequence = self.next_sequence;
        let observations = std::mem::take(&mut self.buffer);
        self.estimated_bytes = 0;
        let request = RetryRequest::new(
            scan_idempotency_key(self.context, self.session, sequence.to_string().as_str()),
            &ScanBatchRequest {
                incarnation_id: self.context.incarnation_id,
                observations,
            },
        )
        .map_err(|error| {
            PumpFailure::for_session(
                self.session,
                FailureClass::MalformedWorkerResult,
                error.to_string(),
            )
        })?;
        let outcome = self
            .client
            .submit_scan_batch(self.context.node_id, self.session, sequence, &request)
            .await
            .map_err(|error| {
                PumpFailure::for_session(
                    self.session,
                    FailureClass::ExternalSystemUnavailable,
                    format!(
                        "submit scan batch {sequence} for session {}: {error}",
                        self.session.0
                    ),
                )
            })?;
        self.cumulative = outcome.cumulative_observation_count;
        self.next_sequence += 1;
        Ok(())
    }

    fn last_sequence(&self) -> Option<u64> {
        if self.next_sequence == 0 {
            None
        } else {
            Some(self.next_sequence - 1)
        }
    }

    async fn stage_groups(&mut self, groups: Vec<InventoryGroup>) -> Result<(), PumpFailure> {
        self.flush_if_nonempty().await?;
        let count = groups.len();
        let request = RetryRequest::new(
            scan_idempotency_key(
                self.context,
                self.session,
                &format!("groups-{}", self.groups),
            ),
            &ScanGroupsRequest {
                incarnation_id: self.context.incarnation_id,
                groups,
            },
        )
        .map_err(|e| {
            PumpFailure::for_session(
                self.session,
                FailureClass::MalformedWorkerResult,
                e.to_string(),
            )
        })?;
        let accepted = self
            .client
            .stage_inventory_groups(self.context.node_id, self.session, &request)
            .await
            .map_err(|e| {
                PumpFailure::for_session(
                    self.session,
                    FailureClass::ExternalSystemUnavailable,
                    e.to_string(),
                )
            })?;
        if usize::try_from(accepted) != Ok(count) {
            return Err(PumpFailure::for_session(
                self.session,
                FailureClass::MalformedWorkerResult,
                "inventory page count mismatch",
            ));
        }
        self.groups += accepted;
        Ok(())
    }

    async fn complete_session(mut self, result: ScanLibraryResult) -> Result<(), PumpFailure> {
        self.flush_if_nonempty().await?;

        let complete_request = RetryRequest::new(
            scan_idempotency_key(self.context, self.session, "complete"),
            &ScanCompleteRequest {
                inventory_group_count: result.inventory_group_count,
                incarnation_id: self.context.incarnation_id,
                last_sequence: self.last_sequence(),
                observation_count: self.cumulative,
                unread: result.unread,
            },
        )
        .map_err(|error| {
            PumpFailure::for_session(
                self.session,
                FailureClass::MalformedWorkerResult,
                error.to_string(),
            )
        })?;
        self.client
            .complete_scan_session(self.context.node_id, self.session, &complete_request)
            .await
            .map_err(|error| {
                PumpFailure::for_session(
                    self.session,
                    FailureClass::ExternalSystemUnavailable,
                    format!("complete scan session {}: {error}", self.session.0),
                )
            })?;
        Ok(())
    }
}

fn duration_millis_u32(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[path = "scan_session_test.rs"]
mod tests;
