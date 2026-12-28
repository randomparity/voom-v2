//! Receipt-based commit recovery (ADR 0074, spec step 7). The control plane
//! never probes local paths: classification reads only the fenced intent's
//! receipts against the pinned expected facts.
//!
//! Four states:
//! 1. Not started (pending, or authorized with no journal) — safe abort via
//!    CAS, then a fresh successor generation prepares.
//! 2. Promoted (`applied` receipt, original or supplemental, matching facts) —
//!    finalizes directly without further byte mutation.
//! 3. Resolved not-applied (supplemental re-observation: target absent, no
//!    temp sibling) — abort and re-drive a fresh generation.
//! 4. Mismatched / unresolved `outcome_unknown` / pinned-scope drift —
//!    operator-required `Conflict`; the record stays `recovery_required`.

use time::OffsetDateTime;
use voom_core::{AudioExtractOperationId, ErrorCode, FailureClass, VoomError};
use voom_store::StoreTx;
use voom_store::repo::media::artifact_commit_intents::{
    ArtifactCommitIntent, ArtifactCommitIntentState, CommitReceipt,
};
use voom_store::repo::media::artifacts::{
    ArtifactCommitFailure, ArtifactCommitRecord, ArtifactCommitState,
};
use voom_store::repo::media::audio_synthesis_operations::SqliteAudioSynthesisOperationRepo;

use crate::ControlPlane;
use crate::artifact::commit::intent::{RESOLVED_NOT_APPLIED_REASON, guard_intent_scope_in_tx};
use crate::artifact::commit::prepare::{
    PrepareCommitError, evaluate_commit_safety_gate, prepare_commit_in_tx,
};
use crate::artifact::commit::{CommitArtifactInput, CommitArtifactReport};
use voom_store::tx::{begin_read_only, begin_read_then_write, begin_write_first};

pub(super) async fn abort_commit(
    cp: &ControlPlane,
    artifact_handle_id: voom_core::ArtifactHandleId,
    intent_id: voom_core::ids::ArtifactCommitIntentId,
) -> Result<CommitArtifactReport, VoomError> {
    // Serialize the receipt checks with every node journal writer. The named
    // generation is never replaced with whichever intent currently owns the handle.
    let mut tx = begin_read_then_write(&cp.pool, "recovery: abort_commit").await?;
    let intent = cp
        .artifact_commit_intents()
        .require_intent_in_tx(&mut tx, intent_id)
        .await?;
    let scope = read_receiptless_scope_in_tx(cp, &mut tx, &intent).await?;
    let (record, location) = (&scope.record, &scope.location);
    let now = cp.clock().now();
    if intent.artifact_handle_id != artifact_handle_id
        || scope.extraction_member
        || !matches!(
            record.state,
            ArtifactCommitState::Pending | ArtifactCommitState::RecoveryRequired
        )
        || matches!(
            intent.state,
            ArtifactCommitIntentState::Completed | ArtifactCommitIntentState::Aborted
        )
    {
        return Err(VoomError::Conflict(format!(
            "intent {intent_id} is not an open standalone commit for artifact_handle {artifact_handle_id}"
        )));
    }
    let started = intent.state == ArtifactCommitIntentState::RecoveryRequired
        || intent.receipt.is_some()
        || intent.supplemental_receipt.is_some();
    if started {
        let lease_ended = crate::artifact::publication::job_lease_ended_in_tx(
            cp,
            &mut tx,
            intent.verification_id,
            now,
        )
        .await?;
        let reason = match lease_ended {
            Some(true) => None,
            Some(false) => Some(
                "can still be finished; it can be aborted only after the lease of its job has ended",
            ),
            None => {
                Some("belongs to no job of a node; only a commit of such a job can be aborted then")
            }
        };
        if let Some(reason) = reason {
            return Err(VoomError::Conflict(format!(
                "commit intent {intent_id} has started and {reason}"
            )));
        }
    }
    // Prepare and authorize are the only pre-journal transitions (epochs
    // zero and one). A surviving later epoch contradicts a missing receipt.
    let pre_journal_epoch = u64::from(intent.state == ArtifactCommitIntentState::Authorized);
    if !started && intent.intent_epoch != pre_journal_epoch {
        return Err(VoomError::database(format!(
            "receiptless intent {intent_id} has epoch {} instead of {pre_journal_epoch}",
            intent.intent_epoch
        )));
    }
    if location.retired_at.is_none() && location.epoch != intent.staging_location_epoch {
        return Err(VoomError::Conflict(format!(
            "intent {intent_id} staging location epoch changed"
        )));
    }
    if location.retired_at.is_some() {
        guard_retired_staging_in_tx(&mut tx, &intent, &scope.prepared_address).await?;
    }
    let kind = if started { "started" } else { "receiptless" };
    let failed = settle_receiptless_in_tx(
        cp,
        &mut tx,
        &intent,
        &scope,
        ArtifactCommitFailure {
            failure_class: FailureClass::CommitFailure,
            error_code: ErrorCode::CommitFailure,
            message: format!(
                "operator abandoned {kind} commit intent {intent_id}; no successor prepared"
            ),
            finished_at: now,
        },
    )
    .await?;
    cp.commit_and_wake(tx).await?;
    let mut report = super::finalize::report_from_record(
        &failed,
        std::path::Path::new(&failed.target_path),
        None,
    );
    report.target_may_exist = started;
    Ok(report)
}

