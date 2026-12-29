//! What the limits of a policy say about a converted file, and what the user decides about it
//! (ADR 0189).

use time::OffsetDateTime;
use voom_core::quality_score::QualityVerdict;
use voom_core::{
    FailureClass, FileAssetId, FileVersionId, JobId, StorageRootId, TicketId, VoomError,
    format_iso8601,
};
use voom_events::payload::TicketFailedTerminalPayload;
use voom_events::{Event, SubjectType};
use voom_store::StoreTx;
use voom_store::repo::execution::tickets::Ticket;
use voom_store::repo::issues::LowQualityIssueDraft;
use voom_store::repo::media::identity::FileVersion;
use voom_store::repo::media::quality_checks::{CheckLimits, QualityCheckRecord, QualityDecision};
use voom_store::tx::begin_read_then_write;

use super::check_original::Located;
use super::score_quality::{
    Decision, QualityCheck, ScorerState, misses, sort_worst_first, together, was_not_scored,
};
use crate::ControlPlane;
use crate::cases::policy::plans::deserialize_stored_compiled_policy;
use crate::cases::{append_event, commit_tx};

impl From<QualityDecision> for Decision {
    fn from(decision: QualityDecision) -> Self {
        Self {
            accepted: decision.accepted,
            decided_at: format_iso8601(decision.decided_at),
        }
    }
}

/// Whether a file can take the place of its original.
fn is_good(check: &QualityCheckRecord) -> bool {
    check.verdict == Some(QualityVerdict::Passed)
        || check.decision.is_some_and(|decision| decision.accepted)
}

fn needs_review(check: &QualityCheckRecord) -> bool {
    let limits = check.limits.as_ref();
    limits.is_some_and(|limits| limits.needs_review)
}

impl ControlPlane {
    /// The limits that apply to a file, and the version that they were set for. They are those of its
    /// newest check that had some, or those of the policy that made it. A file made from a converted
    /// one without limits of its own keeps the limits of that one, and what was found and decided:
    /// another step does not make its picture better.
    pub(super) async fn limits_of_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<(FileVersionId, CheckLimits)>, VoomError> {
        let checks = self.quality_checks();
        let mut version = self.file_version_in_tx(tx, version).await?;
        loop {
            let id = version.id;
            let check = checks.newest_with_limits_in_tx(tx, id, false).await?;
            if let Some(limits) = check.and_then(|check| check.limits) {
                return Ok(Some((id, limits)));
            }
            if let Some(policy) = self.policies().version_that_made_in_tx(tx, id).await? {
                let policy = deserialize_stored_compiled_policy(&policy)?;
                if let Some(limits) = policy.score_video().and_then(super::quality_in_run::limits) {
                    return Ok(Some((id, limits)));
                }
            }
            let Some(from) = version.produced_from_version_id else {
                return Ok(None);
            };
            let from = self.file_version_in_tx(tx, from).await?;
            if from.file_asset_id != version.file_asset_id {
                return Ok(None);
            }
            version = from;
        }
    }

