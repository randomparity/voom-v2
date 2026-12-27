use crate::cases::cp;
use crate::workflow::coordinator::PhaseFile;
use crate::workflow::coordinator::dispositions::Disposition;
use std::collections::BTreeMap;
use std::future::Future;
use time::format_description::well_known::Iso8601;

use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{FileLocationId, FileVersionId, JobId, TicketOperation};
use voom_policy::load_policy_fixture;
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::tickets::{NewTicket, TicketState};
use voom_store::repo::execution::workflow_progress::{FileAdmissionTier, NewFileProgress};
use voom_store::repo::execution::workflow_summaries::{
    FilePhaseOutcome, NewFilePhaseSummary, NewFileRunStart,
};
use voom_store::repo::media::identity::NewFileLocation;
use voom_store::repo::media::identity::{
    DiscoveredFile, IngestOutcome, MediaSnapshot, NewFileVersion, ProducedBy,
};

use crate::cases::policy::compliance::ComplianceExecutionOptions;

use crate::workflow::coordinator::CoordinatorError;
use crate::workflow::coordinator::CoordinatorOutcome;
use crate::workflow::coordinator::PhaseBarrierRunInputs;
use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::PreparedResumeRunInputs;
use crate::workflow::coordinator::admission::FileAdmissionGate;
use crate::workflow::coordinator::phase_loop::PhaseLoop;
use crate::workflow::coordinator::planning::zero_phase_summary;
use crate::workflow::coordinator::resume::{ResumePreparation, ResumedJob};
use crate::workflow::coordinator::run_starts_for_files;

pub(super) const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

pub(super) async fn run_prepared_fresh_after_phase_plan<F, Fut>(
    cp: &crate::ControlPlane,
    inputs: PhaseBarrierRunInputs,
    options: ComplianceExecutionOptions,
    runtimes: crate::workflow::WorkerRuntimeRegistry,
    after_phase_plan: F,
) -> Result<CoordinatorOutcome, CoordinatorError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<(), voom_core::VoomError>>,
{
    let starts = run_starts_for_files(&inputs.files);
    let limit = options.file_window_limit()?;
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &inputs.files, limit)
        .await?;
    cp.workflow_progress()
        .admit_next_file(job.id, cp.clock().now())
        .await?
        .ok_or_else(|| voom_core::VoomError::Internal("test file was not admitted".to_owned()))?;
    let PhaseBarrierRunInputs {
        policy,
        context,
        base_draft,
        files,
    } = inputs;
    let result = PhaseLoop::new(
        cp,
        PhaseLoopInputs {
            job_id: job.id,
            policy,
            context,
            base_draft,
            files,
            seed_file_phases: Vec::new(),
            options,
            runtimes,
        },
        std::path::PathBuf::new(),
        None,
        FileAdmissionGate::new(),
    )
    .run_file_pipeline_after_phase_plan(after_phase_plan)
    .await;
    let result = match result {
        Ok(_) => panic!("fault-injected pipeline unexpectedly succeeded"),
        Err(failure) => {
            let summary = cp
                .workflow_summaries()
                .insert_summary(zero_phase_summary(job.id), cp.clock().now())
                .await?;
            Err(CoordinatorError {
                source: failure.source,
                partial: Some(CoordinatorOutcome {
                    job_id: job.id,
                    summary,
                    phases: Vec::new(),
                    file_phases: Vec::new(),
                    replacements: Vec::new(),
                }),
            })
        }
    };
    cp.finish_phase_barrier_job(job.id, result).await
}

pub(super) async fn run_prepared_resume_after_phase_plan<F, Fut>(
    cp: &crate::ControlPlane,
    inputs: PreparedResumeRunInputs,
    options: ComplianceExecutionOptions,
    runtimes: crate::workflow::WorkerRuntimeRegistry,
    after_phase_plan: F,
) -> Result<CoordinatorOutcome, CoordinatorError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<(), voom_core::VoomError>>,
{
    let PreparedResumeRunInputs {
        policy,
        context,
        base_draft,
        preparation:
            ResumePreparation {
                prior_job_id,
                files,
                finished: _,
                run_starts,
                history,
                seeds,
                terminal_progress,
                left_out: _,
                max_in_flight_files: _,
            },
    } = inputs;
    let limit = options.file_window_limit()?;
    let (job, seed_file_phases) = cp
        .open_resumed_file_job(
            &run_starts,
            history,
            seeds,
            &files,
            Some(ResumedJob {
                prior_job_id,
                terminal_progress,
            }),
            limit,
        )
        .await?;
    cp.workflow_progress()
        .admit_next_file(job.id, cp.clock().now())
        .await?
        .ok_or_else(|| voom_core::VoomError::Internal("test file was not admitted".to_owned()))?;
    let result = PhaseLoop::new(
        cp,
        PhaseLoopInputs {
            job_id: job.id,
            policy,
            context,
            base_draft,
            files,
            seed_file_phases: seed_file_phases.clone(),
            options,
            runtimes,
        },
        std::path::PathBuf::new(),
        None,
        FileAdmissionGate::new(),
    )
    .run_file_pipeline_after_phase_plan(after_phase_plan)
    .await;
    let result = match result {
        Ok(_) => panic!("fault-injected resume pipeline unexpectedly succeeded"),
        Err(failure) => {
            let summary = cp
                .workflow_summaries()
                .insert_summary(zero_phase_summary(job.id), cp.clock().now())
                .await?;
            Err(CoordinatorError {
                source: failure.source,
                partial: Some(CoordinatorOutcome {
                    job_id: job.id,
                    summary,
                    phases: Vec::new(),
                    file_phases: seed_file_phases,
                    replacements: Vec::new(),
                }),
            })
        }
    };
    cp.finish_phase_barrier_job(job.id, result).await
}