/// Abandon one stranded extraction group (#959): fence the operation, read and
/// contradiction-check every member, refuse any ineligible member, then abandon
/// the operation and settle every member in this one transaction.
pub(super) async fn abandon_extraction_group(
    cp: &ControlPlane,
    operation_id: AudioExtractOperationId,
    expected_generation: u32,
) -> Result<super::ExtractionGroupAbandonment, VoomError> {
    use voom_store::repo::media::audio_extract_operations::{
        AudioExtractOperationState, SqliteAudioExtractOperationRepo,
    };
    let mut tx = begin_read_then_write(&cp.pool, "recovery: abandon_extraction_group").await?;
    let operation = SqliteAudioExtractOperationRepo::get_by_id_in_tx(&mut tx, operation_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("audio extraction operation {operation_id}")))?;
    if operation.operation.dispatch_generation != expected_generation
        || !matches!(
            operation.operation.state,
            AudioExtractOperationState::Prepared | AudioExtractOperationState::RecoveryRequired
        )
    {
        return Err(VoomError::Conflict(format!(
            "extraction operation {operation_id} is not a prepared or recovery_required group \
             at generation {expected_generation}"
        )));
    }
    if operation.outputs.is_empty() {
        return Err(VoomError::database(format!(
            "prepared extraction operation {operation_id} has no outputs"
        )));
    }
    let mut members = Vec::with_capacity(operation.outputs.len());
    for output in &operation.outputs {
        let record_id = output.commit_record_id.ok_or_else(|| {
            VoomError::database(format!("extraction output {} has no commit", output.id))
        })?;
        let intent = cp
            .artifact_commit_intents()
            .get_by_commit_record_in_tx(&mut tx, record_id)
            .await?
            .ok_or_else(|| {
                VoomError::database(format!("extraction commit {record_id} has no intent"))
            })?;
        let scope = read_receiptless_scope_in_tx(cp, &mut tx, &intent).await?;
        if scope.record.source_file_version_id != operation.operation.source_file_version_id {
            return Err(VoomError::database(format!(
                "extraction commit {record_id} source differs from its operation"
            )));
        }
        if scope.location.retired_at.is_some() {
            guard_retired_staging_in_tx(&mut tx, &intent, &scope.prepared_address).await?;
        }
        require_pre_journal_epoch(&intent)?;
        members.push((intent, scope));
    }
    let now = cp.clock().now();
    let mut targets_may_exist = Vec::with_capacity(members.len());
    for (intent, scope) in &members {
        let lease_ended = crate::artifact::publication::job_lease_ended_in_tx(
            cp,
            &mut tx,
            intent.verification_id,
            now,
        )
        .await?
            == Some(true);
        targets_may_exist.push(require_abandonable_member(intent, scope, lease_ended)?);
    }
    SqliteAudioExtractOperationRepo::abandon_operation_in_tx(
        &mut tx,
        operation_id,
        expected_generation,
        now,
    )
    .await?;
    let mut reports = Vec::with_capacity(members.len());
    for ((intent, scope), target_may_exist) in members.iter().zip(targets_may_exist) {
        let failure = ArtifactCommitFailure {
            failure_class: FailureClass::CommitFailure,
            error_code: ErrorCode::CommitFailure,
            message: format!(
                "operator abandoned extraction group {operation_id} at generation \
                 {expected_generation}; intent {} aborted",
                intent.id
            ),
            finished_at: now,
        };
        let failed = settle_receiptless_in_tx(cp, &mut tx, intent, scope, failure).await?;
        let mut report = super::finalize::report_from_record(
            &failed,
            std::path::Path::new(&failed.target_path),
            None,
        );
        report.target_may_exist = target_may_exist;
        reports.push(report);
    }
    cp.commit_and_wake(tx).await?;
    Ok(super::ExtractionGroupAbandonment {
        operation_id,
        dispatch_generation: expected_generation,
        members: reports,
    })
}

/// A receiptless live intent sits at its pre-journal epoch: authorize and group
/// recovery marking each bump it once. A later epoch contradicts a lost receipt.
fn require_pre_journal_epoch(intent: &ArtifactCommitIntent) -> Result<(), VoomError> {
    let expected = match intent.state {
        ArtifactCommitIntentState::Pending => 0,
        // A refused authorization aborts a pending member.
        ArtifactCommitIntentState::Authorized | ArtifactCommitIntentState::Aborted => 1,
        ArtifactCommitIntentState::RecoveryRequired => 2,
        ArtifactCommitIntentState::Completed => return Ok(()),
    };
    if intent.receipt.is_none()
        && intent.supplemental_receipt.is_none()
        && intent.intent_epoch != expected
    {
        return Err(VoomError::database(format!(
            "receiptless extraction intent {} has epoch {} instead of {expected}",
            intent.id, intent.intent_epoch
        )));
    }
    Ok(())
}

