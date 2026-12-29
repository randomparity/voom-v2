//! `voom file explain`: how a file came to be, from what was stored at the time (ADR 0168).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use voom_core::{
    FileAssetId, FileVersionId, JobId, NormalizedTicketOperation, OperationKind, StorageRootId,
    TicketId, TicketOperation, VoomError, format_iso8601,
};
use voom_store::StoreTx;
use voom_store::repo::execution::file_history::{
    FileAtPath, PathRecord, RunRecord, VersionRecord, WorkRecord,
};
use voom_store::repo::execution::policy_decisions::RecordedDecision;
use voom_store::repo::execution::tool_runs::ToolRun;
use voom_store::tx::begin_read_only;

use super::check_original::{stored_check, ticket_kind};
use super::original_swaps::OriginalSwapInfo;
use voom_worker_protocol::{CheckFinishedFileResult, OriginalKeptReason, QualityReport};

use crate::ControlPlane;
use crate::kept_originals::is_original_kept;
use crate::workflow::plan::policy_bridge::policy_workflow_node_id;

const NOT_RECORDED: &str = "No command was recorded for this work. Commands are recorded for work \
     done after the upgrade that added this record.";

/// What to explain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainSubject {
    /// An absolute path as the owner node sees it.
    Path {
        path: String,
        root: Option<StorageRootId>,
    },
    /// The `VOOM_RECORD` number from a converted file.
    Record(TicketId),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileExplanation {
    /// The file and all related versions of it, newest first.
    pub versions: Vec<ExplainedVersion>,
    /// Each job's work on the file, newest first.
    pub runs: Vec<ExplainedRun>,
    /// The comparisons of a finished file with its original, newest first (ADR 0183).
    pub checks: Vec<ExplainedCheck>,
    /// How the converted file was scored, newest first (ADR 0189). `voom quality show` has the
    /// scores.
    pub scoring: Vec<ExplainedWork>,
    /// How the original was replaced and put back, oldest first (ADR 0184).
    pub replacements: Vec<OriginalSwapInfo>,
    /// The commands scans ran on the file.
    pub scan_commands: Vec<ExplainedCommand>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedCheck {
    /// Absent when the check gave no result.
    pub result: Option<CheckFinishedFileResult>,
    pub work: ExplainedWork,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedVersion {
    pub file_version_id: u64,
    pub produced_by: String,
    pub produced_from_version_id: Option<u64>,
    pub size_bytes: u64,
    pub content_hash: String,
    pub created_at: String,
    pub retired_at: Option<String>,
    pub paths: Vec<ExplainedPath>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedPath {
    pub storage_root_id: u64,
    pub path: String,
    pub retired_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedRun {
    pub job_id: u64,
    pub job_state: String,
    pub created_at: String,
    /// Policy name and version; absent for a job older than this record.
    pub policy: Option<String>,
    pub starting_file_version_id: u64,
    /// Newest first.
    pub phases: Vec<ExplainedPhase>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedPhase {
    pub ordinal: u32,
    pub name: Option<String>,
    /// The file and its probed facts when the phase was planned.
    pub planned_for: Option<PlannedFile>,
    /// In statement order; empty when no decisions were recorded.
    pub decisions: Vec<ExplainedDecision>,
    /// Newest first.
    pub work: Vec<ExplainedWork>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedFile {
    pub file_version_id: u64,
    pub media_snapshot_id: u64,
    pub facts: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedDecision {
    pub location: String,
    pub kind: String,
    pub outcome: String,
    pub reason: String,
    pub statement: Value,
    pub conditions: Value,
    pub settings: Option<Value>,
    /// The work this decision led to.
    pub records: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedWork {
    pub record: u64,
    pub operation: String,
    pub state: String,
    pub created_at: String,
    pub state_changed_at: String,
    pub source_file_version_id: Option<u64>,
    pub result_file_version_ids: BTreeSet<u64>,
    pub attempts: Vec<ExplainedAttempt>,
    pub failures: Vec<ExplainedFailure>,
    /// The commands that made a result this work took over from an earlier job.
    pub reused_commands: Vec<ExplainedCommand>,
    /// Set when this work ended with the original kept.
    pub original_kept: Option<ExplainedKept>,
    /// Set when this work had a quality target.
    pub quality: Option<ExplainedQuality>,
    pub note: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedKept {
    pub summary: String,
    /// The reason and the numbers it was decided on.
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedQuality {
    pub summary: String,
    /// Every try and every encode of the whole file, with the positions of the samples.
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedAttempt {
    pub lease_id: u64,
    pub worker_id: u64,
    pub state: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
    /// In the order they started.
    pub commands: Vec<ExplainedCommand>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedFailure {
    pub at: String,
    pub class: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainedCommand {
    pub run_id: String,
    pub purpose: String,
    pub tool: String,
    pub tool_version: Option<String>,
    /// The command as one line for a POSIX shell.
    pub command_line: String,
    pub program: String,
    pub args: Vec<String>,
    pub cuda_visible_devices: Option<String>,
    pub started_at: String,
    /// `false` when no result was received.
    pub finished: bool,
    pub duration_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub failure: Option<String>,
    pub log_tail: Option<String>,
}

impl ControlPlane {
    /// Explain a library file or delivered output, current or replaced.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown path or record, [`VoomError::Conflict`]
    /// when nodes have different files at the path, and database errors.
    pub async fn explain_file(
        &self,
        subject: &ExplainSubject,
    ) -> Result<FileExplanation, VoomError> {
        let mut tx = begin_read_only(&self.pool, "explain file").await?;
        let history = self.file_history();
        let (versions, up_to_job) = match subject {
            ExplainSubject::Path { path, root } => {
                let found = history.files_at_path_in_tx(&mut tx, path, *root).await?;
                let seeds = versions_at_path(path, &found)?;
                let versions = history.versions_in_tx(&mut tx, &seeds, true).await?;
                (versions, None)
            }
            ExplainSubject::Record(ticket_id) => {
                let ticket = history
                    .ticket_source_in_tx(&mut tx, *ticket_id)
                    .await?
                    .ok_or_else(|| {
                        VoomError::NotFound(format!(
                            "record {ticket_id} names no work on a file in this database"
                        ))
                    })?;
                let mut seeds = vec![ticket.file_version_id];
                if let Some(result) = &ticket.result {
                    let mut results = BTreeSet::new();
                    collect_results(result, &mut results);
                    seeds.extend(results.into_iter().map(FileVersionId));
                }
                let versions = history.versions_in_tx(&mut tx, &seeds, false).await?;
                (versions, Some(ticket.job_id))
            }
        };
        let version_ids: Vec<FileVersionId> = versions.iter().map(|version| version.id).collect();
        let mut runs = Vec::new();
        for run in history.runs_in_tx(&mut tx, &version_ids).await? {
            if up_to_job.is_none_or(|last: JobId| run.job_id <= last) {
                runs.push(self.explain_run(&mut tx, run, &version_ids).await?);
            }
        }
        let mut checks = Vec::new();
        let kind = ticket_kind(OperationKind::CheckFinishedFile)?;
        for work in history.checks_in_tx(&mut tx, &kind, &version_ids).await? {
            checks.push(ExplainedCheck {
                result: work.result.as_ref().map(stored_check).transpose()?,
                work: self.explain_work(&mut tx, &work).await?,
            });
        }
        let mut scoring = Vec::new();
        let kind = ticket_kind(OperationKind::ScoreQuality)?;
        for work in history.checks_in_tx(&mut tx, &kind, &version_ids).await? {
            scoring.push(self.explain_work(&mut tx, &work).await?);
        }
        let mut assets = BTreeSet::new();
        for id in &version_ids {
            assets.insert(self.file_version_in_tx(&mut tx, *id).await?.file_asset_id);
        }
        let assets: Vec<FileAssetId> = assets.into_iter().collect();
        let replacements = self.swap_infos_in_tx(&mut tx, Some(&assets)).await?;
        let scans = self
            .tool_runs()
            .list_scans_of_files_in_tx(&mut tx, &version_ids)
            .await?;
        Ok(FileExplanation {
            versions: versions.into_iter().map(ExplainedVersion::from).collect(),
            runs,
            checks,
            scoring,
            replacements,
            scan_commands: scans.into_iter().map(ExplainedCommand::from).collect(),
        })
    }

    async fn explain_run(
        &self,
        tx: &mut StoreTx<'_>,
        run: RunRecord,
        versions: &[FileVersionId],
    ) -> Result<ExplainedRun, VoomError> {
        let policy = self
            .policy_decisions()
            .job_policy_label_in_tx(tx, run.job_id)
            .await?;
        let decisions = self
            .policy_decisions()
            .list_for_branch_in_tx(tx, run.job_id, &run.branch_id)
            .await?;
        let work = self.file_history().work_in_tx(tx, &run, versions).await?;
        let mut ordinals: BTreeSet<u32> = decisions
            .iter()
            .map(|row| row.subject.phase_ordinal)
            .collect();
        ordinals.extend(work.iter().map(phase_ordinal));
        let mut phases = Vec::with_capacity(ordinals.len());
        for ordinal in ordinals.into_iter().rev() {
            let decisions: Vec<_> = decisions
                .iter()
                .filter(|row| row.subject.phase_ordinal == ordinal)
                .collect();
            let work: Vec<_> = work
                .iter()
                .filter(|work| phase_ordinal(work) == ordinal)
                .collect();
            phases.push(self.explain_phase(tx, ordinal, &decisions, &work).await?);
        }
        Ok(ExplainedRun {
            job_id: run.job_id.0,
            job_state: run.job_state,
            created_at: format_iso8601(run.created_at),
            policy,
            starting_file_version_id: run.starting_file_version_id.0,
            phases,
        })
    }

    async fn explain_phase(
        &self,
        tx: &mut StoreTx<'_>,
        ordinal: u32,
        decisions: &[&RecordedDecision],
        work: &[&WorkRecord],
    ) -> Result<ExplainedPhase, VoomError> {
        let planned_for = match decisions.first() {
            None => None,
            Some(first) => Some(PlannedFile {
                file_version_id: first.subject.file_version_id.0,
                media_snapshot_id: first.subject.media_snapshot_id.0,
                facts: self
                    .file_history()
                    .facts_in_tx(tx, first.subject.media_snapshot_id)
                    .await?,
            }),
        };
        let mut explained = Vec::with_capacity(work.len());
        for work in work {
            explained.push(self.explain_work(tx, work).await?);
        }
        Ok(ExplainedPhase {
            ordinal,
            name: decisions.first().map(|row| row.subject.phase_name.clone()),
            planned_for,
            decisions: decisions
                .iter()
                .map(|row| explain_decision(row, work))
                .collect(),
            work: explained,
        })
    }

    async fn explain_work(
        &self,
        tx: &mut StoreTx<'_>,
        work: &WorkRecord,
    ) -> Result<ExplainedWork, VoomError> {
        let history = self.file_history();
        let mut attempts = Vec::new();
        for attempt in history.attempts_in_tx(tx, work.ticket_id).await? {
            let commands = self
                .tool_runs()
                .list_for_lease_in_tx(tx, attempt.lease_id)
                .await?;
            attempts.push(ExplainedAttempt {
                lease_id: attempt.lease_id.0,
                worker_id: attempt.worker_id.0,
                state: attempt.state,
                started_at: format_iso8601(attempt.acquired_at),
                ended_at: attempt.released_at.map(format_iso8601),
                end_reason: attempt.release_reason,
                commands: commands.into_iter().map(ExplainedCommand::from).collect(),
            });
        }
        let failures = history
            .failures_in_tx(tx, work.ticket_id)
            .await?
            .into_iter()
            .map(|failure| ExplainedFailure {
                at: format_iso8601(failure.at),
                class: failure.class,
                reason: failure.reason,
            })
            .collect();
        let reused = self
            .tool_runs()
            .list_by_run_ids_in_tx(tx, &reused_run_ids(work.result.as_ref()))
            .await?;
        let operation = TicketOperation::from_stored(work.operation.clone(), "tickets.kind")?;
        let unrecorded = runs_a_tool(&operation)
            && work.state == "succeeded"
            && reused.is_empty()
            && attempts.iter().all(|attempt| attempt.commands.is_empty());
        let mut results = BTreeSet::new();
        if let Some(result) = &work.result {
            collect_results(result, &mut results);
        }
        Ok(ExplainedWork {
            record: work.ticket_id.0,
            operation: operation.normalize().matching_token().into_string(),
            state: work.state.clone(),
            created_at: format_iso8601(work.created_at),
            state_changed_at: format_iso8601(work.state_changed_at),
            source_file_version_id: work.source_file_version_id.map(|version| version.0),
            result_file_version_ids: results,
            attempts,
            failures,
            reused_commands: reused.into_iter().map(ExplainedCommand::from).collect(),
            original_kept: explain_kept(work.result.as_ref())?,
            quality: explain_quality(work.result.as_ref())?,
            note: unrecorded.then_some(NOT_RECORDED),
        })
    }
}

/// The versions found, unless they are files of different nodes.
pub(super) fn versions_at_path(
    path: &str,
    found: &[FileAtPath],
) -> Result<Vec<FileVersionId>, VoomError> {
    let Some(first) = found.first() else {
        return Err(VoomError::NotFound(format!(
            "no file is known at {path}; give the absolute path the owner node uses, and scan the \
             file first if it is new"
        )));
    };
    if found.iter().any(|file| file.owner_node != first.owner_node) {
        let roots: BTreeSet<String> = found
            .iter()
            .map(|file| {
                let node = file.owner_node.as_deref().unwrap_or("no node");
                format!("root {} on {node}", file.storage_root_id)
            })
            .collect();
        let roots = roots.into_iter().collect::<Vec<_>>().join(", ");
        return Err(VoomError::Conflict(format!(
            "several nodes have a file at {path}: {roots}; choose one with --root"
        )));
    }
    Ok(found.iter().map(|file| file.file_version_id).collect())
}

/// Workflow IDs end in `-phase-<ordinal>`.
fn phase_ordinal(work: &WorkRecord) -> u32 {
    work.workflow_id
        .as_deref()
        .and_then(|id| id.rsplit_once("-phase-"))
        .and_then(|(_, ordinal)| ordinal.parse().ok())
        .unwrap_or(0)
}

fn explain_decision(row: &RecordedDecision, work: &[&WorkRecord]) -> ExplainedDecision {
    let node = row.decision.node_id.as_deref().map(policy_workflow_node_id);
    let records = work
        .iter()
        .filter(|work| node.is_some() && work.node_id == node)
        .map(|work| work.ticket_id.0)
        .collect();
    ExplainedDecision {
        location: row.decision.location.clone(),
        kind: row.decision.kind.clone(),
        outcome: row.decision.outcome.clone(),
        reason: row.decision.reason.clone(),
        statement: row.decision.statement.clone(),
        conditions: row.decision.conditions.clone(),
        settings: row.decision.settings.clone(),
        records,
    }
}

fn explain_kept(result: Option<&Value>) -> Result<Option<ExplainedKept>, VoomError> {
    let Some(result) = result.filter(|result| is_original_kept(result)) else {
        return Ok(None);
    };
    let kept = OriginalKeptReason::deserialize(&result["kept"])
        .map_err(|error| VoomError::database_context("kept original of a ticket", error))?;
    Ok(Some(ExplainedKept {
        summary: kept.to_string(),
        details: result["kept"].clone(),
    }))
}

fn explain_quality(result: Option<&Value>) -> Result<Option<ExplainedQuality>, VoomError> {
    let Some((result, details)) = result.and_then(|result| Some((result, result.get("quality")?)))
    else {
        return Ok(None);
    };
    let report = QualityReport::deserialize(details)
        .map_err(|error| VoomError::database_context("quality report of a ticket", error))?;
    let original = result
        .pointer("/input_pre/size_bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| VoomError::database("a quality report without its source size"))?;
    Ok(Some(ExplainedQuality {
        summary: report.summary(original),
        details: details.clone(),
    }))
}

fn runs_a_tool(operation: &TicketOperation) -> bool {
    matches!(
        operation.normalize(),
        NormalizedTicketOperation::Known {
            kind: OperationKind::Remux
                | OperationKind::TranscodeVideo
                | OperationKind::TranscodeAudio
                | OperationKind::ExtractAudio
                | OperationKind::CheckFinishedFile
                | OperationKind::ScoreQuality
                | OperationKind::TakePictures,
            ..
        }
    )
}

fn reused_run_ids(result: Option<&Value>) -> Vec<String> {
    result
        .and_then(|result| result.get("reused_tool_run_ids"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// An extraction names one result for each of its outputs.
fn collect_results(value: &Value, found: &mut BTreeSet<u64>) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                match value.as_u64() {
                    Some(id) if name == "result_file_version_id" => {
                        found.insert(id);
                    }
                    _ => collect_results(value, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_results(item, found)),
        _ => {}
    }
}

impl From<VersionRecord> for ExplainedVersion {
    fn from(version: VersionRecord) -> Self {
        Self {
            file_version_id: version.id.0,
            produced_by: version.produced_by,
            produced_from_version_id: version.produced_from.map(|parent| parent.0),
            size_bytes: version.size_bytes,
            content_hash: version.content_hash,
            created_at: format_iso8601(version.created_at),
            retired_at: version.retired_at.map(format_iso8601),
            paths: version.paths.into_iter().map(ExplainedPath::from).collect(),
        }
    }
}

impl From<PathRecord> for ExplainedPath {
    fn from(path: PathRecord) -> Self {
        Self {
            storage_root_id: path.storage_root_id.0,
            path: path.path,
            retired_at: path.retired_at.map(format_iso8601),
        }
    }
}

impl From<ToolRun> for ExplainedCommand {
    fn from(run: ToolRun) -> Self {
        let command = run.command;
        let result = run.result;
        Self {
            run_id: run.run_id,
            purpose: command.purpose,
            tool: command.tool,
            tool_version: command.tool_version,
            command_line: command_line(
                command.cuda_visible_devices.as_deref(),
                &command.program,
                &command.args,
            ),
            program: command.program,
            args: command.args,
            cuda_visible_devices: command.cuda_visible_devices,
            started_at: format_iso8601(command.started_at),
            finished: result.is_some(),
            duration_ms: result.as_ref().map(|result| result.duration_ms),
            exit_code: result.as_ref().and_then(|result| result.exit_code),
            signal: result.as_ref().and_then(|result| result.signal),
            failure: result.as_ref().and_then(|result| result.failure.clone()),
            log_tail: result.map(|result| result.log_tail),
        }
    }
}

fn command_line(cuda_visible_devices: Option<&str>, program: &str, args: &[String]) -> String {
    let device =
        cuda_visible_devices.map(|devices| format!("CUDA_VISIBLE_DEVICES={}", shell_word(devices)));
    device
        .into_iter()
        .chain(std::iter::once(shell_word(program)))
        .chain(args.iter().map(|arg| shell_word(arg)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_word(word: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"_-./:=,+@%".contains(&byte);
    if !word.is_empty() && word.bytes().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
#[path = "explain_test.rs"]
mod tests;
