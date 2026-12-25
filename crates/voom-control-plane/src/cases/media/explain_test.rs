use serde_json::json;
use voom_core::ErrorCode;
use voom_store::test_support::seed_synthetic_rooted_locations;

use super::*;
use crate::cases::cp;

async fn run(cp: &ControlPlane, sql: &'static str) {
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

fn at(path: &str) -> ExplainSubject {
    ExplainSubject::Path {
        path: path.to_owned(),
        root: None,
    }
}

/// Version 2 at `/synthetic-2.mkv` was made from version 1 by ticket 20 of job 7, whose first
/// attempt failed. Its phase also has a skipped statement. Job 9 worked on version 2 later.
async fn converted_file(cp: &ControlPlane) {
    seed_synthetic_rooted_locations(cp.pool_for_test(), 1, 2)
        .await
        .unwrap();
    for sql in [
        "UPDATE file_versions SET produced_by = 'transcode', produced_from_version_id = 1 \
         WHERE id = 2",
        "INSERT INTO media_snapshots VALUES (3, 1, NULL, '2026-01-01T00:00:00Z', \
         '{\"container\":{\"bit_rate\":9},\"raw\":{\"ffprobe_json\":{}}}')",
        "INSERT INTO jobs (id, kind, state, created_at, updated_at) VALUES \
         (7, 'workflow', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'), \
         (9, 'workflow', 'open', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')",
        "INSERT INTO workflow_file_run_starts VALUES (7, 'b', 1, 0), (9, 'b', 2, 0)",
        "INSERT INTO workflow_file_progress VALUES \
         (7, 'b', 4, 0, 'terminal', 2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        // Another file of the same job.
        "INSERT INTO tickets (id, job_id, kind, state, payload, next_eligible_at, created_at, \
             state_changed_at) \
         VALUES (19, 7, 'synthetic.workflow.operation.transcode_video', 'succeeded', \
             '{\"workflow_id\":\"workflow-7-file-5-phase-1\",\"node_id\":\"policy-node_node_y\",\
               \"branch_id\":\"root\",\"rendered_payload\":{\"source_file_version_id\":1}}', \
             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO tickets (id, job_id, kind, state, payload, result, next_eligible_at, \
             created_at, state_changed_at) \
         VALUES (20, 7, 'synthetic.workflow.operation.transcode_video', 'succeeded', \
             '{\"workflow_id\":\"workflow-7-file-4-phase-1\",\"node_id\":\"policy-node_node_x\",\
               \"branch_id\":\"root\",\"rendered_payload\":{\"source_file_version_id\":1}}', \
             '{\"result_file_version_id\":2}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z')",
        "INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) \
         VALUES (4, 'w', 'local', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at, \
             last_heartbeat_at, ttl_seconds, release_reason, released_at) VALUES \
         (30, 20, 4, 'released', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
          '2026-01-01T00:00:00Z', 60, 'failed', '2026-01-01T00:00:00Z'), \
         (31, 20, 4, 'released', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
          '2026-01-01T00:00:00Z', 60, 'completed', '2026-01-01T00:00:00Z')",
        "INSERT INTO policy_decisions (job_id, branch_id, phase_ordinal, phase_name, \
             statement_ordinal, file_version_id, media_snapshot_id, location, kind, statement, \
             conditions, outcome, reason, settings, node_id, created_at) VALUES \
         (7, 'b', 1, 'video', 0, 1, 3, 'operations[0]', 'transcode_video', '{}', '[]', 'run', \
          'codec differs', '{\"crf\":20}', 'node_x', '2026-01-01T00:00:00Z'), \
         (7, 'b', 1, 'video', 1, 1, 3, 'operations[1]', 'clear_tags', '{}', '[]', 'skipped', \
          'condition not met', NULL, NULL, '2026-01-01T00:00:00Z')",
    ] {
        run(cp, sql).await;
    }
}