/// ADR 0139 eligibility for one group member, widened by ADR 0151. Group recovery
/// marks a receiptless authorized member `recovery_required`, so that state is eligible.
/// A receipt-bearing member is eligible only while its owner's latest re-observation
/// (the supplemental slot, written only on a `recovery_required` intent) found its
/// target absent with no temp sibling.
/// A receiptless member can be `aborted` already, because the control plane refused its
/// authorization (#1370).
/// Once the lease of the job has ended nothing can finish or re-observe a started member, so it is
/// eligible on any receipts (#1370). Returns whether a file can be at its target: true for each started
/// member, because a target can look absent while its root is not mounted.
fn require_abandonable_member(
    intent: &ArtifactCommitIntent,
    scope: &ReceiptlessScope,
    lease_ended: bool,
) -> Result<bool, VoomError> {
    let open = !matches!(
        intent.state,
        ArtifactCommitIntentState::Completed | ArtifactCommitIntentState::Aborted
    );
    let evidence_allows = match (&intent.receipt, &intent.supplemental_receipt) {
        (None, None) => intent.state != ArtifactCommitIntentState::Completed,
        (_, Some(CommitReceipt::OutcomeUnknown(unknown))) => {
            unknown.reason == RESOLVED_NOT_APPLIED_REASON && open
        }
        _ => false,
    };
    if !matches!(
        scope.record.state,
        ArtifactCommitState::Pending | ArtifactCommitState::RecoveryRequired
    ) || !(evidence_allows || (lease_ended && open))
    {
        return Err(VoomError::Conflict(format!(
            "extraction member intent {} is not abandonable: it must be an open commit that is \
             receiptless, or was refused before it started, or whose latest re-observation \
             found its target absent with no temp sibling; a started member is also abandonable \
             once the lease of its job has ended (state {}, receipt {:?}, supplemental {:?})",
            intent.id,
            intent.state.as_str(),
            intent.receipt.as_ref().map(CommitReceipt::kind_str),
            intent
                .supplemental_receipt
                .as_ref()
                .map(CommitReceipt::kind_str),
        )));
    }
    if scope.location.retired_at.is_none() && scope.location.epoch != intent.staging_location_epoch
    {
        return Err(VoomError::Conflict(format!(
            "extraction member intent {} staging location epoch changed",
            intent.id
        )));
    }
    Ok(intent.receipt.is_some() || !evidence_allows)
}

/// The durable rows ADR 0139 validates for one receiptless standalone attempt.
pub(super) struct ReceiptlessScope {
    pub(super) record: ArtifactCommitRecord,
    pub(super) location: voom_store::repo::media::identity::FileLocation,
    pub(super) prepared_address: (voom_core::StorageRootId, voom_core::ProviderRelativeLocator),
    pub(super) extraction_member: bool,
}

/// Read and validate the commit record, staging pin and extraction membership of
/// `intent` (ADR 0139). Missing rows and contradictions are database errors.
pub(super) async fn read_receiptless_scope_in_tx(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    intent: &ArtifactCommitIntent,
) -> Result<ReceiptlessScope, VoomError> {
    let record = cp
        .artifacts()
        .get_commit_record_in_tx(tx, intent.commit_record_id)
        .await?
        .ok_or_else(|| VoomError::database("abort commit record missing".to_owned()))?;
    let location = cp
        .identity()
        .get_file_location_in_tx(tx, intent.staging_location_id)
        .await?
        .ok_or_else(|| VoomError::database("abort staging location missing".to_owned()))?;
    let prepared_address = validate_abort_staging(&record, intent, &location)?;
    if record.artifact_handle_id != intent.artifact_handle_id
        || record.source_file_version_id != intent.source_file_version_id
        || record.verification_id != intent.verification_id
    {
        return Err(VoomError::database(
            "abort commit record differs from its intent".to_owned(),
        ));
    }
    let extraction_member = voom_store::repo::media::audio_extract_operations::SqliteAudioExtractOperationRepo::has_extraction_binding_for_abort_in_tx(tx, record.id, record.artifact_handle_id, record.verification_id).await?;
    Ok(ReceiptlessScope {
        record,
        location,
        prepared_address,
        extraction_member,
    })
}

