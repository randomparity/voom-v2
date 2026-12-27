use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{OperationKind, TicketId, TicketOperation, WorkerKind};
use voom_events::EventKind;
use voom_plan::PlanOperationKind;
use voom_policy::{FixtureName, load_fixture, load_policy_fixture};
use voom_store::repo::execution::tickets::NewTicket;
use voom_store::repo::execution::workers::{NewCapability, NewGrant};
use voom_store::repo::execution::workflow_progress::{
    FileAdmissionTier, FileProgress, FileProgressState,
};
use voom_store::repo::execution::workflow_summaries::FilePhaseOutcome;
use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};
use voom_test_support::worker::cargo_bin_or_build;

use crate::cases::policy::policy_inputs::{PolicyInputFromScanInput, WholeScanInput};
use crate::cases::workers::RegisterWorkerInput;
use crate::cases::{count, cp, transcodable_input};
use crate::workflow::WorkerRuntimeRegistry;
use crate::workflow::execution::executor::WorkflowExecutorOptions;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

fn file_progress(branch_id: &str, state: FileProgressState) -> FileProgress {
    FileProgress {
        job_id: voom_core::JobId(1),
        branch_id: branch_id.to_owned(),
        input_ordinal: 0,
        admission_tier: FileAdmissionTier::Pending,
        state,
        // A resume puts a finished file whose result is lost back to the first phase.
        next_phase_ordinal: u32::from(state == FileProgressState::Terminal),
        admitted_at: None,
        terminal_at: None,
    }
}

#[test]
fn progress_counts_of_a_finished_run_use_the_latest_outcome_per_file() {
    let mut files = ["a.mkv", "b.mkv", "c.mkv", "lost.mkv"]
        .map(|branch| file_progress(branch, FileProgressState::Terminal));
    files[3].next_phase_ordinal = 0;
    let counts = super::progress_counts(
        &files,
        [
            ("a.mkv", 1, FilePhaseOutcome::Committed),
            ("a.mkv", 0, FilePhaseOutcome::Skipped),
            ("b.mkv", 0, FilePhaseOutcome::Blocked),
            ("c.mkv", 0, FilePhaseOutcome::Skipped),
            ("lost.mkv", 0, FilePhaseOutcome::Committed),
        ],
    );
    assert_eq!(
        counts,
        super::ProgressCountsView {
            total: 4,
            completed: 1,
            failed: 2,
            skipped: 1,
            remaining: 0,
        }
    );
}

#[test]
fn progress_counts_of_an_aborted_run_cover_files_that_did_not_finish() {
    let files = [
        file_progress("finished.mkv", FileProgressState::Terminal),
        file_progress("committed-first-phase.mkv", FileProgressState::Active),
        file_progress("undelivered.mkv", FileProgressState::Terminalizing),
        file_progress("blocked.mkv", FileProgressState::Active),
        file_progress("not-started.mkv", FileProgressState::Pending),
    ];
    let counts = super::progress_counts(
        &files,
        [
            ("finished.mkv", 0, FilePhaseOutcome::Verified),
            ("committed-first-phase.mkv", 0, FilePhaseOutcome::Committed),
            ("undelivered.mkv", 0, FilePhaseOutcome::Skipped),
            ("blocked.mkv", 0, FilePhaseOutcome::Blocked),
        ],
    );
    assert_eq!(
        counts,
        super::ProgressCountsView {
            total: 5,
            completed: 1,
            failed: 1,
            skipped: 0,
            remaining: 3,
        }
    );
}

#[test]
fn compliance_execution_defaults_to_four_in_flight_files() {
    assert_eq!(
        super::ComplianceExecutionOptions::default().max_in_flight_files,
        4
    );
}

#[test]
fn compliance_execution_defaults_to_fifteen_minute_accelerator_recovery() {
    assert_eq!(
        super::ComplianceExecutionOptions::default().accelerator_unavailable_timeout,
        Duration::from_secs(super::DEFAULT_ACCELERATOR_UNAVAILABLE_TIMEOUT_SECONDS)
    );
}

#[test]
fn compliance_options_convert_keeps_the_accelerator_wait_and_rest_default() {
    let options = super::ComplianceExecutionOptions {
        prior_job_id: None,
        max_in_flight_files: 7,
        accelerator_unavailable_timeout: Duration::from_secs(700),
        output_dir: Some(PathBuf::from("/srv/out")),
        safety_policy_slug: None,
        retest: false,
        replace_originals: true,
    };

    let converted = WorkflowExecutorOptions::from(options);
    // Non-path fields still flow through; everything else stays at defaults.
    let workflow_defaults = WorkflowExecutorOptions::default();
    assert_eq!(
        converted.queue.accelerator_unavailable_timeout,
        Duration::from_secs(700)
    );
    assert_eq!(
        converted.queue.max_attempts,
        workflow_defaults.queue.max_attempts
    );
    assert_eq!(
        converted.timing.lease_ttl,
        workflow_defaults.timing.lease_ttl
    );
}

async fn seed_noncompliant(
    cp: &crate::ControlPlane,
) -> (
    voom_core::PolicyVersionId,
    voom_core::PolicyInputSetId,
    voom_core::PolicyDocumentId,
) {
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created_policy = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set(
            load_fixture(FixtureName::SyntheticNoncompliantTranscodeNeeded).unwrap(),
        )
        .await
        .unwrap();
    (
        created_policy.version.id,
        input.id,
        created_policy.document.id,
    )
}

async fn seed_blocked(
    cp: &crate::ControlPlane,
) -> (voom_core::PolicyVersionId, voom_core::PolicyInputSetId) {
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created_policy = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    let mut input = load_fixture(FixtureName::SyntheticNoncompliantTranscodeNeeded).unwrap();
    input.media_snapshots[0].container = None;
    input.slug = "synthetic-blocked-container".to_owned();
    input.fixture_labels = vec!["synthetic_blocked_container".to_owned()];
    let input = cp.create_policy_input_set(input).await.unwrap();
    (created_policy.version.id, input.id)
}

async fn seed_compliant(
    cp: &crate::ControlPlane,
) -> (
    voom_core::PolicyVersionId,
    voom_core::PolicyInputSetId,
    voom_core::PolicyDocumentId,
) {
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created_policy = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set(load_fixture(FixtureName::SyntheticCompliantBaseline).unwrap())
        .await
        .unwrap();
    (
        created_policy.version.id,
        input.id,
        created_policy.document.id,
    )
}

#[tokio::test]
async fn compliance_report_is_read_only() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;
    let before = table_counts(&cp).await;

    let data = cp
        .generate_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(data.report.summary.status, voom_plan::ReportStatus::Mixed);
    assert_eq!(before, table_counts(&cp).await);
}

#[tokio::test]
async fn empty_scan_plans_reports_and_executes_as_durable_zero_work() {
    let (cp, _tmp) = cp().await;
    let source = "policy \"empty tools\" { \
                  metadata { requires_tools: [mkvtoolnix] } \
                  phase normalize { container mkv } \
                  }";
    let policy = cp
        .create_policy_document("empty-tools", source)
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "empty-scan-execution".to_owned(),
        })
        .await
        .unwrap();

    let plan = cp
        .plan_accepted_policy_version_with_input_set(policy.version.id, input.input_set_id)
        .await
        .unwrap();
    assert_eq!(plan.summary, voom_plan::PlanSummary::default());
    assert!(plan.nodes.is_empty());

    let preview = cp
        .generate_compliance_report(policy.version.id, input.input_set_id)
        .await
        .unwrap();
    assert_eq!(preview.report.summary.total_check_count, 0);
    assert_eq!(preview.report.summary.executable_check_count, 0);
    assert!(preview.report.checks.is_empty());

    let executed = cp
        .execute_compliance_policy(policy.version.id, input.input_set_id)
        .await
        .unwrap();
    assert_eq!(executed.summary.branch_count, 0);
    assert_eq!(executed.summary.ticket_count, 0);
    assert_eq!(executed.summary.dispatch_count, 0);
    assert_eq!(executed.summary.failure_count, 0);
    assert!(executed.phases.is_empty());
    assert!(executed.file_phases.is_empty());

    let report = cp
        .read_compliance_run_report(voom_core::JobId(executed.summary.job_id))
        .await
        .unwrap();
    assert_eq!(report.summary.ticket_count, 0);
    assert_eq!(report.summary.progress.total, 0);
    assert!(report.phases.is_empty());
    assert!(report.file_phases.is_empty());

    let durable: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
         (SELECT COUNT(*) FROM jobs), \
         (SELECT COUNT(*) FROM workflow_summaries), \
         (SELECT COUNT(*) FROM workflow_phase_summaries), \
         (SELECT COUNT(*) FROM tickets), \
         (SELECT COUNT(*) FROM leases)",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(durable, (1, 1, 0, 0, 0));
    assert_eq!(count(&cp, EventKind::JobOpened).await, 1);
    assert_eq!(count(&cp, EventKind::JobSucceeded).await, 1);
    assert_eq!(count(&cp, EventKind::TicketCreated).await, 0);
}

#[tokio::test]
async fn compliance_report_rejects_stale_policy_version() {
    let (cp, _tmp) = cp().await;
    let (stale_version_id, input_set_id, document_id) = seed_noncompliant(&cp).await;
    cp.add_policy_version(
        document_id,
        "policy \"container-metadata\" { phase normalize {} }",
    )
    .await
    .unwrap();

    let err = cp
        .generate_compliance_report(stale_version_id, input_set_id)
        .await
        .unwrap_err();

    assert_eq!(err.code(), "POLICY_VALIDATION_ERROR");
}

#[tokio::test]
async fn compliance_apply_creates_planned_issue_for_noncompliant_check() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;

    let data = cp
        .apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(data.issues.created_count, 1);
    assert_eq!(data.issues.updated_count, 0);
    assert_eq!(data.issues.resolved_count, 0);
    assert_eq!(count(&cp, EventKind::IssueOpened).await, 1);
    let issue_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(issue_count, 1);
}

#[tokio::test]
async fn compliance_apply_creates_open_issue_for_blocked_insufficient_facts() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id) = seed_blocked(&cp).await;

    let data = cp
        .apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(data.issues.created_count, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM issues")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(status, "open");
}

#[tokio::test]
async fn compliance_apply_is_idempotent_for_repeated_report() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;
    cp.apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    let second = cp
        .apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(second.issues.created_count, 0);
    assert_eq!(second.issues.updated_count, 0);
    assert_eq!(second.issues.resolved_count, 0);
    assert!(second.issues.skipped_count >= 1);
    assert_eq!(count(&cp, EventKind::IssueOpened).await, 1);
}

#[tokio::test]
async fn compliance_apply_resolves_matching_issue_after_compliance() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, document_id) = seed_compliant(&cp).await;
    let report = cp
        .generate_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();
    let check = report
        .report
        .checks
        .iter()
        .find(|check| check.compliance_kind == voom_plan::ComplianceKind::Container)
        .unwrap();
    let key = test_dedupe_key(document_id, input_set_id, check);
    sqlx::query(
        "INSERT INTO issues \
         (kind, severity, priority, priority_source, priority_reason, status, title, body, \
          created_at, updated_at, dedupe_key) \
         VALUES ('policy_noncompliant', 'medium', 'normal', 'policy', 'seed', 'planned', \
                 'seed', 'seed', ?, ?, ?)",
    )
    .bind("1970-01-01T00:00:00Z")
    .bind("1970-01-01T00:00:00Z")
    .bind(&key)
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let data = cp
        .apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(data.issues.resolved_count, 1);
    assert_eq!(count(&cp, EventKind::IssueResolved).await, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM issues")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(status, "resolved");
}