pub(super) async fn job_state(cp: &crate::ControlPlane, job_id: JobId) -> String {
    sqlx::query_scalar("SELECT state FROM jobs WHERE id = ?")
        .bind(i64::try_from(job_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

pub(super) fn reprobe_payload(video_codec: &str) -> Value {
    json!({
        "format": "sprint16-v1",
        "probe": { "provider": "ffprobe", "provider_version": "7.0" },
        "container": { "format_name": "mp4" },
        "streams": [
            {
                "id": "stream-0",
                "index": 0,
                "kind": "video",
                "codec_name": video_codec,
                "pixel_format": "yuv420p",
                "width": 1920,
                "height": 1080
            },
            {
                "id": "stream-1",
                "index": 1,
                "kind": "audio",
                "codec_name": "aac",
                "language": "eng"
            }
        ]
    })
}

/// Seed a fresh file asset + first version with a recorded snapshot, mirroring
/// the scan path. Returns the new version id.
pub(super) async fn seed_version(
    cp: &crate::ControlPlane,
    path: &str,
    hash: &str,
    payload: Value,
) -> FileVersionId {
    let (provider_relative_locator, content_hash, size_bytes) =
        materialize_source(cp, path, hash).await;
    let outcome = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator,
                content_hash,
                size_bytes,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    let IngestOutcome::NewFileAsset {
        file_version_id, ..
    } = outcome
    else {
        panic!("expected new file asset");
    };
    cp.record_media_snapshot(file_version_id, None, payload, T0)
        .await
        .unwrap();
    file_version_id
}

pub(super) async fn materialize_source(
    cp: &crate::ControlPlane,
    logical_path: &str,
    content_seed: &str,
) -> (voom_core::ProviderRelativeLocator, String, u64) {
    let rows = sqlx::query("PRAGMA database_list")
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap();
    let database_path: String = rows
        .iter()
        .find(|row| row.get::<String, _>("name") == "main")
        .unwrap()
        .get("file");
    let fixture_path = std::path::Path::new(&database_path)
        .parent()
        .unwrap()
        .join("rooted-fixtures")
        .join(logical_path.trim_start_matches('/'));
    std::fs::create_dir_all(fixture_path.parent().unwrap()).unwrap();
    let seed = content_seed.as_bytes();
    let bytes = (0..1024)
        .map(|index| seed[index % seed.len()])
        .collect::<Vec<_>>();
    std::fs::write(&fixture_path, &bytes).unwrap();
    (
        voom_store::test_support::test_relative_locator(&fixture_path.display().to_string()),
        format!("blake3:{}", blake3::hash(&bytes).to_hex()),
        u64::try_from(bytes.len()).unwrap(),
    )
}

pub(super) async fn latest_snapshot(
    cp: &crate::ControlPlane,
    version: FileVersionId,
) -> MediaSnapshot {
    cp.identity()
        .list_media_snapshots_by_version(version)
        .await
        .unwrap()
        .into_iter()
        .max_by_key(|snapshot| snapshot.id.0)
        .unwrap()
}

pub(super) fn payload_without_container() -> Value {
    json!({
        "format": "sprint16-v1",
        "probe": { "provider": "ffprobe", "provider_version": "7.0" },
        "streams": [
            { "id": "stream-0", "index": 0, "kind": "video", "codec_name": "h264" }
        ]
    })
}

pub(super) fn file_draft(
    slug: &str,
    snapshots: &[MediaSnapshot],
) -> voom_policy::PolicyInputSetDraft {
    voom_policy::PolicyInputSetDraft {
        slug: slug.to_owned(),
        display_name: slug.to_owned(),
        schema_version: 1,
        source_kind: voom_policy::PolicyInputSourceKind::Imported,
        created_at: T0,
        description: None,
        fixture_labels: vec![slug.replace('-', "_")],
        synthetic_targets: Vec::new(),
        media_snapshots: snapshots
            .iter()
            .enumerate()
            .map(|(index, snapshot)| {
                crate::media_snapshot::planning_input(u32::try_from(index + 1).unwrap(), snapshot)
            })
            .collect(),
        identity_evidence: Vec::new(),
        bundle_targets: Vec::new(),
        quality_profiles: Vec::new(),
        issues: Vec::new(),
    }
}

/// Build a single-phase compiled policy whose phase carries the given `on_error`
/// strategy. `CompiledPolicy::minimal_for_test` is `#[cfg(test)]`-private to
/// `voom-policy`, so this builds it from public fields instead.
pub(super) fn policy_with_on_error(
    strategy: Option<voom_policy::ErrorStrategy>,
) -> voom_policy::CompiledPolicy {
    voom_policy::CompiledPolicy {
        policy_name: "guarded".to_owned(),
        slug: "guarded".to_owned(),
        source_hash: "src-hash-onerr".to_owned(),
        schema_version: 2,
        metadata: std::collections::BTreeMap::new(),
        config: voom_policy::CompiledConfig::default(),
        phases: vec![voom_policy::CompiledPhase {
            name: "normalize".to_owned(),
            depends_on: Vec::new(),
            run_if: None,
            skip_if: None,
            on_error: strategy,
            operations: Vec::new(),
        }],
        phase_order: vec!["normalize".to_owned()],
        warnings: Vec::new(),
        provenance: voom_policy::PolicyProvenance::default(),
    }
}

pub(super) fn transcode_hevc_policy() -> voom_policy::CompiledPolicy {
    let source = load_policy_fixture("fixtures/policies/video-transcode-hevc.voom").unwrap();
    let mut policy = voom_policy::compile_policy(&source).unwrap().policy;
    let voom_policy::CompiledOperation::TranscodeVideo(operation) =
        &mut policy.phases[0].operations[0]
    else {
        panic!("fixture must compile to transcode video");
    };
    operation.resolved_profile = Some(voom_core::TranscodeVideoProfile::default_hevc());
    policy
}

/// Stores that the video step of `policy` kept the original of this version.
pub(super) async fn remember_kept(
    cp: &crate::ControlPlane,
    policy: &voom_policy::CompiledPolicy,
    version: FileVersionId,
    ticket_id: voom_core::TicketId,
) {
    let Some(voom_policy::CompiledOperation::TranscodeVideo(step)) =
        policy.phases[0].operations.first()
    else {
        unreachable!("the policy starts with a video step")
    };
    let record = voom_store::repo::execution::kept_originals::KeptOriginalRecord {
        file_version_id: version,
        settings: voom_plan::kept_video_settings(step.resolved_profile.as_ref().unwrap(), step)
            .unwrap(),
        kept: json!({"reason": "over_size_limit", "source_bytes": 1000, "result_bytes": 1100,
            "max_size_percent": 100}),
        ticket_id,
        created_at: T0,
    };
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    cp.kept_originals()
        .record_in_tx(&mut tx, &record)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

pub(super) fn policy_with_run_if(
    trigger: voom_policy::RunIfTrigger,
) -> voom_policy::CompiledPolicy {
    let mut policy = policy_with_on_error(None);
    policy.phases.insert(
        0,
        voom_policy::CompiledPhase {
            name: "inspect".to_owned(),
            depends_on: Vec::new(),
            run_if: None,
            skip_if: None,
            on_error: None,
            operations: Vec::new(),
        },
    );
    policy.phases[1].run_if = Some(voom_policy::CompiledRunIf {
        trigger,
        phase: "inspect".to_owned(),
    });
    policy.phase_order = vec!["inspect".to_owned(), "normalize".to_owned()];
    policy
}

pub(super) async fn open_workflow_job(cp: &crate::ControlPlane) -> JobId {
    cp.open_job(NewJob {
        kind: "synthetic.workflow".to_owned(),
        priority: 0,
        created_at: T0,
    })
    .await
    .unwrap()
    .id
}

pub(super) async fn latest_job_id(cp: &crate::ControlPlane) -> JobId {
    let id: i64 = sqlx::query_scalar("SELECT MAX(id) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    JobId(u64::try_from(id).unwrap())
}

pub(super) async fn job_ticket_count(cp: &crate::ControlPlane, job_id: JobId) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE job_id = ?")
        .bind(i64::try_from(job_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

pub(super) async fn job_lease_count(cp: &crate::ControlPlane, job_id: JobId) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM leases l \
         JOIN tickets t ON t.id = l.ticket_id WHERE t.job_id = ?",
    )
    .bind(i64::try_from(job_id.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap()
}

pub(super) async fn ticket_and_lease_event_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM events \
         WHERE subject_type IN ('ticket', 'lease')",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap()
}

pub(super) async fn assert_job_opened_then_failed_with_stale_reason(
    cp: &crate::ControlPlane,
    job_id: JobId,
) {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, payload FROM events \
         WHERE subject_type = 'job' AND subject_id = ? ORDER BY event_id",
    )
    .bind(i64::try_from(job_id.0).unwrap())
    .fetch_all(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "job.opened");
    assert_eq!(rows[1].0, "job.failed");
    assert!(rows[1].1.contains("stale identity evidence"));
}

pub(super) async fn artifact_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM artifact_handles")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

pub(super) async fn assert_active_version(
    cp: &crate::ControlPlane,
    lineage_version: FileVersionId,
    expected_active: FileVersionId,
) {
    assert_eq!(
        active_version_id(cp, lineage_version).await,
        expected_active
    );
}

pub(super) async fn active_version_id(
    cp: &crate::ControlPlane,
    lineage_version: FileVersionId,
) -> FileVersionId {
    let asset_id = cp
        .identity()
        .get_file_version(lineage_version)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let active = cp
        .identity()
        .get_active_version_with_snapshot(asset_id)
        .await
        .unwrap()
        .unwrap()
        .0;
    active.id
}

pub(super) async fn workflow_effect_counts(
    cp: &crate::ControlPlane,
    job_id: JobId,
) -> (i64, i64, i64) {
    let summaries = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_summaries WHERE job_id = ?")
        .bind(i64::try_from(job_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let phases =
        sqlx::query_scalar("SELECT COUNT(*) FROM workflow_phase_summaries WHERE job_id = ?")
            .bind(i64::try_from(job_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let file_phases =
        sqlx::query_scalar("SELECT COUNT(*) FROM workflow_file_phase_summaries WHERE job_id = ?")
            .bind(i64::try_from(job_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    (summaries, phases, file_phases)
}

pub(super) async fn record_run_start(
    cp: &crate::ControlPlane,
    job_id: JobId,
    branch_id: &str,
    version_id: FileVersionId,
    phase_ordinal: u32,
) {
    record_run_starts(
        cp,
        job_id,
        vec![NewFileRunStart {
            branch_id: branch_id.to_owned(),
            starting_file_version_id: version_id,
            starting_phase_ordinal: phase_ordinal,
        }],
    )
    .await;
}

pub(super) async fn record_run_starts(
    cp: &crate::ControlPlane,
    job_id: JobId,
    starts: Vec<NewFileRunStart>,
) {
    cp.workflow_summaries()
        .insert_file_run_starts(job_id, starts.clone())
        .await
        .unwrap();
    cp.workflow_progress()
        .insert_file_window(
            job_id,
            4,
            starts
                .iter()
                .enumerate()
                .map(|(input_ordinal, start)| NewFileProgress {
                    branch_id: start.branch_id.clone(),
                    input_ordinal: u32::try_from(input_ordinal).unwrap(),
                    admission_tier: FileAdmissionTier::Pending,
                    next_phase_ordinal: start.starting_phase_ordinal,
                })
                .collect(),
            T0,
        )
        .await
        .unwrap();
    for _ in &starts {
        cp.workflow_progress()
            .admit_next_file(job_id, T0)
            .await
            .unwrap()
            .unwrap();
    }
}

pub(super) async fn phase_file(
    cp: &crate::ControlPlane,
    version_id: FileVersionId,
    branch_id: &str,
) -> PhaseFile {
    let version = cp
        .identity()
        .get_file_version(version_id)
        .await
        .unwrap()
        .unwrap();
    let (active, snapshot) = cp
        .identity()
        .get_active_version_with_snapshot(version.file_asset_id)
        .await
        .unwrap()
        .unwrap();
    PhaseFile {
        asset_id: version.file_asset_id,
        version_id: active.id,
        snapshot,
        branch_id: branch_id.to_owned(),
        ordinal: 1,
        admission_tier: FileAdmissionTier::Pending,
        resume_ordinal: 0,
        phase_history: BTreeMap::new(),
        finished_before: false,
    }
}

/// Write a prior-job `(file, phase)` row. For a `Committed` outcome the DB CHECK
/// requires the produced version, its live location, and its reprobe snapshot, so
/// resolve all three from `produced_version`; `Skipped`/`Blocked` carry none.
pub(super) async fn record_file_phase(
    cp: &crate::ControlPlane,
    job_id: JobId,
    phase_ordinal: u32,
    branch_id: &str,
    outcome: FilePhaseOutcome,
    produced_version: Option<FileVersionId>,
) {
    let produced = if outcome == FilePhaseOutcome::Committed {
        let version = produced_version.unwrap();
        let location = cp
            .identity()
            .list_live_file_locations_by_version(version)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let snapshot = latest_snapshot(cp, version).await;
        (Some(version), Some(location.id), Some(snapshot.id))
    } else {
        (None, None, None)
    };
    cp.workflow_summaries()
        .upsert_file_phase_summary(
            NewFilePhaseSummary {
                job_id,
                phase_ordinal,
                branch_id: branch_id.to_owned(),
                ticket_ids: Vec::new(),
                produced_file_version_id: produced.0,
                produced_file_location_id: produced.1,
                artifact_handle_id: None,
                artifact_verification_id: None,
                reprobe_snapshot_id: produced.2,
                outcome,
            },
            T0,
        )
        .await
        .unwrap();
    let progress = cp
        .workflow_progress()
        .file_progress(job_id, branch_id)
        .await
        .unwrap();
    if progress.is_some_and(|row| row.next_phase_ordinal == phase_ordinal) {
        assert!(
            cp.workflow_progress()
                .advance_file_progress(job_id, branch_id, phase_ordinal, phase_ordinal + 1)
                .await
                .unwrap()
        );
    }
}

/// Append a transcode-produced version to `parent`'s asset, give it a live
/// location and a recorded snapshot, and return the new version id. The live
/// location is required because the resume backfill resolves `ProducedRefs`,
/// which reads `list_live_file_locations_by_version`.
pub(super) async fn advance_chain_tip(
    cp: &crate::ControlPlane,
    parent: FileVersionId,
    hash: &str,
    payload: Value,
) -> FileVersionId {
    let logical_path = format!("/lib/produced/{hash}.mkv");
    let (provider_relative_locator, content_hash, size_bytes) =
        materialize_source(cp, &logical_path, hash).await;
    let asset_id = cp
        .identity()
        .get_file_version(parent)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let version = cp
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash,
            size_bytes,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(parent),
            created_at: T0,
        })
        .await
        .unwrap();
    cp.create_file_location(NewFileLocation {
        file_version_id: version.id,
        storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
        provider_relative_locator,
        proof: None,
        observed_at: T0,
    })
    .await
    .unwrap();
    cp.record_media_snapshot(version.id, None, payload, T0)
        .await
        .unwrap();
    version.id
}

pub(super) fn assert_resume_incomplete(error: &voom_core::VoomError) {
    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(
        error.to_string().contains("resume state is incomplete"),
        "unexpected resume error: {error}"
    );
}

pub(super) async fn durable_resume_counts(cp: &crate::ControlPlane) -> (i64, i64, i64, i64, i64) {
    let jobs = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let events = sqlx::query_scalar("SELECT COUNT(*) FROM events")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let starts = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_file_run_starts")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let history = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_file_run_history")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let phases = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_file_phase_summaries")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    (jobs, events, starts, history, phases)
}

pub(super) fn synthetic_phase_file(version: u64) -> PhaseFile {
    PhaseFile {
        asset_id: voom_core::FileAssetId(version),
        version_id: FileVersionId(version),
        snapshot: voom_store::repo::media::identity::MediaSnapshot {
            id: voom_core::MediaSnapshotId(version),
            file_version_id: FileVersionId(version),
            probed_by: None,
            probed_at: T0,
            payload: json!({}),
        },
        branch_id: format!("branch-{version}"),
        ordinal: 1,
        admission_tier: FileAdmissionTier::Pending,
        resume_ordinal: 0,
        phase_history: BTreeMap::new(),
        finished_before: false,
    }
}

pub(super) async fn phase_node_ticket(
    cp: &crate::ControlPlane,
    job_id: JobId,
    phase_ordinal: u32,
    node: &str,
    version: u64,
    state: TicketState,
) -> voom_core::TicketId {
    let ticket = cp
        .create_ticket(NewTicket {
            job_id: Some(job_id),
            kind: TicketOperation::new("synthetic.workflow.operation.test").unwrap(),
            priority: 0,
            payload: json!({
                "workflow_id": format!("workflow-{}-phase-{phase_ordinal}", job_id.0),
                "node_id": format!("policy-node_{node}"),
                "rendered_payload": {"source_file_version_id": version}
            }),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    sqlx::query("UPDATE tickets SET state = ? WHERE id = ?")
        .bind(state.as_str())
        .bind(i64::try_from(ticket.id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    ticket.id
}

pub(super) fn planned(nodes: &[&str]) -> Disposition {
    Disposition::Planned {
        node_ids: nodes.iter().map(|n| (*n).to_owned()).collect(),
    }
}

pub(super) struct TerminalArtifact {
    pub(super) version_id: FileVersionId,
    pub(super) location_id: FileLocationId,
}

pub(super) async fn seed_terminal_artifact(
    cp: &crate::ControlPlane,
    source_path: &str,
    hash: &str,
    artifact_path: &std::path::Path,
) -> TerminalArtifact {
    let source = seed_version(cp, source_path, hash, reprobe_payload("h264")).await;
    let asset_id = cp
        .identity()
        .get_file_version(source)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let version = cp
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash: format!("{hash}-remux"),
            size_bytes: 2048,
            produced_by: ProducedBy::Remux,
            produced_from_version_id: Some(source),
            created_at: T0,
        })
        .await
        .unwrap();
    std::fs::create_dir_all(artifact_path.parent().unwrap()).unwrap();
    std::fs::write(artifact_path, format!("{hash}-bytes")).unwrap();
    let location = cp
        .create_file_location(NewFileLocation {
            file_version_id: version.id,
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
            provider_relative_locator: voom_store::test_support::test_relative_locator(
                &artifact_path.display().to_string(),
            ),
            proof: None,
            observed_at: T0,
        })
        .await
        .unwrap();
    TerminalArtifact {
        version_id: version.id,
        location_id: location.id,
    }
}

pub(super) async fn live_location_id(
    cp: &crate::ControlPlane,
    version: FileVersionId,
) -> FileLocationId {
    cp.identity()
        .list_live_file_locations_by_version(version)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id
}

#[tokio::test]
async fn selected_branch_ids_disambiguate_duplicate_basenames() {
    let (cp, _tmp) = cp().await;
    let v1 = seed_version(
        &cp,
        "/lib/a/movie.mkv",
        "hash-collide-1",
        reprobe_payload("h264"),
    )
    .await;
    let v2 = seed_version(
        &cp,
        "/lib/b/movie.mkv",
        "hash-collide-2",
        reprobe_payload("hevc"),
    )
    .await;

    let branch_ids = cp.selected_branch_ids(&[v1, v2]).await.unwrap();

    assert_eq!(
        branch_ids,
        vec![
            (v1, "a/movie.mkv".to_owned()),
            (v2, "b/movie.mkv".to_owned())
        ]
    );
}

/// #1311: three files were at one path, one after the other. The one that is there keeps the name.
#[tokio::test]
async fn selected_branch_ids_tell_files_apart_that_shared_a_path() {
    let (cp, _tmp) = cp().await;
    let mut versions = Vec::new();
    for hash in ["first", "second", "third"] {
        for &earlier in &versions {
            retire_locations(&cp, earlier).await;
        }
        versions.push(seed_version(&cp, "/lib/a/movie.mkv", hash, reprobe_payload("h264")).await);
    }
    let [first, second, third] = versions[..] else {
        unreachable!("three versions")
    };

    let live = cp.selected_branch_ids(&versions).await.unwrap();
    retire_locations(&cp, third).await;
    let gone = cp.selected_branch_ids(&versions).await.unwrap();

    let named = |ids: &[(FileVersionId, String)], owner: FileVersionId| {
        for (version, name) in ids {
            let expected = if *version == owner {
                "movie".to_owned()
            } else {
                format!("lib/a/movie.mkv (version {version})")
            };
            assert!(name.ends_with(&expected), "{version}: {name}");
        }
    };
    assert_eq!(live[1].0, second);
    named(&live, third);
    named(&gone, first);
}

async fn retire_locations(cp: &crate::ControlPlane, version: FileVersionId) {
    sqlx::query(
        "UPDATE file_locations SET retired_at = observed_at \
         WHERE file_version_id = ? AND retired_at IS NULL",
    )
    .bind(i64::try_from(version.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

#[tokio::test]
async fn selected_branch_ids_reject_duplicate_selected_versions() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/a/movie.mkv",
        "hash-duplicate-active",
        reprobe_payload("h264"),
    )
    .await;

    let err = cp
        .selected_branch_ids(&[version, version])
        .await
        .unwrap_err();

    assert_eq!(err.code(), "CONFIG_INVALID");
    assert!(err.to_string().contains("appears more than once"));
}

/// A rooted location that traverses a symlink is not an exact storage-owner
/// address. Promotion must reject it without moving bytes or repointing durable
/// state, even when the symlink resolves under the configured working directory.
#[tokio::test]
async fn promote_terminal_artifacts_rejects_symlinked_working_dir() {
    let (cp, _db) = cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();

    // A real working dir + output dir, and a symlink pointing at the real root.
    let real = root.join("real");
    let working = real.join(".committed").join("remux");
    std::fs::create_dir_all(&working).unwrap();
    let out_dir = real.join("out");
    let link = root.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    // A committed terminal artifact on disk, recorded at its SYMLINKED path.
    std::fs::write(working.join("Movie.mkv"), b"terminal-bytes").unwrap();
    let symlinked_value = link
        .join(".committed")
        .join("remux")
        .join("Movie.mkv")
        .display()
        .to_string();
    let seeded_bytes = std::fs::read(working.join("Movie.mkv")).unwrap();
    let facts_content_hash = format!("blake3:{}", blake3::hash(&seeded_bytes).to_hex());
    let facts_size_bytes = u64::try_from(seeded_bytes.len()).unwrap();
    let outcome = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    &symlinked_value,
                ),
                content_hash: facts_content_hash,
                size_bytes: facts_size_bytes,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    let IngestOutcome::NewFileAsset {
        file_version_id: version,
        ..
    } = outcome
    else {
        panic!("expected terminal artifact identity")
    };
    cp.record_media_snapshot(version, None, reprobe_payload("hevc"), T0)
        .await
        .unwrap();

    let output_dir = Some(out_dir.clone());

    let location_id = live_location_id(&cp, version).await;
    let error = cp
        .promote_terminal_artifacts(
            output_dir.as_deref(),
            &[location_id],
            std::path::Path::new(""),
            None,
        )
        .await
        .unwrap_err();

    assert!(
        error.to_string().contains("must not traverse a symlink"),
        "unexpected promotion error: {error}"
    );
    assert!(
        working.join("Movie.mkv").is_file(),
        "rejected promotion must leave the terminal artifact in place"
    );
    assert!(!out_dir.join("Movie.mkv").exists());
    let location = cp
        .identity()
        .list_live_file_locations_by_version(version)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(
        location.rooted_address().unwrap().1,
        &voom_store::test_support::test_relative_locator(&symlinked_value),
        "rejected promotion must not repoint the chain tip location"
    );
}

/// A whole-library run over two sources that share a basename across
/// subdirectories must not collide at promotion (issue #197): each terminal
/// artifact lands under `--output-dir` mirroring its source's path relative to
/// the run's common root. A flat-by-basename promotion would move both to the
/// same destination and fail the run after the transcodes already ran.
#[tokio::test]
async fn promote_terminal_artifacts_mirrors_source_subtree_for_duplicate_basenames() {
    let (cp, _db) = cp().await;
    voom_store::test_support::set_test_storage_root_self_defaults(cp.pool_for_test())
        .await
        .unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let working = root.join(".committed").join("remux");
    let out_dir = root.join("out");

    // Two assets whose ORIGINAL sources live in different subdirs but share the
    // basename `episode.mkv`.
    let mut tips = Vec::new();
    for season in ["S01", "S02"] {
        let source = format!("/library/{season}/episode.mkv");
        let v1 = seed_version(
            &cp,
            &source,
            &format!("hash-{season}"),
            reprobe_payload("h264"),
        )
        .await;
        let asset_id = cp
            .identity()
            .get_file_version(v1)
            .await
            .unwrap()
            .unwrap()
            .file_asset_id;
        // The terminal (chain-tip) artifact, committed into a per-source working
        // subdir (matching the commit-uniqueness layout).
        let v2 = cp
            .create_file_version(NewFileVersion {
                file_asset_id: asset_id,
                content_hash: format!("hash-{season}-remux"),
                size_bytes: 2048,
                produced_by: ProducedBy::Remux,
                produced_from_version_id: Some(v1),
                created_at: T0,
            })
            .await
            .unwrap();
        let artifact_dir = working.join(format!("v{}", v2.id.0));
        std::fs::create_dir_all(&artifact_dir).unwrap();
        let artifact_path = artifact_dir.join("episode.remux.mkv");
        std::fs::write(&artifact_path, format!("{season}-bytes")).unwrap();
        cp.create_file_location(NewFileLocation {
            file_version_id: v2.id,
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
            provider_relative_locator: voom_store::test_support::test_relative_locator(
                &artifact_path.display().to_string(),
            ),
            proof: None,
            observed_at: T0,
        })
        .await
        .unwrap();
        let source_dir = cp
            .asset_source_path(asset_id)
            .await
            .unwrap()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        tips.push((season, v2.id, source_dir));
    }

    let output_dir = Some(out_dir.clone());

    let mut location_ids = Vec::new();
    for (_, vid, _) in &tips {
        location_ids.push(live_location_id(&cp, *vid).await);
    }
    let source_root = tips[0].2.parent().unwrap().to_path_buf();
    for ((_, _, source_dir), location_id) in tips.iter().zip(location_ids) {
        cp.promote_terminal_artifacts(
            output_dir.as_deref(),
            &[location_id],
            &source_root,
            Some(source_dir),
        )
        .await
        .unwrap();
    }

    for (season, vid, _) in tips {
        let promoted = out_dir.join(season).join("episode.mkv");
        assert!(
            promoted.is_file(),
            "terminal artifact for {season} must be promoted under its source subtree at {}",
            promoted.display()
        );
        let location = cp
            .identity()
            .list_live_file_locations_by_version(vid)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            location.rooted_address().unwrap().1,
            &voom_store::test_support::test_relative_locator(&promoted.display().to_string()),
            "the {season} chain tip must repoint to the mirrored promoted path"
        );
    }
}

#[tokio::test]
async fn promote_terminal_artifacts_ignores_unscoped_working_dir_artifacts() {
    let (cp, _db) = cp().await;
    voom_store::test_support::set_test_storage_root_self_defaults(cp.pool_for_test())
        .await
        .unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let working = root.join(".committed").join("remux");
    let out_dir = root.join("out");

    let first_path = working.join("run-a").join("Movie.remux.mkv");
    let second_path = working.join("run-b").join("Other.remux.mkv");
    let first =
        seed_terminal_artifact(&cp, "/library/run-a/Movie.mkv", "hash-run-a", &first_path).await;
    let second =
        seed_terminal_artifact(&cp, "/library/run-b/Other.mkv", "hash-run-b", &second_path).await;
    let output_dir = Some(out_dir.clone());

    cp.promote_terminal_artifacts(
        output_dir.as_deref(),
        &[first.location_id],
        std::path::Path::new(""),
        None,
    )
    .await
    .unwrap();

    assert!(
        out_dir.join("Movie.mkv").is_file(),
        "scoped location should promote"
    );
    assert!(
        second_path.is_file(),
        "unscoped location {} must stay in the working dir",
        second_path.display()
    );
    let second_location = cp
        .identity()
        .list_live_file_locations_by_version(second.version_id)
        .await
        .unwrap()
        .into_iter()
        .find(|location| location.id == second.location_id)
        .unwrap();
    assert_eq!(
        second_location.rooted_address().unwrap().1,
        &voom_store::test_support::test_relative_locator(&second_path.display().to_string())
    );
}

/// ADR 0097: promotion resolves the durable output root from the artifact's own
/// root's `default_output_root_id`. Here that output root is a distinct root
/// and the artifact's root names no staging default, so the promotion lands on
/// the output root only if `promote_artifact` takes the output route — the
/// staging route fails closed and the removed fallback would record the
/// artifact's own root.
#[tokio::test]
async fn promotion_resolves_the_artifact_roots_own_output_default() {
    use voom_core::{NodeId, ProviderLocator, StorageProviderKind};
    use voom_store::repo::library::library_roots::{
        HiddenFilePolicy, LibraryRootUpdate, LibraryScanMode, NewLibraryRoot, SymlinkPolicy,
    };

    let (cp, _db) = cp().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let working = root.join(".committed").join("remux");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let locator = out_dir.display().to_string();
    let output_root = cp
        .create_library_root(NewLibraryRoot {
            library_id: voom_core::LibraryId(9_000_001),
            owner_node_id: NodeId(9_000_001),
            provider_kind: StorageProviderKind::LocalFilesystem,
            provider_locator: ProviderLocator::new(locator.clone()).unwrap(),
            display_locator: locator,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            extension_allowlist: Vec::new(),
            scan_mode: LibraryScanMode::ManualRecursive,
            symlink_policy: SymlinkPolicy::Reject,
            hidden_file_policy: HiddenFilePolicy::Ignore,
            max_depth: None,
            stability_seconds: 0,
            debounce_seconds: 0,
            default_output_root_id: None,
            default_staging_root_id: None,
            default_backup_root_id: None,
            enabled: true,
        })
        .await
        .unwrap();
    cp.activate_library_root(output_root.id, "promotion-output".to_owned())
        .await
        .unwrap();
    cp.update_library_root(
        voom_store::test_support::TEST_STORAGE_ROOT_ID,
        LibraryRootUpdate {
            default_output_root_id: Some(Some(output_root.id)),
            ..LibraryRootUpdate::default()
        },
    )
    .await
    .unwrap();
    let artifact_path = working.join("run-a").join("Movie.remux.mkv");
    let artifact = seed_terminal_artifact(
        &cp,
        "/library/run-a/Movie.mkv",
        "hash-run-a",
        &artifact_path,
    )
    .await;
    let output_dir = Some(out_dir.clone());

    cp.promote_terminal_artifacts(
        output_dir.as_deref(),
        &[artifact.location_id],
        std::path::Path::new(""),
        None,
    )
    .await
    .unwrap();

    let location = cp
        .identity()
        .list_live_file_locations_by_version(artifact.version_id)
        .await
        .unwrap()
        .into_iter()
        .find(|location| location.id == artifact.location_id)
        .unwrap();
    let (storage_root_id, relative) = location.rooted_address().unwrap();
    assert_eq!(storage_root_id, output_root.id);
    assert_eq!(relative.as_str(), "Movie.mkv");
    assert!(out_dir.join("Movie.mkv").is_file());
}

#[tokio::test]
async fn promote_terminal_artifacts_skips_non_tip_scoped_locations() {
    let (cp, _db) = cp().await;
    voom_store::test_support::set_test_storage_root_self_defaults(cp.pool_for_test())
        .await
        .unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let working = root.join(".committed").join("remux");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&working).unwrap();
    let old_path = working.join("old.mkv");
    std::fs::write(&old_path, b"old-bytes").unwrap();
    let old_version = seed_version(
        &cp,
        &old_path.display().to_string(),
        "hash-old-tip",
        reprobe_payload("h264"),
    )
    .await;
    let old_location_id = live_location_id(&cp, old_version).await;

    let asset_id = cp
        .identity()
        .get_file_version(old_version)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let new_version = cp
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash: "hash-new-tip".to_owned(),
            size_bytes: 2048,
            produced_by: ProducedBy::Remux,
            produced_from_version_id: Some(old_version),
            created_at: T0,
        })
        .await
        .unwrap();
    let new_path = working.join("new.mkv");
    std::fs::write(&new_path, b"new-bytes").unwrap();
    let new_location = cp
        .create_file_location(NewFileLocation {
            file_version_id: new_version.id,
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
            provider_relative_locator: voom_store::test_support::test_relative_locator(
                &new_path.display().to_string(),
            ),
            proof: None,
            observed_at: T0,
        })
        .await
        .unwrap();
    let output_dir = Some(out_dir.clone());

    cp.promote_terminal_artifacts(
        output_dir.as_deref(),
        &[old_location_id, new_location.id],
        std::path::Path::new(""),
        None,
    )
    .await
    .unwrap();

    assert!(
        old_path.is_file(),
        "non-tip scoped location should stay in the working dir"
    );
    assert!(
        out_dir.join("old.mkv").is_file(),
        "chain-tip scoped location should promote"
    );
}

#[tokio::test]
async fn branch_promotion_rejects_ordered_outputs_without_commit_evidence() {
    let (cp, _db) = cp().await;
    let job = cp
        .open_job(NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let source_version = seed_version(
        &cp,
        "/library/Movie.mkv",
        "hash-promotion-evidence",
        reprobe_payload("h264"),
    )
    .await;
    record_run_start(&cp, job.id, "movie", source_version, 0).await;
    let source_location = live_location_id(&cp, source_version).await;
    let source_snapshot = latest_snapshot(&cp, source_version).await;
    let ticket = cp
        .create_ticket(NewTicket {
            job_id: Some(job.id),
            kind: TicketOperation::new("synthetic.workflow.operation.extract").unwrap(),
            priority: 0,
            payload: json!({}),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tickets SET state = 'succeeded', result = ?, state_changed_at = ?, \
         epoch = epoch + 1 WHERE id = ?",
    )
    .bind(
        serde_json::to_string(&json!({
            "result_file_location_id": 101,
            "outputs": [
                {"result_file_location_id": 101},
                {"result_file_location_id": 102}
            ]
        }))
        .unwrap(),
    )
    .bind(T0.format(&Iso8601::DEFAULT).unwrap())
    .bind(i64::try_from(ticket.id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let rows = vec![
        voom_store::repo::execution::workflow_summaries::FilePhaseSummary {
            id: 1,
            job_id: job.id,
            phase_ordinal: 0,
            branch_id: "movie".to_owned(),
            ticket_ids: vec![ticket.id],
            produced_file_version_id: Some(source_version),
            produced_file_location_id: Some(source_location),
            artifact_handle_id: None,
            artifact_verification_id: None,
            reprobe_snapshot_id: Some(source_snapshot.id),
            outcome: FilePhaseOutcome::Committed,
            created_at: T0,
        },
    ];

    let error = cp
        .promotion_location_ids_for_branches(&rows, &["movie".to_owned()])
        .await
        .unwrap_err();

    assert!(
        error.to_string().contains("committed"),
        "promotion must fail closed when output locations have no commit evidence: {error}"
    );
}