/// Abort `intent`, fail its record, return a bound synthesis producer to a fresh
/// dispatch generation (#936) and retire its staging pin when that pin is still
/// live at the intent's pinned epoch, in the caller's transaction. The intent can be aborted already.
pub(super) async fn settle_receiptless_in_tx(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    intent: &ArtifactCommitIntent,
    scope: &ReceiptlessScope,
    failure: ArtifactCommitFailure,
) -> Result<ArtifactCommitRecord, VoomError> {
    let now = failure.finished_at;
    if intent.state != ArtifactCommitIntentState::Aborted {
        cp.artifact_commit_intents()
            .mark_aborted_in_tx(tx, intent.id, now)
            .await?;
    }
    let failed = cp
        .artifacts()
        .mark_commit_failed_in_tx(tx, scope.record.id, failure)
        .await?;
    SqliteAudioSynthesisOperationRepo::reset_abandoned_in_tx(
        tx,
        scope.record.verification_id,
        scope.record.artifact_handle_id,
        scope.record.source_file_version_id,
    )
    .await?;
    if scope.location.retired_at.is_none() && scope.location.epoch == intent.staging_location_epoch
    {
        cp.identity()
            .retire_file_location_in_tx(tx, scope.location.id, now, intent.staging_location_epoch)
            .await?;
    }
    Ok(failed)
}

/// The staging rooted address written into the commit report at prepare.
pub(crate) fn prepared_staging_address(
    record: &ArtifactCommitRecord,
) -> Result<(voom_core::StorageRootId, voom_core::ProviderRelativeLocator), VoomError> {
    let address = &record.report["staging_rooted_address"];
    let root = address["storage_root_id"]
        .as_u64()
        .filter(|id| *id > 0 && i64::try_from(*id).is_ok())
        .ok_or_else(|| VoomError::database("prepared staging root invalid".to_owned()))?;
    let locator = address["provider_relative_locator"]
        .as_str()
        .ok_or_else(|| VoomError::database("prepared staging locator missing".to_owned()))?;
    let locator = voom_core::ProviderRelativeLocator::new(locator.to_owned())
        .map_err(|error| VoomError::database_context("prepared staging locator", error))?;
    Ok((voom_core::StorageRootId(root), locator))
}

fn validate_abort_staging(
    record: &ArtifactCommitRecord,
    intent: &ArtifactCommitIntent,
    location: &voom_store::repo::media::identity::FileLocation,
) -> Result<(voom_core::StorageRootId, voom_core::ProviderRelativeLocator), VoomError> {
    let (root, locator) = prepared_staging_address(record)?;
    let (actual_root, actual_locator) = location
        .rooted_address()
        .map_err(|error| VoomError::database_context("abort staging address", error))?;
    if location.file_version_id != intent.source_file_version_id
        || actual_root != root
        || actual_locator != &locator
    {
        return Err(VoomError::database(
            "abort staging differs from prepared identity".to_owned(),
        ));
    }
    if location.proof_kind.is_some() || location.proof_value.is_some() {
        return Err(VoomError::database(format!(
            "intent {} staging proof contradicts its proofless preparation",
            intent.id
        )));
    }
    if location.retired_at.is_some() && location.epoch <= intent.staging_location_epoch {
        return Err(VoomError::database(format!(
            "intent {} retired staging epoch did not advance",
            intent.id
        )));
    }
    // Direct retirement advances only the epoch; an address update also
    // advances it before retirement and may legitimately change observation time.
    let unchanged_observation_epoch = intent
        .staging_location_epoch
        .checked_add(u64::from(location.retired_at.is_some()));
    if Some(location.epoch) == unchanged_observation_epoch
        && location.observed_at != intent.requested_at
    {
        return Err(VoomError::database(format!(
            "intent {} staging observation differs from its preparation",
            intent.id
        )));
    }
    Ok((root, locator))
}

pub(super) async fn guard_retired_staging_in_tx(
    tx: &mut StoreTx<'_>,
    intent: &ArtifactCommitIntent,
    prepared_address: &(voom_core::StorageRootId, voom_core::ProviderRelativeLocator),
) -> Result<(), VoomError> {
    let live =
        voom_store::repo::media::identity::SqliteIdentityRepo::find_live_file_location_at_in_tx(
            tx,
            prepared_address.0,
            &prepared_address.1,
        )
        .await?;
    if live.is_some_and(|live| live.file_version_id == intent.source_file_version_id) {
        return Err(VoomError::database(format!(
            "intent {} retired staging pin has a live replacement at its prepared address",
            intent.id
        )));
    }
    Ok(())
}