fn test_dedupe_key(
    policy_document_id: voom_core::PolicyDocumentId,
    input_set_id: voom_core::PolicyInputSetId,
    check: &voom_plan::ComplianceCheck,
) -> String {
    let preimage = serde_json::json!({
        "target": check.target,
        "compliance_kind": check.compliance_kind,
        "operation_kind": check.operation_kind,
    });
    let canonical = voom_plan::hash::canonical_json(&preimage).unwrap();
    format!(
        "policy_noncompliant:v1:policy_document_id={}:input_set_id={}:check={}",
        policy_document_id.0,
        input_set_id.0,
        blake3::hash(canonical.as_bytes()).to_hex()
    )
}

#[tokio::test]
async fn compliance_apply_resolves_matching_issue_when_new_policy_no_longer_emits_check() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, document_id) = seed_noncompliant(&cp).await;
    cp.apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();
    let no_work_version = cp
        .add_policy_version(
            document_id,
            "policy \"container-metadata\" { phase normalize {} }",
        )
        .await
        .unwrap();

    let data = cp
        .apply_compliance_report(no_work_version.id, input_set_id)
        .await
        .unwrap();

    assert_eq!(data.issues.resolved_count, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM issues")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(status, "resolved");
}

#[tokio::test]
async fn compliance_apply_does_not_create_issue_for_unsupported_operation() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;

    let data = cp
        .apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(data.issues.created_count, 1);
    assert!(data.issues.skipped_count >= 3);
    let issue_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(issue_count, 1);
}

#[tokio::test]
async fn compliance_tool_preflight_fails_before_issue_and_job_writes() {
    let (cp, _tmp) = cp().await;
    let policy = cp
        .create_policy_document(
            "requires-mkvtoolnix",
            "policy \"requires mkvtoolnix\" {\n  metadata {\n    \
             requires_tools: [mkvtoolnix]\n  }\n  phase normalize {\n    container mkv\n  }\n}\n",
        )
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) = scanned_snapshot_with_video(&cp).await;
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "requires-mkvtoolnix".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mp4".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();

    let err = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy.version.id,
            input.input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(err.source.code(), "POLICY_EXECUTION_ERROR");
    assert!(err.source.to_string().contains("mkvtoolnix"));
    for table in ["issues", "jobs", "tickets", "leases"] {
        let query = format!("SELECT COUNT(*) FROM {table}");
        let rows: i64 = sqlx::query_scalar(&query)
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(rows, 0, "{table} changed before preflight failed");
    }
}