    /// The newest check with limits that counts for a file; with `decided`, the newest with a verdict.
    pub(super) async fn check_that_counts_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
        decided: bool,
    ) -> Result<Option<QualityCheckRecord>, VoomError> {
        let Some((version, _)) = self.limits_of_in_tx(tx, version).await? else {
            return Ok(None);
        };
        let checks = self.quality_checks();
        checks.newest_with_limits_in_tx(tx, version, decided).await
    }

    /// Ends the checks of a file that no worker has started, because `reason`. Otherwise a check whose
    /// scorer is gone would keep the file in use for ever.
    pub(super) async fn end_waiting_checks_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
        reason: &str,
    ) -> Result<(), VoomError> {
        let now = self.clock().now();
        let checks = self.quality_checks();
        for id in checks.waiting_tickets_in_tx(tx, asset, now).await? {
            let ticket = self.tickets().get_in_tx(tx, id).await?;
            let ticket =
                ticket.ok_or_else(|| VoomError::database(format!("ticket {id} vanished")))?;
            let class = FailureClass::UserCancellation;
            self.end_waiting_ticket_in_tx(tx, &ticket, class, reason)
                .await?;
            self.fail_quality_check_in_tx(tx, id, reason).await?;
        }
        Ok(())
    }

    /// Ends a ticket that no worker has started. That needs no issue: it only fails to tell the user
    /// something about a file.
    pub(super) async fn end_waiting_ticket_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: &Ticket,
        class: FailureClass,
        reason: &str,
    ) -> Result<(), VoomError> {
        let now = self.clock().now();
        let attempt = ticket.attempt;
        let failed = self
            .tickets()
            .fail_ready_before_lease_in_tx(tx, ticket.id, attempt, attempt + 1, now)
            .await?;
        append_event(
            &self.events(),
            tx,
            SubjectType::Ticket,
            Some(ticket.id.0),
            now,
            Event::TicketFailedTerminal(TicketFailedTerminalPayload {
                ticket_id: ticket.id,
                attempt: failed.attempt,
                max_attempts: failed.max_attempts,
                reason: reason.to_owned(),
                class,
                issue_id: None,
            }),
        )
        .await?;
        Ok(())
    }

    /// Notes that the scorers of a failed `ticket` have no scores, and gives the check its verdict when
    /// it waited for no other.
    pub(crate) async fn fail_quality_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
        reason: &str,
    ) -> Result<(), VoomError> {
        let checks = self.quality_checks();
        let Some(check) = checks.of_ticket_in_tx(tx, ticket).await? else {
            return Ok(());
        };
        for scorer in &check.scorers {
            if scorer.ticket_id == ticket && scorer.scores.is_none() && scorer.failed.is_none() {
                checks
                    .record_failure_in_tx(tx, ticket, &scorer.scorer, reason)
                    .await?;
            }
        }
        self.settle_quality_check_in_tx(tx, ticket).await
    }

    /// Gives a check its verdict when `ticket` was the last that it waited for.
    pub(crate) async fn settle_quality_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
    ) -> Result<(), VoomError> {
        match self.quality_checks().of_ticket_in_tx(tx, ticket).await? {
            Some(check) => self.settle_check_in_tx(tx, check).await,
            None => Ok(()),
        }
    }

    pub(super) async fn settle_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        record: QualityCheckRecord,
    ) -> Result<(), VoomError> {
        if record.limits.is_none() || record.verdict.is_some() {
            return Ok(());
        }
        let version = record.file_version_id;
        let check = self.explained_check_in_tx(tx, record).await?;
        let mut states = check.scorers.iter().map(|scorer| &scorer.state);
        if states.any(|state| *state == ScorerState::Waiting) {
            return Ok(());
        }
        let found = misses(&check.limits, &check);
        let verdict = together(found.scorers.iter().map(|(_, verdict)| *verdict));
        let scorers: Vec<_> = found
            .scorers
            .iter()
            .map(|(s, v)| (s.as_str(), *v))
            .collect();
        self.quality_checks()
            .record_verdict_in_tx(tx, check.check, verdict, &scorers)
            .await?;

        // A check can be done before an older one.
        let newest = self
            .quality_checks()
            .newest_with_limits_in_tx(tx, version, true)
            .await?;
        if newest.is_some_and(|newest| newest.id != check.check) {
            return Ok(());
        }
        let now = self.clock().now();
        let version = self.file_version_in_tx(tx, version).await?;
        // The file can have been converted again after an earlier check. A check of an earlier version
        // says nothing about a later one.
        let asset = version.file_asset_id;
        let files = self.identity();
        let versions = files.list_file_versions_by_asset_in_tx(tx, asset).await?;
        for earlier in versions.iter().filter(|v| v.id <= version.id) {
            self.issues()
                .resolve_low_quality_in_tx(tx, earlier.id, now)
                .await?;
        }
        if verdict == QualityVerdict::Passed {
            return Ok(());
        }
        // A decision about the file, which is that about its newest version, must close the issue.
        let counts = match self.converted_in_tx(tx, asset).await? {
            Some((current, _)) => self.check_that_counts_in_tx(tx, current, true).await?,
            None => None,
        };
        if counts.is_none_or(|counts| counts.id != check.check) {
            return Ok(());
        }
        self.open_quality_issue_in_tx(tx, &version, &check, &found.text, now)
            .await
    }

    async fn open_quality_issue_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: &FileVersion,
        check: &QualityCheck,
        missed: &[String],
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        // A run has not delivered the converted file yet, so its path would be wrong soon.
        let original = FileVersionId(check.original_version_id);
        let original = self.live_path_in_tx(tx, original).await?;
        let path = original
            .map(|(path, _)| path)
            .or_else(|| check.path.clone())
            .unwrap_or_else(|| "a converted file".to_owned());
        let draft = LowQualityIssueDraft {
            file_version_id: version.id,
            file_asset_id: version.file_asset_id,
            priority_reason: format!("quality check {} was not passed", check.check),
            title: format!("Low quality: {path}"),
            body: missed.join("\n"),
        };
        self.issues()
            .open_low_quality_in_tx(tx, &draft, now)
            .await?;
        Ok(())
    }

    /// Refuses a replacement by a file whose policy wants a review, unless it passed or was accepted.
    pub(super) async fn require_good_quality_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        converted: &Located,
    ) -> Result<(), VoomError> {
        let (version, path) = (converted.version.id, &converted.path);
        let limits = self.limits_of_in_tx(tx, version).await?;
        if !limits.is_some_and(|(_, limits)| limits.needs_review) {
            return Ok(());
        }
        let refused = |reason: String| Err(VoomError::Conflict(reason));
        let Some(record) = self.check_that_counts_in_tx(tx, version, false).await? else {
            return refused(format!(
                "the quality of {path} is not known, and its policy sets limits for it; `voom \
                 quality score` finds out"
            ));
        };
        if is_good(&record) {
            return Ok(());
        }
        let check = self.explained_check_in_tx(tx, record).await?;
        if check.verdict.is_none() {
            return refused(format!(
                "quality check {} of {path} is not finished; try again when it is, or use `voom \
                 quality accept`",
                check.check
            ));
        }
        refused(format!(
            "{path} did not pass its quality limits: {}; `voom quality accept` lets it replace \
             the original, `voom quality reject` keeps the original",
            check.missed.join("; ")
        ))
    }

    /// The newest check of a converted file that has a verdict, when the user still has to decide
    /// about it.
    pub(super) async fn undecided_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<u64>, VoomError> {
        let check = self.check_that_counts_in_tx(tx, version, true).await?;
        let check = check.filter(|check| needs_review(check) && !is_good(check));
        Ok(check.map(|check| check.id))
    }

    /// What can be done about a file that did not pass.
    pub(super) async fn advice_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        check: &QualityCheck,
    ) -> Result<Option<String>, VoomError> {
        let is_bad = check.verdict.is_some_and(|v| v != QualityVerdict::Passed);
        if !is_bad || check.decision.is_some() {
            return Ok(None);
        }
        let version = FileVersionId(check.file_version_id);
        let asset = self.file_version_in_tx(tx, version).await?.file_asset_id;
        let swap = self.original_swaps().latest_in_tx(tx, asset).await?;
        let is_replaced = swap.is_some_and(|swap| swap.is_replaced());
        Ok(Some(if is_replaced {
            "the original was replaced; `voom original undo` puts it back while it is held, and \
             `voom quality accept` keeps the converted file"
                .to_owned()
        } else {
            "`voom quality accept` keeps the converted file, `voom quality reject` the original"
                .to_owned()
        }))
    }

    /// The files of a job that did not pass, and that nobody has decided about. An earlier run or a
    /// command can have asked for the scores.
    pub(crate) async fn low_quality_of_job(
        &self,
        job: JobId,
    ) -> Result<Vec<QualityCheck>, VoomError> {
        let mut low = Vec::new();
        for verdict in [QualityVerdict::Low, QualityVerdict::NotScored] {
            low.extend(
                self.list_quality_checks(Some(job), &[], Some(verdict))
                    .await?,
            );
        }
        low.retain(|check| check.decision.is_none());
        sort_worst_first(&mut low, &[]);
        Ok(low)
    }

    /// Records that the user is content with the converted file at `path`, or of the original there. A
    /// check that no worker has started ends.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when the file has no check with limits,
    /// [`VoomError::Conflict`] when a worker is at its check, and database errors.
    pub async fn accept_quality(
        &self,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<QualityCheck, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "accept quality").await?;
        let version = self.finished_version_in_tx(&mut tx, path, root).await?;
        let asset = self
            .file_version_in_tx(&mut tx, version)
            .await?
            .file_asset_id;
        self.end_waiting_checks_in_tx(&mut tx, asset, "the file was accepted before it was scored")
            .await?;
        let record = self
            .check_that_counts_in_tx(&mut tx, version, false)
            .await?;
        let record = record.ok_or_else(|| {
            VoomError::NotFound(format!(
                "{path} has no quality check with limits, so there is nothing to accept"
            ))
        })?;
        if record.verdict.is_none() {
            return Err(VoomError::Conflict(format!(
                "quality check {} of {path} is not finished; try again when it is",
                record.id
            )));
        }
        let now = self.clock().now();
        self.issues()
            .resolve_low_quality_in_tx(&mut tx, record.file_version_id, now)
            .await?;
        let check = self.decide_in_tx(&mut tx, record.id, true, now).await?;
        commit_tx(tx).await?;
        Ok(check)
    }

    /// Records that the user does not want the converted file at `path`, or of the original there. The
    /// original stays, and later runs leave it alone. The converted file is not deleted; the result
    /// names it. A check that no worker has started ends.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when the file was not scored, [`VoomError::Conflict`] when the
    /// original is not at its place or the file is in use, and database errors.
    pub async fn reject_quality(
        &self,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<QualityCheck, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "reject quality").await?;
        let version = self.finished_version_in_tx(&mut tx, path, root).await?;
        let record = self.shown_check_in_tx(&mut tx, version).await?;
        let record = record.ok_or_else(|| was_not_scored(path))?;
        let asset = self
            .file_version_in_tx(&mut tx, version)
            .await?
            .file_asset_id;
        let swaps = self.original_swaps();
        let swap = swaps.latest_in_tx(&mut tx, asset).await?;
        if let Some(swap) = swap.filter(|swap| swap.is_replaced() || swap.state.is_moving()) {
            return Err(VoomError::Conflict(format!(
                "the original of {path} was replaced already (replacement {}); `voom original \
                 undo` puts it back",
                swap.id
            )));
        }
        let original = record.original_version_id;
        if self.live_in_tx(&mut tx, original).await?.is_empty() {
            return Err(VoomError::Conflict(format!(
                "the original of {path} is not there any more, so the converted file stays"
            )));
        }
        self.end_waiting_checks_in_tx(&mut tx, asset, "the file was rejected before it was scored")
            .await?;
        if let Some(work) = swaps.work_on_file_in_tx(&mut tx, asset).await? {
            return Err(VoomError::Conflict(format!(
                "{work} still works on this file; try again when that is done"
            )));
        }
        let now = self.clock().now();
        let check = self.decide_in_tx(&mut tx, record.id, false, now).await?;
        self.retire_conversions_in_tx(&mut tx, original, asset, now)
            .await?;
        commit_tx(tx).await?;
        Ok(check)
    }

    async fn decide_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        check: u64,
        accepted: bool,
        decided_at: OffsetDateTime,
    ) -> Result<QualityCheck, VoomError> {
        let decision = QualityDecision {
            accepted,
            decided_at,
        };
        let checks = self.quality_checks();
        checks.decide_in_tx(tx, check, decision).await?;
        let record = checks.get_in_tx(tx, check).await?;
        let record =
            record.ok_or_else(|| VoomError::database(format!("quality check {check} vanished")))?;
        self.explained_check_in_tx(tx, record).await
    }
}

#[cfg(test)]
#[path = "quality_verdicts_test.rs"]
mod tests;