pub(super) async fn recover_commit(
    cp: &ControlPlane,
    artifact_handle_id: voom_core::ArtifactHandleId,
) -> Result<CommitArtifactReport, VoomError> {
    let records = cp
        .artifacts()
        .list_commit_records(artifact_handle_id)
        .await?;
    let record = records
        .iter()
        .find(|record| {
            matches!(
                record.state,
                ArtifactCommitState::Pending | ArtifactCommitState::RecoveryRequired
            )
        })
        .cloned()
        .ok_or_else(|| {
            VoomError::Conflict(format!(
                "artifact_handle {artifact_handle_id} has no non-terminal commit to recover"
            ))
        })?;
    let (intent, extraction_group) = {
        let mut tx = begin_read_only(&cp.pool, "recovery: recover_commit").await?;
        let intent = cp
            .artifact_commit_intents()
            .get_by_commit_record_in_tx(&mut tx, record.id)
            .await?
            .ok_or_else(|| {
                VoomError::database(format!(
                    "artifact commit {} has no fenced intent row",
                    record.id
                ))
            })?;
        let extraction_group = voom_store::repo::media::audio_extract_operations::SqliteAudioExtractOperationRepo::operation_for_commit_in_tx(&mut tx, record.id).await?.is_some();
        cp.commit_and_wake(tx).await?;
        (intent, extraction_group)
    };

    if extraction_group {
        return recover_extraction_group(cp, &record).await;
    }

    let receiptless = intent.receipt.is_none();
    match intent.state {
        // The `applying` journal is the sole mutation gate: no receipt means
        // the node never mutated, so aborting is safe even under an existing
        // fence (ADR 0074).
        ArtifactCommitIntentState::Pending | ArtifactCommitIntentState::Authorized
            if receiptless =>
        {
            abort_and_reprepare_report(cp, &record, &intent, intent.intent_epoch).await
        }
        ArtifactCommitIntentState::Authorized => {
            // A receipt-bearing authorized intent enters recovery_required
            // before classification (never silently on a timer).
            let mut tx = begin_write_first(&cp.pool, "recovery: recover_commit").await?;
            let now = cp.clock().now();
            cp.artifact_commit_intents()
                .mark_recovery_required_in_tx(&mut tx, intent.id, now)
                .await?;
            cp.commit_and_wake(tx).await?;
            classify_recovery_required(cp, record, intent).await
        }
        ArtifactCommitIntentState::RecoveryRequired => {
            classify_recovery_required(cp, record, intent).await
        }
        // A pending intent that somehow carries a receipt is a state-machine
        // impossibility; fail closed to the operator.
        ArtifactCommitIntentState::Pending => operator_required(&record, &intent),
        ArtifactCommitIntentState::Completed | ArtifactCommitIntentState::Aborted => {
            Err(VoomError::Conflict(format!(
                "artifact commit {} intent is already {}",
                record.id,
                intent.state.as_str()
            )))
        }
    }
}

/// Explicit operator recovery classifies the entire extraction. It never
/// supplies normal completion capabilities or lets one applied sibling publish
/// while another member is unresolved.
async fn recover_extraction_group(
    cp: &ControlPlane,
    requested: &ArtifactCommitRecord,
) -> Result<CommitArtifactReport, VoomError> {
    use voom_store::repo::media::audio_extract_operations::{
        AudioExtractOperationState, SqliteAudioExtractOperationRepo,
    };
    let mut tx = begin_read_then_write(&cp.pool, "recovery: extraction operation").await?;
    let now = cp.clock().now();
    let (operation, claim) =
        SqliteAudioExtractOperationRepo::operation_for_commit_in_tx(&mut tx, requested.id)
            .await?
            .ok_or_else(|| {
                VoomError::database("extraction recovery association disappeared".to_owned())
            })?;
    let members = read_extraction_members_in_tx(cp, &mut tx, &operation).await?;
    if operation.outputs.is_empty()
        || operation.outputs.len() > voom_worker_protocol::MAX_COMMIT_GROUP_OUTPUTS
        || !matches!(
            operation.operation.state,
            AudioExtractOperationState::Prepared | AudioExtractOperationState::RecoveryRequired
        )
        || claim.expires_at <= now
    {
        return Err(extraction_group_conflict(
            "extraction recovery requires the entire live prepared operation",
            &operation.operation,
        ));
    }
    let unresolved =
        classify_extraction_members_in_tx(cp, &mut tx, &operation, &members, now).await?;
    if unresolved {
        let error = extraction_group_conflict(
            "extraction recovery has an unresolved member; no outputs published",
            &operation.operation,
        );
        mark_extraction_recovery_in_tx(
            cp,
            &mut tx,
            operation.operation.id,
            &claim,
            &members,
            &error,
            now,
        )
        .await?;
        cp.commit_and_wake(tx).await?;
        return Err(error);
    }
    let outcome = crate::artifact::publication::finish_extraction_group_in_tx(
        cp, &mut tx, &operation, &claim, &members, now,
    )
    .await?;
    let result = outcome
        .results
        .iter()
        .find(|result| result.commit_record_id == requested.id)
        .ok_or_else(|| {
            VoomError::database("extraction recovery result omitted requested member".to_owned())
        })?;
    let report = CommitArtifactReport {
        commit_record_id: requested.id,
        artifact_handle_id: requested.artifact_handle_id,
        verification_id: requested.verification_id,
        target_path: std::path::PathBuf::from(&requested.target_path),
        temp_path: requested.temp_path.as_ref().map(std::path::PathBuf::from),
        state: ArtifactCommitState::Committed,
        result_file_version_id: Some(result.result_file_version_id),
        result_file_location_id: Some(result.result_file_location_id),
        recovery_required: None,
        target_may_exist: false,
    };
    cp.commit_and_wake(tx).await?;
    Ok(report)
}