#[tokio::test]
async fn compliance_execution_rejects_unknown_compiled_fields_without_partial_writes() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;
    cp.apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    sqlx::query("DROP TRIGGER policy_versions_are_immutable")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE policy_versions \
         SET compiled_json = json_set( \
             compiled_json, \
             '$.phases[0].operations[0].future_operation', \
             json('true') \
         ) \
         WHERE id = ?",
    )
    .bind(i64::try_from(policy_version_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let corrupted_json: String =
        sqlx::query_scalar("SELECT compiled_json FROM policy_versions WHERE id = ?")
            .bind(i64::try_from(policy_version_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let before = durable_policy_execution_rows(&cp).await;

    let error = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy_version_id,
            input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "PLAN_GENERATION_ERROR");
    assert!(
        error
            .source
            .to_string()
            .contains("unknown field `future_operation`")
    );
    assert!(error.partial.is_none());
    assert_eq!(before, durable_policy_execution_rows(&cp).await);
    let persisted_json: String =
        sqlx::query_scalar("SELECT compiled_json FROM policy_versions WHERE id = ?")
            .bind(i64::try_from(policy_version_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(persisted_json.as_bytes(), corrupted_json.as_bytes());
    for table in ["jobs", "tickets", "leases"] {
        assert_eq!(count_rows(&cp, table).await, 0, "{table} received a row");
    }
}

#[tokio::test]
async fn policy_runtime_registry_loads_transcode_video_workers() {
    let (cp, _tmp) = cp().await;
    let worker_id = register_policy_worker_with_extra(
        &cp,
        OperationKind::TranscodeVideo,
        "policy-test-transcode",
        serde_json::json!({
            "endpoint": "127.0.0.1:9",
            "secret": "policy-transcode-secret",
        }),
    )
    .await;

    let registry = cp.policy_runtime_registry().await.unwrap();

    let runtime = registry.get(worker_id).unwrap();
    assert_eq!(runtime.credentials.worker_id, worker_id);
}

#[tokio::test]
async fn policy_runtime_registry_loads_transcode_audio_workers() {
    let (cp, _tmp) = cp().await;
    let worker_id = register_policy_worker_with_extra(
        &cp,
        OperationKind::TranscodeAudio,
        "policy-test-transcode-audio",
        serde_json::json!({
            "endpoint": "127.0.0.1:9",
            "secret": "policy-transcode-audio-secret",
        }),
    )
    .await;

    let registry = cp.policy_runtime_registry().await.unwrap();

    let runtime = registry.get(worker_id).unwrap();
    assert_eq!(runtime.credentials.worker_id, worker_id);
}

#[tokio::test]
async fn policy_runtime_registry_loads_extract_audio_workers() {
    let (cp, _tmp) = cp().await;
    let worker_id = register_policy_worker_with_extra(
        &cp,
        OperationKind::ExtractAudio,
        "policy-test-extract-audio",
        serde_json::json!({
            "endpoint": "127.0.0.1:9",
            "secret": "policy-extract-audio-secret",
        }),
    )
    .await;

    let registry = cp.policy_runtime_registry().await.unwrap();

    let runtime = registry.get(worker_id).unwrap();
    assert_eq!(runtime.credentials.worker_id, worker_id);
}

#[tokio::test]
async fn policy_runtime_registry_skips_agent_supervised_capabilities() {
    let (cp, _tmp) = cp().await;
    let worker_id = register_policy_worker_with_extra(
        &cp,
        OperationKind::TranscodeVideo,
        "policy-test-agent-envelope",
        serde_json::json!({}),
    )
    .await;

    let registry = cp.policy_runtime_registry().await.unwrap();

    assert!(registry.get(worker_id).is_err());
}

#[tokio::test]
async fn policy_runtime_registry_rejects_partial_direct_endpoint_metadata() {
    let (cp, _tmp) = cp().await;
    register_policy_worker_with_extra(
        &cp,
        OperationKind::TranscodeVideo,
        "policy-test-missing-secret",
        serde_json::json!({"endpoint": "127.0.0.1:9"}),
    )
    .await;

    let error = cp.policy_runtime_registry().await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("worker runtime secret is missing"),
        "{error}"
    );
}

#[tokio::test]
async fn live_policy_runtime_registry_drops_unreachable_endpoint() {
    let (cp, _tmp) = cp().await;
    // 127.0.0.1:1 is a closed privileged port: a connection is refused fast,
    // standing in for a stale endpoint left by a hard-killed run-local.
    let worker_id = register_policy_worker_with_extra(
        &cp,
        OperationKind::TranscodeVideo,
        "policy-test-dead-endpoint",
        serde_json::json!({
            "endpoint": "127.0.0.1:1",
            "secret": "policy-dead-secret",
        }),
    )
    .await;

    // The worker is registered, so the unfiltered registry includes it...
    let registered = cp.policy_runtime_registry().await.unwrap();
    assert!(
        registered.get(worker_id).is_ok(),
        "unfiltered registry must include the registered worker"
    );

    // ...but the liveness-filtered registry drops the unreachable endpoint.
    let live = cp.live_policy_runtime_registry().await.unwrap();
    assert!(
        live.get(worker_id).is_err(),
        "liveness check must drop the dead endpoint"
    );
}

#[tokio::test]
async fn live_policy_runtime_registry_requires_recorded_identity() {
    use std::sync::Arc;
    use voom_worker_protocol::{
        ClientHandle, HttpClient, HttpServer, ServerHandle, WorkerCredentials,
    };

    let (cp, _tmp) = cp().await;
    let credentials = WorkerCredentials {
        worker_id: voom_core::WorkerId(670),
        worker_epoch: 1,
        secret: secrecy::SecretString::from("liveness-test-secret"),
    };
    let running = HttpServer::new(
        credentials.clone(),
        Arc::new(|_| {
            Box::pin(async {
                Err(voom_worker_protocol::ProtocolError::InvalidPayload {
                    detail: "liveness probe must not dispatch".to_owned(),
                })
            })
        }),
    )
    .serve("127.0.0.1:0".parse().unwrap())
    .await
    .unwrap();
    let client = Arc::new(HttpClient::new(running.bound));
    let handshake = client.handshake(voom_core::PROTOCOL_VERSION).await;
    let self_identity = client.identity(&credentials).await;
    let mut wrong_id = credentials.clone();
    wrong_id.worker_id = voom_core::WorkerId(671);
    let mut wrong_epoch = credentials.clone();
    wrong_epoch.worker_epoch += 1;
    let mut wrong_secret = credentials.clone();
    wrong_secret.secret = secrecy::SecretString::from("other-liveness-test-secret");
    let mut observed = Vec::new();
    for (expected, retained) in [
        (credentials, true),
        (wrong_id, false),
        (wrong_epoch, false),
        (wrong_secret, false),
    ] {
        let worker_id = expected.worker_id;
        let mut registry = WorkerRuntimeRegistry::new();
        registry.register_in_process_runtime(worker_id, client.clone(), expected);
        let live = cp.probe_live_runtimes(registry).await;
        observed.push((live.get(worker_id).is_ok(), retained));
    }
    running.shutdown.send(()).unwrap();
    running.joined.await.unwrap();

    assert!(
        handshake.is_ok(),
        "the replacement speaks the worker protocol"
    );
    assert!(
        self_identity.is_ok(),
        "the replacement has a valid own identity"
    );
    for (actual, expected) in observed {
        assert_eq!(actual, expected, "liveness must bind the recorded identity");
    }
}

#[tokio::test]
async fn live_policy_runtime_registry_drops_nonresponsive_endpoint() {
    let (cp, _tmp) = cp().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_id = register_policy_worker_with_extra(
        &cp,
        OperationKind::TranscodeVideo,
        "policy-test-nonresponsive",
        serde_json::json!({
            "endpoint": listener.local_addr().unwrap().to_string(),
            "secret": "policy-nonresponsive-secret",
        }),
    )
    .await;
    let live = tokio::time::timeout(Duration::from_secs(2), cp.live_policy_runtime_registry())
        .await
        .unwrap()
        .unwrap();
    assert!(live.get(worker_id).is_err());
    drop(listener);
}

#[tokio::test]
async fn execute_reports_actionable_error_when_no_live_worker_for_remux() {
    let (cp, _tmp) = cp().await;
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created_policy = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) = scanned_snapshot_with_video(&cp).await;
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "scan-remux-dead-worker".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mp4".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();
    register_policy_worker_with_extra(
        &cp,
        OperationKind::Remux,
        "policy-test-remux-dead",
        serde_json::json!({
            "endpoint": "127.0.0.1:1",
            "secret": "remux-dead-secret",
        }),
    )
    .await;

    let err = cp
        .execute_compliance_policy(created_policy.version.id, input.input_set_id)
        .await
        .unwrap_err();

    assert_eq!(err.source.code(), "CONFIG_INVALID");
    let message = err.source.to_string();
    assert!(
        message.contains("no live worker for operation 'remux'"),
        "message must name the missing operation, got: {message}"
    );
    assert!(
        message.contains("voom worker run-local --kind mkvtoolnix"),
        "message must suggest the fix, got: {message}"
    );
    // The check is pre-dispatch: no issues applied and no tickets created.
    let issue_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(
        issue_count, 0,
        "no issues must be committed before dispatch"
    );
    let ticket_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tickets")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(
        ticket_count, 0,
        "no tickets must be created before dispatch"
    );
}

#[tokio::test]
async fn compliance_execute_verifies_existing_active_artifact_through_bundled_worker() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let media_path = media_dir.path().join("movie.mkv");
    tokio::fs::write(&media_path, b"published policy verification")
        .await
        .unwrap();
    let policy = cp
        .create_policy_document(
            "verify-existing-artifact",
            "policy \"verify existing artifact\" { phase verify { verify artifact } }",
        )
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) =
        scanned_snapshot_for_existing_file(&cp, &media_path).await;
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "verify-existing-artifact".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mkv".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();

    let data = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy.version.id,
            input.input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(data.file_phases.len(), 1);
    assert_eq!(data.file_phases[0].outcome, "verified");
    assert_eq!(
        data.file_phases[0].produced_file_version_id,
        Some(file_version_id.0)
    );
    assert!(data.file_phases[0].artifact_handle_id.is_some());
    assert!(data.file_phases[0].artifact_verification_id.is_some());
    assert_eq!(data.summary.progress.completed, 1);
    assert_eq!(data.artifact_verifications.len(), 1);
    assert_eq!(data.artifact_verifications[0].status, "succeeded");
    let report = cp
        .read_compliance_run_report(voom_core::JobId(data.summary.job_id))
        .await
        .unwrap();
    assert_eq!(report.artifact_verifications.len(), 1);
    assert_eq!(
        report.artifact_verifications[0].verification_id,
        data.artifact_verifications[0].verification_id
    );
    let evidence: (String, i64, i64) = sqlx::query_as(
        "SELECT status, workflow_ticket_id, workflow_lease_id \
         FROM artifact_verifications",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(evidence.0, "succeeded");
    assert!(evidence.1 > 0);
    assert!(evidence.2 > 0);
    assert_eq!(count(&cp, EventKind::ArtifactVerificationStarted).await, 1);
    assert_eq!(
        count(&cp, EventKind::ArtifactVerificationSucceeded).await,
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn scanned_fixture_persists_canonical_policy_path_for_root_alias() {
    use std::os::unix::fs::symlink;

    let (cp, _tmp) = cp().await;
    let temp = tempfile::tempdir().unwrap();
    let real_root = temp.path().join("real-root");
    let alias_root = temp.path().join("root-alias");
    std::fs::create_dir(&real_root).unwrap();
    symlink(&real_root, &alias_root).unwrap();
    let media_path = alias_root.join("movie.mkv");
    tokio::fs::write(&media_path, b"fixture bytes")
        .await
        .unwrap();

    let (file_version_id, _) = scanned_snapshot_for_existing_file(&cp, &media_path).await;
    let selected =
        crate::operation_source::select_local_source(&cp, "test fixture", file_version_id, None)
            .await
            .unwrap();
    let target = cp
        .resolve_policy_artifact_target(file_version_id, None)
        .await
        .unwrap();
    let durable_path: String =
        sqlx::query_scalar("SELECT value FROM artifact_locations WHERE id = ?")
            .bind(i64::try_from(target.artifact_location_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();

    assert_eq!(
        selected.canonical_path,
        real_root.join("movie.mkv").canonicalize().unwrap()
    );
    assert_eq!(target.path, selected.canonical_path.to_string_lossy());
    assert_eq!(durable_path, target.path);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_utf8_canonical_policy_path_is_rejected_without_durable_writes() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let (cp, _tmp) = cp().await;
    let temp = tempfile::tempdir().unwrap();
    let real_root = temp
        .path()
        .join(OsString::from_vec(b"non-utf8-\xff-root".to_vec()));
    let alias_root = temp.path().join("utf8-root-alias");
    std::fs::create_dir(&real_root).unwrap();
    symlink(&real_root, &alias_root).unwrap();
    let media_path = alias_root.join("movie.mkv");
    tokio::fs::write(&media_path, b"fixture bytes")
        .await
        .unwrap();

    let (file_version_id, _) = scanned_snapshot_for_existing_file(&cp, &media_path).await;
    let before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM artifact_handles), \
                (SELECT COUNT(*) FROM artifact_locations), \
                (SELECT COUNT(*) FROM events)",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();

    let error = cp
        .resolve_policy_artifact_target(file_version_id, None)
        .await
        .unwrap_err();
    let after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM artifact_handles), \
                (SELECT COUNT(*) FROM artifact_locations), \
                (SELECT COUNT(*) FROM events)",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();

    assert_eq!(error.code(), "CONFIG_INVALID", "{error:?}");
    assert_eq!(after, before);
}

#[tokio::test]
async fn verification_source_inside_committed_working_dir_is_never_moved_or_deleted() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    let root = tempfile::tempdir().unwrap();
    let staging_root = root.path().join("stage");
    let source_dir = staging_root.join(".committed/transcode/source");
    tokio::fs::create_dir_all(&source_dir).await.unwrap();
    let media_path = source_dir.join("movie.mkv");
    tokio::fs::write(&media_path, b"source bytes")
        .await
        .unwrap();
    let policy = cp
        .create_policy_document(
            "verify-source-safety",
            "policy \"verify source safety\" { phase verify { verify artifact } }",
        )
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) =
        scanned_snapshot_for_existing_file(&cp, &media_path).await;
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "verify-source-safety".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mkv".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();

    cp.execute_compliance_policy_with_runtime_registry_and_options_for_test(
        policy.version.id,
        input.input_set_id,
        WorkerRuntimeRegistry::new(),
        super::ComplianceExecutionOptions {
            output_dir: Some(root.path().join("out")),
            ..super::ComplianceExecutionOptions::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        tokio::fs::read(&media_path).await.unwrap(),
        b"source bytes",
        "a verified source is not a produced artifact even under a working-dir prefix"
    );
    let location: (String, String, Option<String>) = sqlx::query_as(
        "SELECT lr.provider_locator, fl.provider_relative_locator, fl.retired_at \
         FROM file_locations fl JOIN library_roots lr ON lr.id = fl.storage_root_id \
         WHERE fl.file_version_id = ?",
    )
    .bind(i64::try_from(file_version_id.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(Path::new(&location.0).join(&location.1), media_path);
    assert_eq!(location.2, None);
}

#[tokio::test]
async fn failed_policy_verification_persists_evidence_and_gates_downstream_phase() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let media_path = media_dir.path().join("movie.mkv");
    tokio::fs::write(&media_path, b"bytes that do not match durable provenance")
        .await
        .unwrap();
    let policy = cp
        .create_policy_document(
            "verify-failure-gates-downstream",
            "policy \"verify failure gates downstream\" { \
               phase verify { verify artifact } \
               phase downstream { depends_on: [verify] verify artifact } \
             }",
        )
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) =
        scanned_snapshot_for_existing_file(&cp, &media_path).await;
    sqlx::query("UPDATE file_versions SET content_hash = 'blake3:wrong' WHERE id = ?")
        .bind(i64::try_from(file_version_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "verify-failure-gates-downstream".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mkv".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();

    let error = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy.version.id,
            input.input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "ARTIFACT_CHECKSUM_MISMATCH");
    let partial = error.partial.unwrap();
    assert_eq!(partial.summary.failure_count, 1);
    assert!(partial.file_phases.is_empty());
    assert_eq!(partial.artifact_verifications.len(), 1);
    assert_eq!(partial.artifact_verifications[0].status, "failed");
    assert_eq!(
        partial.artifact_verifications[0].error_code,
        Some(voom_core::ErrorCode::ArtifactChecksumMismatch)
    );
    let stored = cp
        .read_compliance_run_report(voom_core::JobId(partial.summary.job_id))
        .await
        .unwrap();
    assert_eq!(stored.artifact_verifications.len(), 1);
    assert_eq!(stored.artifact_verifications[0].status, "failed");
    for progress in [&partial.summary.progress, &stored.summary.progress] {
        assert_eq!((progress.total, progress.remaining), (1, 1));
    }

    let states: Vec<(String, String)> =
        sqlx::query_as("SELECT kind, state FROM tickets ORDER BY id")
            .fetch_all(cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(
        states,
        vec![(
            "synthetic.workflow.operation.verify_artifact".to_owned(),
            "failed".to_owned()
        )],
        "the dependent phase must never create or dispatch a ticket"
    );
    let job_state: String = sqlx::query_scalar("SELECT state FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    let lease_states: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT ticket_id, state, release_reason FROM leases ORDER BY id")
            .fetch_all(cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(job_state, "failed");
    assert_eq!(
        lease_states,
        vec![(1, "released".to_owned(), Some("failed_terminal".to_owned()))]
    );
    assert_eq!(count(&cp, EventKind::ArtifactVerificationFailed).await, 1);
    assert_eq!(
        count(&cp, EventKind::ArtifactVerificationSucceeded).await,
        0
    );
}

/// #1194: a file that needs no change but ends before its container says it does
/// fails alone, with a reason. The file beside it is verified.
#[tokio::test]
async fn incomplete_file_fails_verification_alone() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    // A Matroska Segment that declares 200 bytes and holds 2.
    let cut = b"\x1a\x45\xdf\xa3\x81\x00\x18\x53\x80\x67\x40\xc8\x00\x00";
    for (name, bytes) in [("cut.mkv", &cut[..]), ("whole.mkv", b"whole")] {
        let path = media_dir.path().join(name);
        tokio::fs::write(&path, bytes).await.unwrap();
        scanned_snapshot_for_existing_file(&cp, &path).await;
    }
    let policy = cp
        .create_policy_document(
            "verify-incomplete",
            "policy \"verify incomplete\" { \
               phase verify { verify artifact on_error: continue } \
             }",
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "verify-incomplete".to_owned(),
        })
        .await
        .unwrap();

    let error = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy.version.id,
            input.input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "MALFORMED_MEDIA");
    let reason = error.source.to_string();
    assert!(
        reason.ends_with(
            "media ends early: the Matroska container declares 212 bytes but the file has 14"
        ),
        "{reason}"
    );
    let partial = error.partial.unwrap();
    let mut statuses: Vec<&str> = partial
        .artifact_verifications
        .iter()
        .map(|verification| verification.status)
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, ["failed", "succeeded"]);
}

/// Scan `files` and verify each in one `continue` or `abort` phase.
async fn verify_policy_run(
    cp: &crate::ControlPlane,
    files: &[(std::path::PathBuf, &[u8])],
    on_error: &str,
) -> (voom_core::PolicyVersionId, voom_core::PolicyInputSetId) {
    ensure_policy_verify_worker();
    for (path, bytes) in files {
        tokio::fs::write(path, bytes).await.unwrap();
        scanned_snapshot_for_existing_file(cp, path).await;
    }
    let policy = cp
        .create_policy_document(
            "verify-resume",
            &format!(
                "policy \"verify resume\" {{ phase verify {{ verify artifact on_error: {on_error} }} }}"
            ),
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "verify-resume".to_owned(),
        })
        .await
        .unwrap();
    (policy.version.id, input.input_set_id)
}