async fn commands(cp: &ControlPlane) {
    run(
        cp,
        "INSERT INTO tool_runs (run_id, node_id, worker_id, lease_id, ticket_id, purpose, tool, \
             program, args, cuda_visible_devices, started_at, duration_ms, exit_code, log_tail, \
             file_version_id, scan_session_id) \
         VALUES ('first', 1, 4, 30, 20, 'encode', 'ffmpeg', '/usr/bin/ffmpeg', \
              '[\"-i\",\"/in/It''s here.mkv\"]', NULL, '2026-01-01T00:00:00Z', 5, 1, 'no space', 1, NULL), \
             ('second', 1, 4, 31, 20, 'encode', 'ffmpeg', '/usr/bin/ffmpeg', '[\"-i\",\"\"]', \
              'GPU-1', '2026-01-01T00:00:00Z', 5, 0, '', 1, NULL), \
             ('scan', 1, 4, 3, 1, 'probe', 'ffprobe', 'ffprobe', '[]', NULL, \
              '2026-01-01T00:00:00Z', 5, 0, '', 1, 6)",
    )
    .await;
}

#[tokio::test]
async fn an_output_leads_back_to_its_decisions_and_every_command() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    commands(&cp).await;

    let explanation = cp.explain_file(&at("/synthetic-2.mkv")).await.unwrap();

    let versions: Vec<_> = explanation
        .versions
        .iter()
        .map(|version| version.file_version_id)
        .collect();
    assert_eq!(versions, [2, 1]);
    let jobs: Vec<_> = explanation.runs.iter().map(|run| run.job_id).collect();
    assert_eq!(jobs, [9, 7]);
    assert_eq!(explanation.scan_commands.len(), 1);
    assert_eq!(explanation.scan_commands[0].run_id, "scan");
    let phase = &explanation.runs[1].phases[0];
    assert_eq!((phase.ordinal, phase.name.as_deref()), (1, Some("video")));
    let planned_for = phase.planned_for.as_ref().unwrap();
    assert_eq!(
        planned_for.facts,
        Some(json!({"container": {"bit_rate": 9}}))
    );
    assert_eq!(phase.decisions[0].records, [20]);
    assert_eq!(phase.decisions[0].settings, Some(json!({"crf": 20})));
    assert_eq!(phase.decisions[1].outcome, "skipped");
    assert!(phase.decisions[1].records.is_empty());
    assert_eq!(phase.work.len(), 1);
    let work = &phase.work[0];
    assert_eq!(
        (work.record, work.operation.as_str()),
        (20, "transcode_video")
    );
    assert_eq!(work.result_file_version_ids, BTreeSet::from([2]));
    assert_eq!(work.note, None);
    assert_eq!(work.attempts.len(), 2);
    let failed = &work.attempts[0].commands[0];
    assert_eq!(failed.exit_code, Some(1));
    assert_eq!(
        failed.command_line,
        r"/usr/bin/ffmpeg -i '/in/It'\''s here.mkv'"
    );
    assert_eq!(
        work.attempts[1].commands[0].command_line,
        "CUDA_VISIBLE_DEVICES=GPU-1 /usr/bin/ffmpeg -i ''"
    );
}

#[tokio::test]
async fn the_original_leads_to_the_same_work() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;

    let from_output = cp.explain_file(&at("/synthetic-2.mkv")).await.unwrap();
    let from_original = cp.explain_file(&at("/synthetic-1.mkv")).await.unwrap();

    assert_eq!(from_original, from_output);
}

#[tokio::test]
async fn a_record_leaves_out_what_happened_to_the_file_later() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;

    let explanation = cp
        .explain_file(&ExplainSubject::Record(TicketId(20)))
        .await
        .unwrap();

    let versions: Vec<_> = explanation
        .versions
        .iter()
        .map(|version| version.file_version_id)
        .collect();
    assert_eq!(versions, [2, 1]);
    assert_eq!(explanation.runs.len(), 1);
    assert_eq!(explanation.runs[0].job_id, 7);
    let unknown = cp
        .explain_file(&ExplainSubject::Record(TicketId(21)))
        .await
        .unwrap_err();
    assert_eq!(unknown.error_code(), ErrorCode::NotFound);
}