/// A group refusal that names the `--operation-id` and `--dispatch-generation`
/// `voom artifact abandon-extraction-group` takes, so the operator needs no catalog query.
pub(super) fn extraction_group_conflict(
    reason: &str,
    operation: &voom_store::repo::media::audio_extract_operations::AudioExtractOperation,
) -> VoomError {
    VoomError::Conflict(format!(
        "{reason} (operation {}, generation {})",
        operation.id, operation.dispatch_generation
    ))
}

async fn mark_extraction_recovery_in_tx(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    operation_id: AudioExtractOperationId,
    claim: &voom_store::repo::media::audio_extract_operations::NewAudioExtractClaim,
    members: &[(ArtifactCommitIntent, ArtifactCommitRecord)],
    error: &VoomError,
    now: OffsetDateTime,
) -> Result<(), VoomError> {
    for (intent, record) in members {
        if intent.state == ArtifactCommitIntentState::Authorized {
            cp.artifact_commit_intents()
                .mark_recovery_required_in_tx(tx, intent.id, now)
                .await?;
        }
        cp.artifacts()
            .mark_commit_recovery_required_in_tx(
                tx,
                record.id,
                ArtifactCommitFailure {
                    failure_class: FailureClass::CommitFailure,
                    error_code: error.error_code(),
                    message: error.to_string(),
                    finished_at: now,
                },
                error.to_string(),
            )
            .await?;
    }
    voom_store::repo::media::audio_extract_operations::SqliteAudioExtractOperationRepo::mark_recovery_required_in_tx(tx, operation_id, claim,
            &voom_store::repo::media::audio_extract_operations::AudioExtractRecoveryFailure { error_code: error.error_code().as_str().to_owned(), message: error.to_string() }, now).await?;
    Ok(())
}

async fn read_extraction_members_in_tx(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    operation: &voom_store::repo::media::audio_extract_operations::AudioExtractOperationRecord,
) -> Result<Vec<(ArtifactCommitIntent, ArtifactCommitRecord)>, VoomError> {
    let mut members = Vec::with_capacity(operation.outputs.len());
    for output in &operation.outputs {
        let record_id = output.commit_record_id.ok_or_else(|| {
            VoomError::database("prepared extraction output has no commit".to_owned())
        })?;
        let record = cp
            .artifacts()
            .get_commit_record_in_tx(tx, record_id)
            .await?
            .ok_or_else(|| VoomError::database("extraction recovery commit missing".to_owned()))?;
        let intent = cp
            .artifact_commit_intents()
            .get_by_commit_record_in_tx(tx, record_id)
            .await?
            .ok_or_else(|| VoomError::database("extraction recovery intent missing".to_owned()))?;
        crate::artifact::publication::validate_verification_evidence_in_tx(
            cp,
            tx,
            intent.verification_id,
            record.id,
        )
        .await?;
        members.push((intent, record));
    }
    Ok(members)
}

/// Classify a `recovery_required` intent from its receipts.
async fn classify_recovery_required(
    cp: &ControlPlane,
    record: ArtifactCommitRecord,
    intent: ArtifactCommitIntent,
) -> Result<CommitArtifactReport, VoomError> {
    let applied = [
        intent.receipt.as_ref(),
        intent.supplemental_receipt.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|receipt| match receipt {
        CommitReceipt::Applied(applied) => Some(applied.clone()),
        _ => None,
    });
    if let Some(applied) = applied {
        if applied.observed.size_bytes != intent.expected_facts.size_bytes
            || applied.observed.content_hash != intent.expected_facts.content_hash
        {
            return operator_required(&record, &intent);
        }
        return finalize_recovered(cp, &record, &intent).await;
    }
    if let Some(CommitReceipt::OutcomeUnknown(supplemental)) = &intent.supplemental_receipt {
        // Positive not-applied evidence from the current owner's read-only
        // re-observation resolves the ambiguity: re-drive a fresh generation.
        if supplemental.reason == RESOLVED_NOT_APPLIED_REASON {
            return abort_and_reprepare_report(cp, &record, &intent, intent.intent_epoch).await;
        }
    }
    operator_required(&record, &intent)
}