async fn run_or_resume(
    cp: &crate::ControlPlane,
    (policy, input): (voom_core::PolicyVersionId, voom_core::PolicyInputSetId),
    prior_job_id: Option<voom_core::JobId>,
) -> Result<super::ComplianceExecuteData, super::ComplianceExecuteError> {
    cp.execute_compliance_policy_with_runtime_registry_and_options_for_test(
        policy,
        input,
        WorkerRuntimeRegistry::new(),
        super::ComplianceExecutionOptions {
            prior_job_id,
            ..super::ComplianceExecutionOptions::default()
        },
    )
    .await
}

/// #1228: a resume finishes the interrupted file, but the other file is still failed.
#[tokio::test]
async fn resume_that_clears_some_files_reports_the_earlier_failure() {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let cut = b"\x1a\x45\xdf\xa3\x81\x00\x18\x53\x80\x67\x40\xc8\x00\x00";
    let files = [
        (media_dir.path().join("cut.mkv"), &cut[..]),
        (media_dir.path().join("whole.mkv"), &b"whole"[..]),
    ];
    let run = verify_policy_run(&cp, &files, "continue").await;
    let first = run_or_resume(&cp, run, None).await.unwrap_err();
    let prior = voom_core::JobId(first.partial.unwrap().summary.job_id);
    let interrupted = sqlx::query(
        "UPDATE workflow_file_progress SET state = 'terminalizing', terminal_at = NULL \
         WHERE job_id = ? AND branch_id LIKE '%whole%'",
    )
    .bind(i64::try_from(prior.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(interrupted.rows_affected(), 1);

    let resumed = run_or_resume(&cp, run, Some(prior)).await.unwrap_err();

    assert_eq!(resumed.source.code(), "MALFORMED_MEDIA");
    let reason = resumed.source.to_string();
    assert!(reason.contains("media ends early"), "{reason}");
    let summary = resumed.partial.unwrap().summary;
    assert_eq!(
        (summary.progress.completed, summary.progress.failed),
        (1, 1)
    );
    let job = cp
        .jobs()
        .get(voom_core::JobId(summary.job_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        job.state,
        voom_store::repo::execution::jobs::JobState::Failed
    );
}

/// #1228: once a retry leaves no failed file, the resume succeeds.
#[tokio::test]
async fn resume_that_clears_every_failure_succeeds() {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let path = media_dir.path().join("changed.mkv");
    let run = verify_policy_run(&cp, &[(path.clone(), &b"whole"[..])], "abort").await;
    tokio::fs::write(&path, b"other").await.unwrap();
    let first = run_or_resume(&cp, run, None).await.unwrap_err();
    let reason = first.source.to_string();
    let partial = first.partial.unwrap_or_else(|| panic!("{reason}"));
    let prior = voom_core::JobId(partial.summary.job_id);
    tokio::fs::write(&path, b"whole").await.unwrap();

    let resumed = run_or_resume(&cp, run, Some(prior)).await.unwrap();

    let progress = resumed.summary.progress;
    assert_eq!((progress.completed, progress.failed), (1, 0));
}

/// What a scan does with the record of a file that is gone or changed.
async fn retire_record_of(cp: &crate::ControlPlane, name: &str) {
    let retired = sqlx::query(
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z', epoch = epoch + 1 \
         WHERE provider_relative_locator LIKE '%' || ? AND retired_at IS NULL",
    )
    .bind(name)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(retired.rows_affected(), 1);
}

/// What a scan does with a second name of a file that it knows.
async fn record_other_name(cp: &crate::ControlPlane, known: &str, other: &str) {
    let version: i64 = sqlx::query_scalar(
        "SELECT file_version_id FROM file_locations \
         WHERE provider_relative_locator = ? AND retired_at IS NULL",
    )
    .bind(known)
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    cp.create_file_location(voom_store::repo::media::identity::NewFileLocation {
        file_version_id: voom_core::FileVersionId(u64::try_from(version).unwrap()),
        storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
        provider_relative_locator: voom_store::test_support::test_relative_locator(other),
        observed_at: T0,
        proof: None,
    })
    .await
    .unwrap();
}

/// #1311: a run over a set in which one file has changed works on the others, and so does each
/// resume of it.
async fn a_retired_file_fails_alone_in_a_run_and_its_resumes(deleted: bool) {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let files = [
        (media_dir.path().join("changed.mkv"), &b"old"[..]),
        (media_dir.path().join("whole.mkv"), &b"whole"[..]),
    ];
    let run = verify_policy_run(&cp, &files, "continue").await;
    retire_record_of(&cp, "changed.mkv").await;
    if deleted {
        tokio::fs::remove_file(&files[0].0).await.unwrap();
    }

    let mut prior = None;
    for attempt in ["execute", "resume", "second resume"] {
        let error = run_or_resume(&cp, run, prior).await.unwrap_err();
        let reason = error.source.to_string();
        assert!(
            reason.contains("changed.mkv in library root") && reason.contains("has changed"),
            "{attempt}: {reason}"
        );
        let summary = error.partial.unwrap().summary;
        let progress = summary.progress;
        let counts = (progress.total, progress.completed, progress.failed);
        assert_eq!(counts, (2, 1, 1), "{attempt}");
        prior = Some(voom_core::JobId(summary.job_id));
    }
}

#[tokio::test]
async fn a_changed_file_fails_alone_in_a_run_and_its_resumes() {
    a_retired_file_fails_alone_in_a_run_and_its_resumes(false).await;
}

#[tokio::test]
async fn a_deleted_file_fails_alone_in_a_run_and_its_resumes() {
    a_retired_file_fails_alone_in_a_run_and_its_resumes(true).await;
}

/// #1311: `movie.new.mkv` was moved over `movie.mkv`, and both are in the input set.
#[tokio::test]
async fn a_file_that_took_the_place_of_another_does_not_stop_a_run() {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let path = |name: &str| media_dir.path().join(name);
    let files = [
        (path("movie.mkv"), &b"old"[..]),
        (path("movie.new.mkv"), &b"better"[..]),
        (path("other.mkv"), &b"other"[..]),
    ];
    let run = verify_policy_run(&cp, &files, "continue").await;
    let before = run_or_resume(&cp, run, None).await.unwrap();
    tokio::fs::rename(&files[1].0, &files[0].0).await.unwrap();
    retire_record_of(&cp, "movie.mkv").await;
    record_other_name(&cp, "movie.new.mkv", "movie.mkv").await;
    retire_record_of(&cp, "movie.new.mkv").await;

    let prior = voom_core::JobId(before.summary.job_id);
    let resumed = run_or_resume(&cp, run, Some(prior)).await.unwrap();
    assert_eq!(resumed.summary.progress.completed, 3);

    let mut prior = None;
    for attempt in ["execute", "resume"] {
        let error = run_or_resume(&cp, run, prior).await.unwrap_err();
        let reason = error.source.to_string();
        assert!(
            reason.contains("movie.mkv in library root") && reason.contains("has changed"),
            "{attempt}: {reason}"
        );
        let summary = error.partial.unwrap().summary;
        let progress = summary.progress;
        let counts = (progress.total, progress.completed, progress.failed);
        assert_eq!(counts, (3, 2, 1), "{attempt}");
        prior = Some(voom_core::JobId(summary.job_id));
    }
}

/// #1311: the two names of one file lose their records in any order when the file is edited.
#[tokio::test]
async fn a_changed_file_with_two_names_does_not_stop_a_resume() {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let names = ["first.mkv", "second.mkv"].map(|name| media_dir.path().join(name));
    let other = media_dir.path().join("whole.mkv");
    let files = [(names[0].clone(), &b"old"[..]), (other, &b"whole"[..])];
    let run = verify_policy_run(&cp, &files, "continue").await;
    let before = run_or_resume(&cp, run, None).await.unwrap();
    std::fs::hard_link(&names[0], &names[1]).unwrap();
    record_other_name(&cp, "first.mkv", "second.mkv").await;
    for name in ["first.mkv", "second.mkv"] {
        retire_record_of(&cp, name).await;
    }

    let prior = voom_core::JobId(before.summary.job_id);
    let resumed = run_or_resume(&cp, run, Some(prior)).await.unwrap();

    assert_eq!(resumed.summary.progress.completed, 2);
}

/// The result of an earlier run, at `name`.
async fn record_later_version(
    cp: &crate::ControlPlane,
    folder: &std::path::Path,
    source: voom_core::FileVersionId,
    name: &str,
) {
    tokio::fs::write(folder.join(name), b"result")
        .await
        .unwrap();
    let source = cp.identity().get_file_version(source).await.unwrap();
    let source = source.unwrap();
    let version = cp
        .create_file_version(voom_store::repo::media::identity::NewFileVersion {
            file_asset_id: source.file_asset_id,
            content_hash: format!("blake3:{}", blake3::hash(b"result").to_hex()),
            size_bytes: 6,
            produced_by: voom_store::repo::media::identity::ProducedBy::Transcode,
            produced_from_version_id: Some(source.id),
            created_at: T0,
        })
        .await
        .unwrap();
    cp.create_file_location(voom_store::repo::media::identity::NewFileLocation {
        file_version_id: version.id,
        storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
        provider_relative_locator: voom_store::test_support::test_relative_locator(name),
        observed_at: T0,
        proof: None,
    })
    .await
    .unwrap();
    cp.record_media_snapshot(version.id, None, serde_json::json!({"format": "test"}), T0)
        .await
        .unwrap();
}

/// Runs a policy that needs ffprobe, which no worker offers, over a file that has changed.
async fn error_of_a_run_that_needs_ffprobe(has_later_version: bool) -> String {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let path = media_dir.path().join("changed.mkv");
    let (_, input) = verify_policy_run(&cp, &[(path, &b"old"[..])], "continue").await;
    if has_later_version {
        let source = voom_core::FileVersionId(1);
        record_later_version(&cp, media_dir.path(), source, "result.mkv").await;
    }
    retire_record_of(&cp, "changed.mkv").await;
    let policy = cp
        .create_policy_document(
            "requires-ffprobe",
            "policy \"requires ffprobe\" { metadata { requires_tools: [ffprobe] } \
               phase verify { verify artifact on_error: continue } }",
        )
        .await
        .unwrap();

    let error = run_or_resume(&cp, (policy.version.id, input), None)
        .await
        .unwrap_err();
    error.source.to_string()
}

/// A changed file has no place whose owner could offer the tools, so the check leaves it out.
#[tokio::test]
async fn the_tool_check_leaves_out_a_changed_file() {
    let reason = error_of_a_run_that_needs_ffprobe(false).await;
    assert!(reason.contains("is gone or has changed"), "{reason}");
}

/// The steps work on the later version, so they need the tools.
#[tokio::test]
async fn the_tool_check_covers_a_later_version_of_a_changed_file() {
    let reason = error_of_a_run_that_needs_ffprobe(true).await;
    assert!(
        reason.contains("tool requirement preflight failed"),
        "{reason}"
    );
}

/// #1313: a file whose step failed is tried again, and a finished one is not.
#[tokio::test]
async fn a_resume_tries_a_failed_file_again() {
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let path = media_dir.path().join("changed.mkv");
    let files = [
        (path.clone(), &b"whole"[..]),
        (media_dir.path().join("other.mkv"), &b"other"[..]),
    ];
    let run = verify_policy_run(&cp, &files, "continue").await;
    tokio::fs::write(&path, b"wrong").await.unwrap();
    let first = run_or_resume(&cp, run, None).await.unwrap_err();
    let progress = &first.partial.as_ref().unwrap().summary.progress;
    assert_eq!((progress.completed, progress.failed), (1, 1));
    let prior = voom_core::JobId(first.partial.unwrap().summary.job_id);
    tokio::fs::write(&path, b"whole").await.unwrap();

    let resumed = run_or_resume(&cp, run, Some(prior)).await.unwrap();

    let progress = &resumed.summary.progress;
    assert_eq!((progress.completed, progress.failed), (2, 0));
    let outcomes: Vec<_> = resumed.file_phases.iter().map(|row| row.outcome).collect();
    assert_eq!(outcomes, ["verified", "verified"]);
    assert_eq!(
        count(&cp, EventKind::ArtifactVerificationSucceeded).await,
        2,
        "a finished file is not verified again"
    );
}

/// The verification of the phase succeeded, but its other step failed.
async fn a_verified_file_with_a_failed_step_is_tried_again(on_error: &str) {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    sqlx::query("UPDATE library_roots SET default_staging_root_id = id WHERE id = ?")
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let media_dir = tempfile::tempdir().unwrap();
    scan_japanese_and_english_files(&cp, media_dir.path()).await;
    let policy = cp
        .create_policy_document(
            "both",
            &format!(
                "policy \"both\" {{ phase both {{ verify artifact \
                 keep audio where language in [\"eng\"] {on_error} }} }}"
            ),
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "both".to_owned(),
        })
        .await
        .unwrap();
    let run = (policy.version.id, input.input_set_id);
    let first = run_or_resume(&cp, run, None).await.unwrap_err();
    let first = first.partial.unwrap();
    assert!(count(&cp, EventKind::ArtifactVerificationSucceeded).await > 0);

    let prior = voom_core::JobId(first.summary.job_id);
    let error = run_or_resume(&cp, run, Some(prior)).await.unwrap_err();

    let reason = error.source.to_string();
    assert!(reason.contains("no audio track survived"), "{reason}");
    assert_eq!(error.partial.unwrap().summary.progress.completed, 1);
}

#[tokio::test]
async fn a_continued_phase_is_not_finished_by_one_of_its_steps() {
    a_verified_file_with_a_failed_step_is_tried_again("on_error: continue").await;
}

/// The first failure ends this run, so the file gets no row.
#[tokio::test]
async fn a_stopped_phase_is_not_finished_by_one_of_its_steps() {
    a_verified_file_with_a_failed_step_is_tried_again("").await;
}

/// Scan one file whose only audio is Japanese and one whose only audio is
/// English, returning their versions in that order.
async fn scan_japanese_and_english_files(
    cp: &crate::ControlPlane,
    media_dir: &Path,
) -> Vec<voom_core::FileVersionId> {
    let mut versions = Vec::new();
    for (name, language) in [("foreign.mkv", "jpn"), ("english.mkv", "eng")] {
        let path = media_dir.join(name);
        tokio::fs::write(&path, name).await.unwrap();
        let (version, _) = scanned_snapshot_for_existing_file(cp, &path).await;
        cp.record_media_snapshot(
            version,
            None,
            serde_json::json!({
                "container": { "format_name": "mkv" },
                "streams": [
                    {"id": "stream-0", "index": 0, "kind": "video", "codec_name": "h264"},
                    {
                        "id": "stream-1", "index": 1, "kind": "audio", "codec_name": "aac",
                        "channels": 2, "language": language,
                        "disposition": {"default": true, "forced": false, "commentary": false},
                    },
                ],
            }),
            T0,
        )
        .await
        .unwrap();
        versions.push(version);
    }
    versions
}

/// #1182: a file whose filters keep none of its audio is blocked alone. The
/// file beside it finishes. Each resume tries the failed step again, reports the failure again
/// and does not repeat the finished work (#1228, #1313).
#[tokio::test]
async fn file_without_kept_audio_is_blocked_alone_across_resume() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    sqlx::query("UPDATE library_roots SET default_staging_root_id = id WHERE id = ?")
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let media_dir = tempfile::tempdir().unwrap();
    let versions = scan_japanese_and_english_files(&cp, media_dir.path()).await;
    let policy = cp
        .create_policy_document(
            "keep-english-audio",
            "policy \"keep english audio\" { \
               phase normalize { keep audio where language in [\"eng\"] on_error: continue } \
               phase verify { depends_on: [normalize] verify artifact } \
             }",
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "keep-english-audio".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(input.included_count, 2);

    let mut prior_job_id = None;
    let mut first_code = None;
    for attempt in ["execute", "resume", "second resume"] {
        let error = cp
            .execute_compliance_policy_with_runtime_registry_and_options_for_test(
                policy.version.id,
                input.input_set_id,
                WorkerRuntimeRegistry::new(),
                super::ComplianceExecutionOptions {
                    prior_job_id,
                    ..super::ComplianceExecutionOptions::default()
                },
            )
            .await
            .unwrap_err();
        let source = error.source.to_string();
        assert!(
            source.contains("no audio track survived"),
            "{attempt}: {source}"
        );
        assert_eq!(
            *first_code.get_or_insert(error.source.code()),
            error.source.code(),
            "{attempt}"
        );
        let data = error
            .partial
            .unwrap_or_else(|| panic!("{attempt} must report its files: {source}"));
        let mut outcomes: Vec<(u32, &str)> = data
            .file_phases
            .iter()
            .map(|phase| (phase.phase_ordinal, phase.outcome))
            .collect();
        outcomes.sort_unstable();
        assert_eq!(
            outcomes,
            [(0, "blocked"), (0, "skipped"), (1, "verified")],
            "{attempt}"
        );
        let verified = data
            .file_phases
            .iter()
            .find(|phase| phase.outcome == "verified")
            .unwrap();
        assert_eq!(verified.produced_file_version_id, Some(versions[1].0));
        let job_id = voom_core::JobId(data.summary.job_id);
        let stored = cp.read_compliance_run_report(job_id).await.unwrap();
        for progress in [&data.summary.progress, &stored.summary.progress] {
            let counts = (progress.total, progress.completed, progress.failed);
            assert_eq!(counts, (2, 1, 1), "{attempt}");
            assert_eq!((progress.skipped, progress.remaining), (0, 0), "{attempt}");
        }
        prior_job_id = Some(job_id);
    }
    assert_eq!(
        count(&cp, EventKind::ArtifactVerificationSucceeded).await,
        1,
        "resume must not repeat finished work"
    );
    let failed_tickets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE state = 'failed'")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(failed_tickets, 3, "each run tries the failed step");
}

#[tokio::test]
async fn resume_carries_verified_phase_without_duplicate_verification() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let media_path = media_dir.path().join("movie.mkv");
    tokio::fs::write(&media_path, b"resume verified bytes")
        .await
        .unwrap();
    let policy = cp
        .create_policy_document(
            "resume-verified-phase",
            "policy \"resume verified phase\" { \
               phase verify_one { verify artifact } \
               phase verify_two { depends_on: [verify_one] verify artifact } \
               phase normalize { depends_on: [verify_two] container mkv } \
             }",
        )
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) =
        scanned_snapshot_for_existing_file(&cp, &media_path).await;
    sqlx::query(
        "UPDATE media_snapshots \
         SET payload = json_set(payload, '$.container.format_name', 'mp4') \
         WHERE id = ?",
    )
    .bind(i64::try_from(media_snapshot_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "resume-verified-phase".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mp4".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();

    let first = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy.version.id,
            input.input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap_err();
    let first = first.partial.unwrap();
    assert_eq!(first.file_phases.len(), 2);
    assert!(
        first
            .file_phases
            .iter()
            .all(|phase| phase.outcome == "verified")
    );
    let mut prior_job_id = voom_core::JobId(first.summary.job_id);
    assert_bad_resume_window_is_read_only(&cp, policy.version.id, input.input_set_id, prior_job_id)
        .await;
    for _attempt in 0..2 {
        let resumed = cp
            .execute_compliance_policy_with_runtime_registry_and_options_for_test(
                policy.version.id,
                input.input_set_id,
                WorkerRuntimeRegistry::new(),
                super::ComplianceExecutionOptions {
                    prior_job_id: Some(prior_job_id),
                    ..super::ComplianceExecutionOptions::default()
                },
            )
            .await
            .unwrap_err();
        let resumed = resumed
            .partial
            .unwrap_or_else(|| panic!("resumed third phase must be partial: {}", resumed.source));
        assert_eq!(
            serde_json::to_value(&resumed.file_phases).unwrap(),
            serde_json::to_value(&first.file_phases).unwrap()
        );
        assert!(
            resumed
                .file_phases
                .iter()
                .all(|phase| !phase.ticket_ids.is_empty())
        );
        prior_job_id = voom_core::JobId(resumed.summary.job_id);
    }
    let evidence_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_verifications")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(evidence_count, 2);
    assert_eq!(count(&cp, EventKind::ArtifactVerificationStarted).await, 2);
}

async fn assert_bad_resume_window_is_read_only(
    cp: &crate::ControlPlane,
    policy_version_id: voom_core::PolicyVersionId,
    input_set_id: voom_core::PolicyInputSetId,
    prior_job_id: voom_core::JobId,
) {
    assert!(count_rows(cp, "issues").await > 0);
    sqlx::query("UPDATE issues SET status = 'resolved', resolved_at = updated_at")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let before = durable_policy_execution_rows(cp).await;
    let jobs = count_rows(cp, "jobs").await;
    let error = cp
        .execute_compliance_policy_with_options(
            policy_version_id,
            input_set_id,
            super::ComplianceExecutionOptions {
                prior_job_id: Some(prior_job_id),
                max_in_flight_files: 5,
                ..super::ComplianceExecutionOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.source.code(), "CONFLICT");
    assert!(error.partial.is_none());
    assert_eq!(count_rows(cp, "jobs").await, jobs);
    assert_eq!(durable_policy_execution_rows(cp).await, before);
}

#[tokio::test]
async fn compliance_resume_rejects_invalid_prior_before_mutation() {
    let (cp, _tmp) = cp().await;
    let policy = cp
        .create_policy_document(
            "resume-empty",
            "policy \"resume empty\" { phase normalize { container mkv } }",
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "resume-empty".to_owned(),
        })
        .await
        .unwrap();
    let completed = cp
        .execute_compliance_policy(policy.version.id, input.input_set_id)
        .await
        .unwrap();
    let prior = voom_core::JobId(completed.summary.job_id);
    for (prior_job_id, max_in_flight_files, code) in [
        (voom_core::JobId(u64::MAX / 2), 4, "NOT_FOUND"),
        (prior, 5, "CONFLICT"),
    ] {
        let before = table_counts(&cp).await;
        let error = cp
            .execute_compliance_policy_with_options(
                policy.version.id,
                input.input_set_id,
                super::ComplianceExecutionOptions {
                    prior_job_id: Some(prior_job_id),
                    max_in_flight_files,
                    ..super::ComplianceExecutionOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.source.code(), code);
        assert!(error.partial.is_none());
        assert_eq!(table_counts(&cp).await, before);
    }
    sqlx::query("DELETE FROM workflow_file_windows WHERE job_id = ?")
        .bind(i64::try_from(prior.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let before = table_counts(&cp).await;
    let error = cp
        .execute_compliance_policy_with_options(
            policy.version.id,
            input.input_set_id,
            super::ComplianceExecutionOptions {
                prior_job_id: Some(prior),
                ..super::ComplianceExecutionOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.source.code(), "POLICY_EXECUTION_ERROR");
    assert!(error.source.to_string().contains("missing file window"));
    assert_eq!(table_counts(&cp).await, before);
}

#[tokio::test]
async fn compliance_resume_preserves_safety_refusal() {
    let (cp, _tmp) = cp().await;
    let policy = cp
        .create_policy_document(
            "resume-safe",
            "policy \"resume safe\" { phase normalize { container mkv } }",
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set_from_whole_scan(WholeScanInput {
            slug: "resume-safe".to_owned(),
        })
        .await
        .unwrap();
    let completed = cp
        .execute_compliance_policy(policy.version.id, input.input_set_id)
        .await
        .unwrap();
    let jobs = count_rows(&cp, "jobs").await;
    let issues = count_rows(&cp, "issues").await;
    let error = cp
        .execute_compliance_policy_with_options(
            policy.version.id,
            input.input_set_id,
            super::ComplianceExecutionOptions {
                prior_job_id: Some(voom_core::JobId(completed.summary.job_id)),
                safety_policy_slug: Some("not-installed".to_owned()),
                ..super::ComplianceExecutionOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.source.code(), "POLICY_VALIDATION_ERROR");
    assert!(error.partial.is_none());
    assert_eq!(count_rows(&cp, "jobs").await, jobs);
    assert_eq!(count_rows(&cp, "issues").await, issues + 1);
}

#[tokio::test]
async fn resume_rejects_deleted_phase_row_even_with_successful_evidence() {
    ensure_policy_verify_worker();
    let (cp, _tmp) = cp().await;
    let media_dir = tempfile::tempdir().unwrap();
    let media_path = media_dir.path().join("movie.mkv");
    tokio::fs::write(&media_path, b"crash-window verified bytes")
        .await
        .unwrap();
    let policy = cp
        .create_policy_document(
            "resume-verification-crash-window",
            "policy \"resume verification crash window\" { \
               phase verify { verify artifact } \
             }",
        )
        .await
        .unwrap();
    let (file_version_id, media_snapshot_id) =
        scanned_snapshot_for_existing_file(&cp, &media_path).await;
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "resume-verification-crash-window".to_owned(),
            file_version_id,
            media_snapshot_id,
            container: "mkv".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();
    let completed = cp
        .execute_compliance_policy_with_runtime_registry_and_options_for_test(
            policy.version.id,
            input.input_set_id,
            WorkerRuntimeRegistry::new(),
            super::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap();
    let prior_job_id = voom_core::JobId(completed.summary.job_id);

    sqlx::query("DELETE FROM workflow_file_phase_summaries WHERE job_id = ?")
        .bind(i64::try_from(prior_job_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query("DELETE FROM workflow_phase_summaries WHERE job_id = ?")
        .bind(i64::try_from(prior_job_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query("DELETE FROM workflow_summaries WHERE job_id = ?")
        .bind(i64::try_from(prior_job_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'failed' WHERE id = ?")
        .bind(i64::try_from(prior_job_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let prior_ticket: (String, String, String) =
        sqlx::query_as("SELECT state, payload, result FROM tickets WHERE job_id = ?")
            .bind(i64::try_from(prior_job_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let prior_payload: serde_json::Value = serde_json::from_str(&prior_ticket.1).unwrap();
    assert_eq!(prior_ticket.0, "succeeded");
    assert_eq!(prior_payload["workflow_id"], "workflow-1-file-1-phase-0");
    assert_eq!(prior_payload["branch_id"], "root");

    let error = cp
        .resume_phase_barrier_with_runtimes(
            prior_job_id,
            policy.version.id,
            input.input_set_id,
            super::ComplianceExecutionOptions::default(),
            WorkerRuntimeRegistry::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error.source, voom_core::VoomError::PolicyExecution(_)),
        "cursor/row disagreement must fail closed: {:?}",
        error.source
    );
    let job_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(job_count, 1, "resume must fail before opening a new job");
    let evidence_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_verifications")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(evidence_count, 1);
    assert_eq!(count(&cp, EventKind::ArtifactVerificationStarted).await, 1);
}

fn ensure_policy_verify_worker() {
    cargo_bin_or_build("voom-verify-artifact-worker", "voom-verify-artifact-worker").unwrap();
}

#[tokio::test]
async fn report_mutates_no_durable_work_or_issue_tables() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;
    let before = boundary_counts(&cp).await;

    cp.generate_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    assert_eq!(before, boundary_counts(&cp).await);
}

#[tokio::test]
async fn apply_mutates_only_issues_and_issue_events() {
    let (cp, _tmp) = cp().await;
    let (policy_version_id, input_set_id, _document_id) = seed_noncompliant(&cp).await;
    let before = boundary_counts(&cp).await;

    cp.apply_compliance_report(policy_version_id, input_set_id)
        .await
        .unwrap();

    let after = boundary_counts(&cp).await;
    assert!(after.count("issues") > before.count("issues"));
    assert!(after.count("events") > before.count("events"));
    assert_eq!(after.count("jobs"), before.count("jobs"));
    assert_eq!(after.count("tickets"), before.count("tickets"));
    assert_eq!(after.count("leases"), before.count("leases"));
    assert_eq!(
        after.count("artifact_handles"),
        before.count("artifact_handles")
    );
}

const REPORT_READ_ONLY_TABLES: &[&str] = &[
    "issues",
    "events",
    "jobs",
    "tickets",
    "leases",
    "workers",
    "worker_capabilities",
    "worker_grants",
    "artifact_handles",
    "artifact_locations",
    "artifact_lineage",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundaryCounts(Vec<(&'static str, i64)>);

impl BoundaryCounts {
    fn count(&self, table: &str) -> i64 {
        self.0
            .iter()
            .find_map(|(name, count)| (*name == table).then_some(*count))
            .unwrap()
    }
}

async fn boundary_counts(cp: &crate::ControlPlane) -> BoundaryCounts {
    BoundaryCounts(table_counts(cp).await)
}

async fn table_counts(cp: &crate::ControlPlane) -> Vec<(&'static str, i64)> {
    let mut counts = Vec::with_capacity(REPORT_READ_ONLY_TABLES.len());
    for table in REPORT_READ_ONLY_TABLES {
        counts.push((*table, count_rows(cp, table).await));
    }
    counts
}

async fn count_rows(cp: &crate::ControlPlane, table: &str) -> i64 {
    let query = format!("SELECT COUNT(*) FROM {table}");
    sqlx::query_scalar::<_, i64>(&query)
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

const DURABLE_POLICY_EXECUTION_TABLES: &[&str] = &[
    "issues",
    "events",
    "policy_input_sets",
    "policy_input_set_fixture_labels",
    "policy_input_synthetic_targets",
    "policy_media_snapshot_inputs",
    "policy_identity_evidence_inputs",
    "policy_bundle_target_inputs",
    "policy_quality_profile_selections",
    "policy_issue_inputs",
];

async fn durable_policy_execution_rows(cp: &crate::ControlPlane) -> Vec<(&'static str, String)> {
    let mut snapshots = Vec::with_capacity(DURABLE_POLICY_EXECUTION_TABLES.len());
    for table in DURABLE_POLICY_EXECUTION_TABLES {
        snapshots.push((*table, ordered_table_json(cp, table).await));
    }
    snapshots
}

async fn ordered_table_json(cp: &crate::ControlPlane, table: &str) -> String {
    let table_identifier = quoted_identifier(table);
    let pragma = format!("PRAGMA table_info({table_identifier})");
    let columns = sqlx::query(&pragma)
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get::<String, _>("name"))
        .collect::<Vec<_>>();
    assert!(!columns.is_empty(), "{table} has no columns");
    let object_fields = columns
        .iter()
        .map(|column| {
            let literal = column.replace('\'', "''");
            format!("'{literal}', {}", quoted_identifier(column))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let order = columns
        .iter()
        .map(|column| quoted_identifier(column))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!(
        "SELECT COALESCE(json_group_array(json(row_json)), '[]') \
         FROM ( \
             SELECT json_object({object_fields}) AS row_json \
             FROM {table_identifier} \
             ORDER BY {order} \
         )"
    );
    sqlx::query_scalar(&query)
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

fn quoted_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

async fn scanned_snapshot_with_video(
    cp: &crate::ControlPlane,
) -> (voom_core::FileVersionId, voom_core::MediaSnapshotId) {
    let (provider_relative_locator, content_hash, size_bytes) =
        materialized_scan_source(cp, "remux-roots.mp4", b"remux source").await;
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
        panic!("expected a new file asset");
    };
    let snapshot = cp
        .record_media_snapshot(
            file_version_id,
            None,
            serde_json::json!({
                "format": "test",
                "container": { "format_name": "mp4" },
                "streams": [
                    {
                        "id": "stream-0",
                        "index": 0,
                        "kind": "video",
                        "codec_name": "h264"
                    }
                ]
            }),
            T0,
        )
        .await
        .unwrap();
    (file_version_id, snapshot.id)
}

async fn scanned_snapshot_for_existing_file(
    cp: &crate::ControlPlane,
    path: &std::path::Path,
) -> (voom_core::FileVersionId, voom_core::MediaSnapshotId) {
    let root_path = path.parent().unwrap();
    voom_store::test_support::set_test_storage_root_path(cp.pool_for_test(), root_path)
        .await
        .unwrap();
    let relative_locator = path.file_name().unwrap().to_string_lossy();
    let bytes = std::fs::read(path).unwrap();
    let content_hash = format!("blake3:{}", blake3::hash(&bytes).to_hex());
    let size_bytes = u64::try_from(bytes.len()).unwrap();
    let outcome = cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    &relative_locator,
                ),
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
        panic!("expected a new file asset");
    };
    let snapshot = cp
        .record_media_snapshot(
            file_version_id,
            None,
            serde_json::json!({
                "format": "test",
                "container": { "format_name": "mkv" },
                "streams": [{
                    "id": "stream-0",
                    "index": 0,
                    "kind": "video",
                    "codec_name": "h264"
                }]
            }),
            T0,
        )
        .await
        .unwrap();
    (file_version_id, snapshot.id)
}

async fn materialized_scan_source(
    cp: &crate::ControlPlane,
    name: &str,
    bytes: &[u8],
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
    let path = Path::new(&database_path).parent().unwrap().join(name);
    std::fs::write(&path, bytes).unwrap();
    (
        voom_store::test_support::test_relative_locator(&path.display().to_string()),
        format!("blake3:{}", blake3::hash(bytes).to_hex()),
        u64::try_from(bytes.len()).unwrap(),
    )
}

async fn register_policy_worker_with_extra(
    cp: &crate::ControlPlane,
    operation: OperationKind,
    name: &str,
    extra: serde_json::Value,
) -> voom_core::WorkerId {
    let worker = cp
        .register_worker(RegisterWorkerInput {
            name: name.to_owned(),
            kind: WorkerKind::Synthetic,
        })
        .await
        .unwrap();
    let operation_name = operation_name(operation);
    let operation = TicketOperation::new(operation_name).unwrap();
    cp.record_capability(NewCapability {
        worker_id: worker.id,
        operation: operation.clone(),
        codecs: Vec::new(),
        hardware: Vec::new(),
        artifact_access: Vec::new(),
        extra,
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: worker.id,
        can_execute: vec![operation],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: serde_json::json!({ operation_name: 1 }),
    })
    .await
    .unwrap();
    worker.id
}

fn operation_name(operation: OperationKind) -> &'static str {
    operation.as_str()
}

#[tokio::test]
async fn unknown_named_profile_blocks_before_planning() {
    let (cp, _tmp) = cp().await;
    let policy = cp
        .create_policy_document(
            "transcode-unknown-profile",
            "policy \"transcode unknown profile\" { phase normalize { transcode video to hevc using profile \"nope\" } }",
        )
        .await
        .unwrap();
    let input_set_id = transcodable_input(&cp, "transcode-unknown-input").await;

    let err = cp
        .generate_compliance_report(policy.version.id, input_set_id)
        .await
        .unwrap_err();

    assert_eq!(err.code(), "CONFIG_INVALID");
}

#[tokio::test]
async fn known_named_profile_resolves_default_hevc_before_planning() {
    let (cp, _tmp) = cp().await;
    let policy = cp
        .create_policy_document(
            "transcode-default-hevc",
            "policy \"transcode default hevc\" { phase normalize { transcode video to hevc } }",
        )
        .await
        .unwrap();
    let input_set_id = transcodable_input(&cp, "transcode-default-input").await;

    let data = cp
        .generate_compliance_report(policy.version.id, input_set_id)
        .await
        .unwrap();

    let node = data
        .plan
        .nodes
        .iter()
        .find(|node| node.operation_kind == PlanOperationKind::TranscodeVideo)
        .unwrap();
    assert_eq!(node.status, voom_plan::NodeStatus::Planned);
    assert_eq!(node.operation_payload["profile"], "default-hevc");
    assert_eq!(
        node.operation_payload["resolved_profile"]["encoder"],
        "libx265"
    );
    assert_eq!(node.operation_payload["resolved_profile"]["crf"], 23);
}

#[tokio::test]
async fn read_compliance_run_report_unknown_job_is_not_found() {
    let (cp, _tmp) = cp().await;

    let err = cp
        .read_compliance_run_report(voom_core::JobId(999_999))
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            voom_core::VoomError::NotFound(ref message)
                if message.contains("no job with id 999999")
        ),
        "unknown job must be NotFound(no job with id), got {err:?}"
    );
}

#[tokio::test]
async fn compliance_audio_extract_outputs_preserve_ticket_and_descriptor_order() {
    let (cp, _tmp) = cp().await;
    let job = cp
        .open_job(voom_store::repo::execution::jobs::NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let ticket = cp
        .create_ticket(NewTicket {
            job_id: Some(job.id),
            kind: TicketOperation::new("synthetic.workflow.operation.extract_audio").unwrap(),
            priority: 0,
            payload: serde_json::json!({}),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    let result = serde_json::json!({
        "result_file_location_id": 11,
        "outputs": [
            published_extract_output("output-a", "a-1", 1, 11, 1),
            published_extract_output("output-b", "a-2", 2, 12, 2)
        ]
    });
    sqlx::query(
        "UPDATE tickets SET state = 'succeeded', result = ?, state_changed_at = ? WHERE id = ?",
    )
    .bind(serde_json::to_string(&result).unwrap())
    .bind("1970-01-01T00:00:00Z")
    .bind(i64::try_from(ticket.id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let outputs = cp.audio_extract_outputs_for_job(job.id).await.unwrap();

    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].output_id(), Some("output-a"));
    assert_eq!(outputs[1].output_id(), Some("output-b"));

    let legacy = cp
        .create_ticket(NewTicket {
            job_id: Some(job.id),
            kind: TicketOperation::new("synthetic.workflow.operation.extract_audio").unwrap(),
            priority: 0,
            payload: serde_json::json!({}),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    let legacy_result = historical_extract_result();
    sqlx::query(
        "UPDATE tickets SET state = 'succeeded', result = ?, state_changed_at = ? WHERE id = ?",
    )
    .bind(serde_json::to_string(&legacy_result).unwrap())
    .bind("1970-01-01T00:00:00Z")
    .bind(i64::try_from(legacy.id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let outputs = cp.audio_extract_outputs_for_job(job.id).await.unwrap();
    assert_eq!(outputs.len(), 3);
    assert_eq!(outputs[2].result_file_location_id(), 26);
    assert!(outputs[2].is_legacy_singleton());
}

fn published_extract_output(
    output_id: &str,
    source_snapshot_stream_id: &str,
    source_provider_stream_index: u32,
    result_file_location_id: u64,
    seed: u64,
) -> serde_json::Value {
    serde_json::json!({
        "operation_output_id": 100 + seed,
        "output_id": output_id,
        "source_file_version_id": 200 + seed,
        "source_media_snapshot_id": 300 + seed,
        "source_snapshot_stream_id": source_snapshot_stream_id,
        "source_provider_stream_index": source_provider_stream_index,
        "role": "extract_audio_sidecar",
        "staged_artifact_handle_id": 400 + seed,
        "staged_artifact_location_id": 500 + seed,
        "verification_id": 600 + seed,
        "commit_record_id": 700 + seed,
        "result_file_version_id": 800 + seed,
        "result_file_location_id": result_file_location_id,
        "result_file_asset_id": 900 + seed,
        "result_media_snapshot_id": 1000 + seed,
        "bundle_member_id": 1100 + seed,
        "lineage_id": 1200 + seed,
        "staging_path": format!("/stage/{output_id}.ogg"),
        "target_path": format!("/target/{output_id}.ogg")
    })
}

#[derive(serde::Serialize)]
struct HistoricalExecuteExtractAudioReport {
    job_id: u64,
    ticket_id: u64,
    lease_id: u64,
    source_file_version_id: u64,
    source_file_location_id: u64,
    staged_artifact_handle_id: u64,
    staged_artifact_location_id: u64,
    verification_id: u64,
    commit_record_id: u64,
    result_file_version_id: u64,
    result_file_location_id: u64,
    staging_path: &'static str,
    target_path: &'static str,
    commit_recovery_required: Option<serde_json::Value>,
}

fn historical_extract_result() -> serde_json::Value {
    serde_json::to_value(HistoricalExecuteExtractAudioReport {
        job_id: 1,
        ticket_id: 2,
        lease_id: 3,
        source_file_version_id: 20,
        source_file_location_id: 21,
        staged_artifact_handle_id: 21,
        staged_artifact_location_id: 22,
        verification_id: 23,
        commit_record_id: 24,
        result_file_version_id: 25,
        result_file_location_id: 26,
        staging_path: "/stage/legacy.ogg",
        target_path: "/target/legacy.ogg",
        commit_recovery_required: Some(serde_json::json!({
            "recovery_reason": "historical recovery payload remains opaque"
        })),
    })
    .unwrap()
}

#[test]
fn compliance_audio_extract_outputs_reject_incomplete_published_members() {
    let result = serde_json::json!({
        "outputs": [{
            "output_id": "incomplete",
            "result_file_location_id": 1
        }]
    });

    let error = super::decode_compliance_extract_result(TicketId(42), &result).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("audio extraction ticket 42 published output is malformed")
    );
}

#[test]
fn compliance_audio_extract_outputs_reject_unknown_published_fields() {
    let mut output = published_extract_output("output-a", "a-1", 1, 11, 1);
    output["unexpected"] = serde_json::json!(true);
    let result = serde_json::json!({ "outputs": [output] });

    let error = super::decode_compliance_extract_result(TicketId(42), &result).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("audio extraction ticket 42 published output is malformed")
    );
}

#[test]
fn compliance_audio_extract_outputs_reject_unknown_legacy_fields() {
    let mut result = historical_extract_result();
    result["unexpected"] = serde_json::json!(true);

    let error = super::decode_compliance_extract_result(TicketId(42), &result).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("audio extraction ticket 42 legacy result is malformed")
    );
}

#[tokio::test]
async fn compliance_audio_synthesis_companions_preserve_ticket_and_descriptor_order() {
    let (cp, _tmp) = cp().await;
    let job = cp
        .open_job(voom_store::repo::execution::jobs::NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let replacement = create_transcode_audio_ticket(&cp, job.id).await;
    let synthesis = create_transcode_audio_ticket(&cp, job.id).await;
    set_succeeded_ticket_result(
        &cp,
        replacement.id,
        &serde_json::json!({"result_file_location_id": 10}),
    )
    .await;
    set_succeeded_ticket_result(
        &cp,
        synthesis.id,
        &serde_json::json!({
            "synthesis_operation_id": "node-synthesis",
            "synthesis_operation_key": "synthesize:7:node-synthesis",
            "synthesized_companions": [
                published_synthesis_companion("companion-a", "a-1", 1, 3, 1),
                published_synthesis_companion("companion-b", "a-2", 2, 4, 2)
            ]
        }),
    )
    .await;

    let companions = cp.audio_synthesis_companions_for_job(job.id).await.unwrap();

    assert_eq!(companions.len(), 2);
    assert_eq!(companions[0].synthesis_operation_id, "node-synthesis");
    assert_eq!(
        companions[0].synthesis_operation_key,
        "synthesize:7:node-synthesis"
    );
    assert_eq!(companions[0].companion.companion_id, "companion-a");
    assert_eq!(companions[1].companion.companion_id, "companion-b");
    assert_eq!(companions[1].companion.result_provider_stream_index, 4);
}

#[test]
fn compliance_audio_synthesis_companions_reject_incomplete_or_unknown_fields() {
    let incomplete = serde_json::json!({
        "synthesis_operation_id": "node-synthesis",
        "synthesized_companions": [
            published_synthesis_companion("companion-a", "a-1", 1, 3, 1)
        ]
    });
    let error = super::decode_compliance_synthesis_result(TicketId(42), &incomplete).unwrap_err();
    assert!(error.to_string().contains(
        "audio synthesis ticket 42 must contain operation id, operation key, and non-empty"
    ));

    let mut companion = published_synthesis_companion("companion-a", "a-1", 1, 3, 1);
    companion["unexpected"] = serde_json::json!(true);
    let malformed = serde_json::json!({
        "synthesis_operation_id": "node-synthesis",
        "synthesis_operation_key": "synthesize:7:node-synthesis",
        "synthesized_companions": [companion]
    });
    let error = super::decode_compliance_synthesis_result(TicketId(42), &malformed).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("audio synthesis ticket 42 companion is malformed")
    );
}

async fn create_transcode_audio_ticket(
    cp: &crate::ControlPlane,
    job_id: voom_core::JobId,
) -> voom_store::repo::execution::tickets::Ticket {
    cp.create_ticket(NewTicket {
        job_id: Some(job_id),
        kind: TicketOperation::new("synthetic.workflow.operation.transcode_audio").unwrap(),
        priority: 0,
        payload: serde_json::json!({}),
        max_attempts: 1,
        created_at: T0,
    })
    .await
    .unwrap()
}

async fn set_succeeded_ticket_result(
    cp: &crate::ControlPlane,
    ticket_id: voom_core::TicketId,
    result: &serde_json::Value,
) {
    sqlx::query(
        "UPDATE tickets SET state = 'succeeded', result = ?, state_changed_at = ? WHERE id = ?",
    )
    .bind(serde_json::to_string(result).unwrap())
    .bind("1970-01-01T00:00:00Z")
    .bind(i64::try_from(ticket_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

fn published_synthesis_companion(
    companion_id: &str,
    source_snapshot_stream_id: &str,
    source_provider_stream_index: u32,
    result_provider_stream_index: u32,
    seed: u64,
) -> serde_json::Value {
    serde_json::json!({
        "ordinal": seed - 1,
        "companion_id": companion_id,
        "source_file_version_id": 100 + seed,
        "source_media_snapshot_id": 200 + seed,
        "source_snapshot_stream_id": source_snapshot_stream_id,
        "source_provider_stream_index": source_provider_stream_index,
        "result_file_version_id": 300 + seed,
        "result_file_location_id": 400 + seed,
        "result_media_snapshot_id": 500 + seed,
        "result_snapshot_stream_id": companion_id,
        "result_provider_stream_index": result_provider_stream_index,
        "artifact_handle_id": 600 + seed,
        "artifact_location_id": 700 + seed,
        "lineage_id": 800 + seed,
        "location": format!("/target/{companion_id}.mkv"),
        "codec": "aac",
        "channels": 2,
        "language": "eng",
        "title": "Main",
        "disposition_default": true,
        "disposition_forced": false,
        "disposition_commentary": false
    })
}

#[tokio::test]
async fn read_compliance_run_report_in_flight_job_has_no_summary() {
    let (cp, _tmp) = cp().await;
    // A job that opened but never finalized a workflow summary row: the read must
    // distinguish "still running / not a workflow job" from an unknown job id.
    let job = cp
        .open_job(voom_store::repo::execution::jobs::NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();

    let err = cp.read_compliance_run_report(job.id).await.unwrap_err();

    assert!(
        matches!(
            err,
            voom_core::VoomError::NotFound(ref message)
                if message.contains("no completed workflow summary")
        ),
        "in-flight job must be NotFound(no completed workflow summary), got {err:?}"
    );
}

#[tokio::test]
async fn read_compliance_run_report_zero_phase_job_is_ok_and_empty() {
    let (cp, _tmp) = cp().await;
    let source = load_policy_fixture("fixtures/policies/container-metadata.voom").unwrap();
    let created = cp
        .create_policy_document("container-metadata", &source)
        .await
        .unwrap();
    // The compliant-baseline input set targets synthetic variants, so the
    // coordinator's active *file* set is empty: a job opens with a summary row
    // but records zero phase rows.
    let input = cp
        .create_policy_input_set(load_fixture(FixtureName::SyntheticCompliantBaseline).unwrap())
        .await
        .unwrap();
    let outcome = cp
        .run_phase_barrier(
            created.version.id,
            input.id,
            crate::cases::policy::compliance::ComplianceExecutionOptions::default(),
        )
        .await
        .unwrap();

    let view = cp.read_compliance_run_report(outcome.job_id).await.unwrap();

    assert_eq!(view.summary.job_id, outcome.job_id.0);
    assert!(view.phases.is_empty(), "no file targets => no phase rows");
    assert!(view.file_phases.is_empty());
    assert_eq!(view.latest_phase_index, None);
}

#[tokio::test]
async fn read_compliance_run_report_orders_phases_and_points_at_latest() {
    use voom_store::repo::execution::workflow_summaries::{
        NewPhaseSummary, NewWorkflowSummary, PhaseOutcome, PhaseReport,
    };

    let (cp, _tmp) = cp().await;
    let job = cp
        .open_job(voom_store::repo::execution::jobs::NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    cp.workflow_summaries()
        .insert_summary(
            NewWorkflowSummary {
                job_id: job.id,
                branch_count: 1,
                ticket_count: 2,
                dispatch_count: 2,
                retry_count: 0,
                failure_count: 0,
                peak_active_workflow_leases: 1,
                elapsed: std::time::Duration::from_millis(1),
                per_operation: serde_json::json!({}),
            },
            T0,
        )
        .await
        .unwrap();
    // Insert ordinal 1 before ordinal 0 to prove the read returns them ascending
    // regardless of write order.
    for (ordinal, name) in [(1u32, "audio"), (0u32, "remux")] {
        cp.workflow_summaries()
            .upsert_phase_summary(
                NewPhaseSummary {
                    job_id: job.id,
                    phase_ordinal: ordinal,
                    phase_name: name.to_owned(),
                    outcome: PhaseOutcome::Completed,
                    report: Some(PhaseReport {
                        report_id: format!("report_{name}"),
                        report: serde_json::json!({ "report_id": format!("report_{name}") }),
                    }),
                },
                T0,
            )
            .await
            .unwrap();
    }

    let view = cp.read_compliance_run_report(job.id).await.unwrap();

    assert_eq!(view.phases.len(), 2);
    assert_eq!(view.phases[0].phase_ordinal, 0);
    assert_eq!(view.phases[0].phase_name, "remux");
    assert_eq!(view.phases[1].phase_ordinal, 1);
    assert_eq!(view.phases[1].phase_name, "audio");
    assert_eq!(view.latest_phase_index, Some(1));
    assert_eq!(
        view.phases[view.latest_phase_index.unwrap()]
            .report_id
            .as_deref(),
        Some("report_audio"),
        "latest index points at the highest-ordinal phase's report"
    );
}

fn backup_evidence_plan(nodes: Vec<voom_plan::PlanNode>) -> voom_plan::ExecutionPlan {
    voom_plan::ExecutionPlan {
        schema_version: 1,
        plan_id: "plan_backup_evidence".to_owned(),
        plan_hash: "blake3:plan".to_owned(),
        policy: voom_plan::PolicyIdentity {
            slug: "backup".to_owned(),
            source_hash: "abc".to_owned(),
            document_id: Some(voom_core::PolicyDocumentId(1)),
            version_id: Some(voom_core::PolicyVersionId(2)),
        },
        input: voom_plan::InputIdentity {
            slug: Some("synthetic".to_owned()),
            source_label: None,
            input_set_id: Some(voom_core::PolicyInputSetId(3)),
            fixture_labels: vec!["synthetic".to_owned()],
        },
        generated_at: None,
        summary: voom_plan::PlanSummary::default(),
        nodes,
        edges: Vec::new(),
        warnings: Vec::new(),
        diagnostics: Vec::new(),
        provenance: voom_plan::PlanProvenance::default(),
    }
}

fn file_version_target_node(file_version_id: u64) -> voom_plan::PlanNode {
    voom_plan::PlanNode {
        node_id: "target".to_owned(),
        phase_name: "normalize".to_owned(),
        ordinal: 0,
        target: voom_plan::TargetRef::FileVersion {
            id: voom_core::FileVersionId(file_version_id),
        },
        operation_kind: voom_plan::PlanOperationKind::Remux,
        operation_payload: serde_json::json!({}),
        observed_state: None,
        status: voom_plan::NodeStatus::Planned,
        status_reason: String::new(),
        capability_hints: voom_plan::CapabilityHints::default(),
        scheduling_hints: voom_plan::SchedulingHints::default(),
        resource_estimates: voom_plan::ResourceEstimates::default(),
        artifact_expectations: voom_plan::ArtifactExpectations::default(),
        safety_hints: voom_plan::SafetyHints::default(),
    }
}

fn synthetic_node() -> voom_plan::PlanNode {
    voom_plan::PlanNode {
        target: voom_plan::TargetRef::Synthetic {
            key: "movie-a".to_owned(),
            kind: voom_policy::TargetKind::MediaWork,
        },
        ..file_version_target_node(0)
    }
}

#[test]
fn plan_file_version_targets_collects_file_version_targets_only() {
    let plan = backup_evidence_plan(vec![
        file_version_target_node(11),
        synthetic_node(),
        file_version_target_node(22),
    ]);

    let ids: Vec<u64> = super::plan_file_version_targets(&plan)
        .into_iter()
        .map(|id| id.0)
        .collect();

    assert_eq!(ids, vec![11, 22]);
}

#[tokio::test]
async fn backup_evidence_for_plan_surfaces_seeded_backups() {
    let (cp, _tmp) = cp().await;
    let pool = cp.pool_for_test();
    let file_asset_id = sqlx::query("INSERT INTO file_assets (created_at) VALUES (?)")
        .bind("1970-01-01T00:00:00Z")
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let file_version_id = voom_core::FileVersionId(
        u64::try_from(
            sqlx::query(
                "INSERT INTO file_versions \
                 (file_asset_id, content_hash, size_bytes, produced_by, created_at) \
                 VALUES (?, 'blake3:source', 3, 'external_observed', ?)",
            )
            .bind(file_asset_id)
            .bind("1970-01-01T00:00:00Z")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid(),
        )
        .unwrap(),
    );
    let job_id = voom_core::JobId(
        u64::try_from(
            sqlx::query(
                "INSERT INTO jobs (kind, state, priority, created_at, updated_at) \
                 VALUES ('backup-test', 'open', 0, ?, ?)",
            )
            .bind("1970-01-01T00:00:00Z")
            .bind("1970-01-01T00:00:00Z")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid(),
        )
        .unwrap(),
    );
    let ticket_id = voom_core::TicketId(
        u64::try_from(
            sqlx::query(
                "INSERT INTO tickets \
                 (job_id, kind, state, priority, payload, attempt, max_attempts, \
                  next_eligible_at, created_at, state_changed_at) \
                 VALUES (?, 'backup-test', 'leased', 0, '{}', 1, 3, ?, ?, ?)",
            )
            .bind(i64::try_from(job_id.0).unwrap())
            .bind("1970-01-01T00:00:00Z")
            .bind("1970-01-01T00:00:00Z")
            .bind("1970-01-01T00:00:00Z")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid(),
        )
        .unwrap(),
    );

    let backup = cp
        .backups()
        .insert_pending(
            voom_store::repo::media::backups::NewBackup {
                source_file_version_id: file_version_id,
                job_id,
                ticket_id,
                provider: "voom-backup-worker".to_owned(),
                destination_path: format!("/backups/v{}/movie.mkv", file_version_id.0),
            },
            T0,
        )
        .await
        .unwrap();
    cp.backups()
        .mark_verified(backup.id, 3, "blake3:source", T0)
        .await
        .unwrap();

    let plan = backup_evidence_plan(vec![file_version_target_node(file_version_id.0)]);
    let evidence = cp.backup_evidence_for_plan(&plan).await.unwrap();

    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].source_file_version_id, file_version_id.0);
    assert_eq!(evidence[0].status, "verified");
    assert_eq!(evidence[0].checksum.as_deref(), Some("blake3:source"));
}

#[tokio::test]
async fn compatibility_mixed_compliance_apply_waits_for_writer_before_reading() {
    let (cp, _tmp) = cp().await;
    let (version, input, _) = seed_noncompliant(&cp).await;
    let mut report = cp.generate_compliance_report(version, input).await.unwrap();
    let mut compliant = report
        .report
        .checks
        .iter()
        .find(|check| check.issue_action_hint == voom_plan::IssueActionHint::CreateOrUpdatePlanned)
        .unwrap()
        .clone();
    compliant.check_id = "already-retained".to_owned();
    compliant.node_id = "already-retained".to_owned();
    compliant.issue_action_hint = voom_plan::IssueActionHint::ResolveMatching;
    report.report.checks.insert(0, compliant);

    // Connection-local zero busy budgets make the acquisition boundary observable:
    // immediate BEGIN fails here; deferred BEGIN reads, then fails at issues insert.
    let mut connections = Vec::new();
    for _ in 0..cp.pool_for_test().options().get_max_connections() {
        let mut connection = cp.pool_for_test().acquire().await.unwrap();
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut *connection)
            .await
            .unwrap();
        connections.push(connection);
    }
    drop(connections);
    let writer = cp
        .pool_for_test()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        cp.apply_generated_compliance_report(&report, version),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("compliance: apply_generated_compliance_report"),
        "contention must occur before any read: {error}"
    );
    assert!(!error.to_string().contains("issues insert"), "{error}");
    writer.rollback().await.unwrap();
    // Anti-vacuity: the same report creates its planned issue after the lock clears.
    let result = cp
        .apply_generated_compliance_report(&report, version)
        .await
        .unwrap();
    assert!(result.issues.created_count > 0);
    assert!(result.issues.skipped_count > 0);
}