#[tokio::test]
async fn older_work_says_that_its_command_was_not_recorded() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    run(&cp, "DELETE FROM policy_decisions").await;

    let explanation = cp.explain_file(&at("/synthetic-2.mkv")).await.unwrap();

    let phase = &explanation.runs[1].phases[0];
    assert!(phase.decisions.is_empty());
    assert_eq!(phase.planned_for, None);
    assert_eq!(phase.work[0].note, Some(NOT_RECORDED));
}

#[tokio::test]
async fn a_kept_original_says_why_with_its_numbers() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    run(
        &cp,
        "UPDATE tickets SET result = '{\"status\":\"original_kept\",\"kept\":{\
             \"reason\":\"over_size_limit\",\"source_bytes\":1000,\"result_bytes\":1100,\
             \"max_size_percent\":100}}' WHERE id = 20",
    )
    .await;

    let explanation = cp.explain_file(&at("/synthetic-1.mkv")).await.unwrap();

    let work = explanation
        .runs
        .iter()
        .flat_map(|run| &run.phases)
        .flat_map(|phase| &phase.work)
        .find(|work| work.record == 20)
        .unwrap();
    let kept = work.original_kept.as_ref().unwrap();
    assert!(
        kept.summary.contains("1100") && kept.summary.contains("1000"),
        "{}",
        kept.summary
    );
    assert_eq!(kept.details["max_size_percent"], json!(100));
}

#[tokio::test]
async fn a_quality_target_is_explained_with_its_tries() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    run(
        &cp,
        "UPDATE tickets SET result = json_set(result, '$.input_pre', json('{\"size_bytes\":1000}'), \
             '$.quality', json('{\"setting_name\":\"cq\",\
             \"samples\":{\"length_ms\":4000,\"positions_ms\":[2000,9000]},\
             \"tries\":[{\"setting\":28,\"average\":9500,\"estimated_bytes\":420}],\
             \"encodes\":[{\"setting\":28,\"written_as\":\"a/encode-1.mkv\",\"size_bytes\":410,\
             \"scores\":{\"average\":9460,\"worst_scenes\":9280}}]}')) WHERE id = 20",
    )
    .await;

    let explanation = cp.explain_file(&at("/synthetic-1.mkv")).await.unwrap();

    let work = explanation
        .runs
        .iter()
        .flat_map(|run| &run.phases)
        .flat_map(|phase| &phase.work)
        .find(|work| work.record == 20)
        .unwrap();
    let quality = work.quality.as_ref().unwrap();
    assert_eq!(
        quality.summary,
        "tried cq 28: 95.00; whole file with cq 28: 94.60, worst scenes 92.80, 41.0 % of the \
         original size"
    );
    assert_eq!(
        quality.details["samples"]["positions_ms"],
        json!([2000, 9000])
    );
}

#[tokio::test]
async fn an_unknown_path_is_reported() {
    let (cp, _tmp) = cp().await;

    let error = cp.explain_file(&at("/nowhere.mkv")).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::NotFound);
}

#[test]
fn files_of_two_nodes_at_one_path_need_a_root() {
    let file = |root: u64, node: &str, version: u64| FileAtPath {
        storage_root_id: StorageRootId(root),
        owner_node: Some(node.to_owned()),
        file_version_id: FileVersionId(version),
        is_there: true,
    };

    let error = versions_at_path("/a.mkv", &[file(1, "one", 5), file(2, "two", 6)]).unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    let message = error.to_string();
    assert!(
        message.contains("root 1 on one, root 2 on two"),
        "{message}"
    );

    // Two roots of one node that both contain the path hold the same file.
    let same_node = versions_at_path("/a.mkv", &[file(1, "one", 5), file(3, "one", 5)]);
    assert_eq!(same_node.unwrap(), [FileVersionId(5), FileVersionId(5)]);
}

#[test]
fn every_output_of_an_extraction_is_a_result() {
    let mut found = BTreeSet::new();
    collect_results(
        &json!({"result_file_version_id": 3, "outputs": [
            {"result_file_version_id": 3}, {"result_file_version_id": 4}
        ]}),
        &mut found,
    );
    assert_eq!(found, BTreeSet::from([3, 4]));
}