/// Recovery-driven finalization: re-run the lineage safety gate, revalidate
/// the pinned scope for its authorized owner (moved ownership is drift), then
/// converge the intent (result version/location, retire staging, mark
/// committed + completed) in one transaction — no further byte mutation.
async fn finalize_recovered(
    cp: &ControlPlane,
    record: &ArtifactCommitRecord,
    intent: &ArtifactCommitIntent,
) -> Result<CommitArtifactReport, VoomError> {
    let mut tx = begin_read_then_write(&cp.pool, "recovery: finalize_recovered").await?;
    let now = cp.clock().now();
    guard_intent_scope_in_tx(cp, &mut tx, intent, intent.owner_node_id).await?;
    let source_asset_id =
        crate::artifact::commit::intent::intent_source_asset_id(cp, &mut tx, intent).await?;
    let gate_evaluated_lease_ids = evaluate_commit_safety_gate(
        cp,
        &mut tx,
        source_asset_id,
        intent.source_file_version_id,
        now,
    )
    .await?;
    let outcome = crate::artifact::commit::intent::converge_intent_in_tx(
        cp,
        &mut tx,
        intent,
        record,
        now,
        gate_evaluated_lease_ids,
    )
    .await?;
    cp.commit_and_wake(tx).await?;
    Ok(CommitArtifactReport {
        commit_record_id: outcome.commit_record_id,
        artifact_handle_id: record.artifact_handle_id,
        verification_id: record.verification_id,
        target_path: std::path::PathBuf::from(&record.target_path),
        temp_path: record.temp_path.as_ref().map(std::path::PathBuf::from),
        state: ArtifactCommitState::Committed,
        result_file_version_id: outcome.result_file_version_id,
        result_file_location_id: outcome.result_file_location_id,
        recovery_required: None,
        target_may_exist: false,
    })
}

/// Abort a classified intent and prepare a fresh successor generation in one
/// transaction, so the abort never commits without its successor. The
/// abort only lands when the intent is unchanged since the classification
/// snapshot: a receipt or supplemental receipt journaled in between bumps
/// `intent_epoch`, and the abort fails closed for a fresh `recover_commit`
/// classification instead of overriding a live node's mutation gate (the
/// epoch compare-and-set alone cannot see that, because it matches on the
/// re-read row's already-bumped epoch).
pub(super) async fn abort_and_reprepare_report(
    cp: &ControlPlane,
    record: &ArtifactCommitRecord,
    intent: &ArtifactCommitIntent,
    classified_intent_epoch: u64,
) -> Result<CommitArtifactReport, VoomError> {
    let now: OffsetDateTime = cp.clock().now();
    let mut tx = begin_read_then_write(&cp.pool, "recovery: abort_and_reprepare_report").await?;
    let current = cp
        .artifact_commit_intents()
        .require_intent_in_tx(&mut tx, intent.id)
        .await?;
    if current.intent_epoch != classified_intent_epoch {
        return Err(VoomError::Conflict(format!(
            "commit intent {} changed under recovery classification (now {} at epoch {}, \
             classified at epoch {}); re-run recovery",
            intent.id,
            current.state.as_str(),
            current.intent_epoch,
            classified_intent_epoch
        )));
    }
    cp.artifact_commit_intents()
        .mark_aborted_in_tx(&mut tx, intent.id, now)
        .await?;
    cp.artifacts()
        .mark_commit_failed_in_tx(
            &mut tx,
            record.id,
            ArtifactCommitFailure {
                failure_class: FailureClass::CommitFailure,
                error_code: ErrorCode::CommitFailure,
                message: format!(
                    "commit intent {} classified not-started; aborted for a fresh generation",
                    intent.id
                ),
                finished_at: now,
            },
        )
        .await?;
    // Abort releases the staged bytes' rooted address (spec step 1: retired at
    // finalize or abort).
    let location = cp
        .identity()
        .get_file_location_in_tx(&mut tx, intent.staging_location_id)
        .await?
        .filter(|location| location.retired_at.is_none());
    if let Some(location) = location {
        cp.identity()
            .retire_file_location_in_tx(&mut tx, intent.staging_location_id, now, location.epoch)
            .await?;
    }
    // The successor prepares on the same transaction: if it fails, dropping
    // the transaction rolls the abort back and the classified attempt stays
    // recoverable (#665).
    let prepared = prepare_commit_in_tx(
        cp,
        &mut tx,
        CommitArtifactInput {
            artifact_handle_id: record.artifact_handle_id,
            target_path: std::path::PathBuf::from(&record.target_path),
            placement_intent: record.placement_intent,
        },
        now,
    )
    .await
    .map_err(|error| match error {
        PrepareCommitError::PreMutation(report) => VoomError::CommitFailure(report.message),
        PrepareCommitError::AfterPending(error) => VoomError::CommitFailure(error.to_string()),
    })?;
    cp.commit_and_wake(tx).await?;
    Ok(CommitArtifactReport {
        commit_record_id: prepared.record.id,
        artifact_handle_id: prepared.record.artifact_handle_id,
        verification_id: prepared.record.verification_id,
        target_path: prepared.finalize.target_path.clone(),
        temp_path: None,
        state: prepared.record.state,
        result_file_version_id: None,
        result_file_location_id: None,
        recovery_required: None,
        target_may_exist: false,
    })
}

fn operator_required(
    record: &ArtifactCommitRecord,
    intent: &ArtifactCommitIntent,
) -> Result<CommitArtifactReport, VoomError> {
    Err(VoomError::Conflict(format!(
        "commit {} requires an operator: intent {} carries receipt {:?} and supplemental \
         receipt {:?} against expected facts {:?}; the record stays recovery_required",
        record.id,
        intent.id,
        intent.receipt.as_ref().map(CommitReceipt::kind_str),
        intent
            .supplemental_receipt
            .as_ref()
            .map(CommitReceipt::kind_str),
        intent.expected_facts,
    )))
}
/// A test/ops hook failed after the durable prepare: nothing has mutated and
/// the intent is still pending, so both rows terminate as a clean failure
/// (`aborted` intent, `failed` record) and the staged-bytes address is
/// released.
pub(super) async fn abort_prepared_after_hook_failure(
    cp: &ControlPlane,
    prepared: &crate::artifact::commit::PreparedCommit,
    err: VoomError,
) -> Result<CommitArtifactReport, crate::artifact::commit::CommitArtifactCommandError> {
    let now = cp.clock().now();
    let mut tx = begin_write_first(&cp.pool, "recovery: abort_prepared_after_hook_failure").await?;
    let _ = cp
        .artifact_commit_intents()
        .mark_aborted_in_tx(&mut tx, prepared.intent_id, now)
        .await;
    cp.artifacts()
        .mark_commit_failed_in_tx(
            &mut tx,
            prepared.record.id,
            ArtifactCommitFailure {
                failure_class: FailureClass::CommitFailure,
                error_code: err.error_code(),
                message: err.to_string(),
                finished_at: now,
            },
        )
        .await?;
    cp.commit_and_wake(tx).await?;
    Ok(durable_report(cp, prepared.record.id).await?)
}

/// Rebuild a report from the durable record only — the driver is byte-blind.
pub(super) async fn durable_report(
    cp: &ControlPlane,
    record_id: voom_core::ids::ArtifactCommitRecordId,
) -> Result<CommitArtifactReport, VoomError> {
    let record = cp
        .artifacts()
        .get_commit_record(record_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("artifact_commit_records {record_id}")))?;
    let target_path = std::path::PathBuf::from(&record.target_path);
    let recovery = (record.state == ArtifactCommitState::RecoveryRequired)
        .then(|| durable_recovery_report(&record));
    Ok(super::finalize::report_from_record(
        &record,
        &target_path,
        recovery,
    ))
}

/// Durable recovery evidence for the report payload. Existence flags describe
/// only what the record claims; live observation stays with inspection.
pub(super) fn durable_recovery_report(
    record: &ArtifactCommitRecord,
) -> super::CommitRecoveryReport {
    super::CommitRecoveryReport {
        recovery_reason: record.recovery_reason.clone().unwrap_or_default(),
        target_path: std::path::PathBuf::from(&record.target_path),
        target_exists: false,
        temp_path: record.temp_path.as_ref().map(std::path::PathBuf::from),
        temp_exists: false,
        staging_path: std::path::PathBuf::new(),
        staging_exists: false,
        result_file_version_id: record.result_file_version_id,
        result_file_location_id: record.result_file_location_id,
    }
}

async fn classify_extraction_members_in_tx(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    operation: &voom_store::repo::media::audio_extract_operations::AudioExtractOperationRecord,
    members: &[(ArtifactCommitIntent, ArtifactCommitRecord)],
    now: OffsetDateTime,
) -> Result<bool, VoomError> {
    let mut unresolved = false;
    for ((intent, record), output) in members.iter().zip(&operation.outputs) {
        if !matches!(
            intent.state,
            ArtifactCommitIntentState::Authorized | ArtifactCommitIntentState::RecoveryRequired
        ) || output.verification_id != Some(intent.verification_id)
            || output.artifact_handle_id != Some(intent.artifact_handle_id)
            || record.source_file_version_id != operation.operation.source_file_version_id
        {
            return Err(VoomError::Conflict(
                "extraction recovery member is not fully applied; operator classification required"
                    .to_owned(),
            ));
        }
        let matching_applied = [
            intent.receipt.as_ref(),
            intent.supplemental_receipt.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|receipt| {
            matches!(receipt, CommitReceipt::Applied(applied)
                if applied.observed.size_bytes == intent.expected_facts.size_bytes
                    && applied.observed.content_hash == intent.expected_facts.content_hash)
        });
        if !matching_applied {
            unresolved = true;
        }
        guard_intent_scope_in_tx(cp, tx, intent, intent.owner_node_id).await?;
        let source_asset =
            crate::artifact::commit::intent::intent_source_asset_id(cp, tx, intent).await?;
        evaluate_commit_safety_gate(cp, tx, source_asset, intent.source_file_version_id, now)
            .await?;
    }
    Ok(unresolved)
}
