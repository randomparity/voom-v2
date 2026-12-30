use voom_core::ErrorCode;
use voom_store::test_support::{TEST_STORAGE_ROOT_ID, seed_synthetic_rooted_locations};

use super::*;
use crate::cases::media::explain::ExplainSubject;
use crate::cases::{cp, on_one_connection};

pub(crate) async fn run(cp: &ControlPlane, sql: &'static str) {
    sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
}

/// `/synthetic-2.mkv` was made from `/synthetic-1.mkv`, and `/synthetic-3.mkv` is audio extracted
/// from it.
pub(in crate::cases::media) async fn converted_file(cp: &ControlPlane) {
    seed_synthetic_rooted_locations(cp.pool_for_test(), 1, 3)
        .await
        .unwrap();
    for sql in [
        "UPDATE file_versions SET produced_by = 'transcode', produced_from_version_id = 1, \
             file_asset_id = 1 WHERE id = 2",
        "UPDATE file_versions SET produced_by = 'transcode', produced_from_version_id = 1 \
         WHERE id = 3",
    ] {
        run(cp, sql).await;
    }
}

pub(in crate::cases::media) async fn checking_worker(cp: &ControlPlane) {
    for sql in [
        "INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at, node_id) \
         VALUES (4, 'w', 'local', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
             9000001)",
        "INSERT INTO worker_capabilities (worker_id, operation, codecs, hardware, \
             artifact_access) VALUES (4, 'check_finished_file', '[]', '[]', '[]')",
        "INSERT INTO worker_grants (worker_id, can_execute, can_access_read, can_access_write, \
             denies, max_parallel) \
         VALUES (4, '[\"check_finished_file\"]', '[]', '[]', '[]', '{\"check_finished_file\":1}')",
    ] {
        run(cp, sql).await;
    }
}

pub(in crate::cases::media) async fn finish(
    cp: &ControlPlane,
    record: u64,
    state: &str,
    result: Option<Value>,
) {
    sqlx::query("UPDATE tickets SET state = ?, result = ? WHERE id = ?")
        .bind(state)
        .bind(result.map(|result| result.to_string()))
        .bind(i64::try_from(record).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

async fn tickets(cp: &ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM tickets")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

#[tokio::test]
async fn either_file_leads_to_the_same_check() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;

    for path in ["/synthetic-1.mkv", "/synthetic-2.mkv"] {
        let requested = cp
            .request_original_check(path, Some(TEST_STORAGE_ROOT_ID))
            .await
            .unwrap();
        assert_eq!(requested.original.path, "/synthetic-1.mkv");
        assert_eq!(requested.finished.path, "/synthetic-2.mkv");

        let ticket = cp.tickets().get(TicketId(requested.record)).await.unwrap();
        let ticket = ticket.unwrap();
        assert_eq!(
            (ticket.state, ticket.job_id, ticket.max_attempts),
            (TicketState::Ready, None, 1)
        );
        let payload =
            WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload).unwrap();
        let access = payload.declared_artifact_access.unwrap();
        assert_eq!(access.entries().len(), 2);
        let dispatch = &payload.rendered_payload["media_dispatch"];
        let locator = |file: &str| dispatch[file]["provider_relative_locator"].clone();
        assert_eq!(locator("source"), "synthetic-2.mkv");
        assert_eq!(locator("original"), "synthetic-1.mkv");
        let hash = |file: &str| dispatch[file]["content_hash"].clone();
        assert_eq!(hash("expected"), "blake3:synthetic-fixture-2");
        assert_eq!(hash("original_expected"), "blake3:synthetic-fixture-1");
    }
}

/// A rebuilt film has fewer frames than its original, on purpose.
#[tokio::test]
async fn the_check_is_told_that_the_pictures_of_a_film_were_rebuilt() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;
    for sql in crate::cases::media::original_swaps::tests::CONVERSION {
        run(&cp, sql).await;
    }
    run(
        &cp,
        "INSERT INTO tickets (id, kind, state, priority, payload, result, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         VALUES (90, 'synthetic.workflow.operation.transcode_video', 'succeeded', 0, \
             '{\"rendered_payload\": {\"resolved_profile\": {\"deinterlace\": \"auto\"}}}', \
             '{\"status\": \"transcoded\"}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z')",
    )
    .await;

    for (sql, rebuilt) in [
        ("SELECT 1", false),
        (
            "UPDATE tickets SET payload = replace(payload, 'auto', 'film') WHERE id = 90",
            true,
        ),
    ] {
        run(&cp, sql).await;
        let requested = cp.request_original_check("/synthetic-1.mkv", None).await;
        let record = requested.unwrap().record;
        let ticket = cp.tickets().get(TicketId(record)).await.unwrap().unwrap();
        let dispatch = &ticket.payload["rendered_payload"]["media_dispatch"];
        assert_eq!(dispatch["film_rebuilt"], rebuilt, "{dispatch}");
        finish(&cp, record, "failed", None).await;
    }
}

#[tokio::test]
async fn of_several_finished_files_the_named_or_the_newest_is_checked() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;
    run(
        &cp,
        "UPDATE file_versions SET file_asset_id = 1, produced_from_version_id = 2 WHERE id = 3",
    )
    .await;

    for (path, finished) in [
        ("/synthetic-1.mkv", "/synthetic-3.mkv"),
        ("/synthetic-2.mkv", "/synthetic-2.mkv"),
        ("/synthetic-3.mkv", "/synthetic-3.mkv"),
    ] {
        let requested = on_one_connection(&cp, cp.request_original_check(path, None))
            .await
            .unwrap();
        assert_eq!(requested.original.path, "/synthetic-1.mkv");
        assert_eq!(requested.finished.path, finished);
    }
}

/// Hard links of one file are two locations of one version, and no media operation reads such a
/// file. The refusal says so for each name.
#[tokio::test]
async fn an_original_with_two_names_is_refused_for_each_of_them() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;
    let link = "UPDATE file_locations SET file_version_id = 1 WHERE id = 3";
    run(&cp, link).await;

    for path in ["/synthetic-1.mkv", "/synthetic-3.mkv"] {
        let error = cp.request_original_check(path, None).await.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::ConfigInvalid, "{error}");
        assert!(error.to_string().contains("multiple live"), "{error}");
    }
}

#[tokio::test]
async fn a_file_without_its_partner_is_refused() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;

    let audio = cp.request_original_check("/synthetic-3.mkv", None).await;
    let retired = "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 2";
    run(&cp, retired).await;
    let original = cp.request_original_check("/synthetic-1.mkv", None).await;

    for (result, reason) in [
        (audio, "the original of /synthetic-3.mkv is not known"),
        (original, "no file made from /synthetic-1.mkv is there"),
    ] {
        let error = result.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::NotFound);
        assert!(error.to_string().contains(reason), "{error}");
    }
    assert_eq!(tickets(&cp).await, 0);
}

#[tokio::test]
async fn without_a_worker_nothing_is_requested_or_awaited() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;

    let error = cp
        .request_original_check("/synthetic-2.mkv", None)
        .await
        .unwrap_err();

    let advice = "start its agent, and add check_finished_file to the operations";
    assert!(error.to_string().contains(advice), "{error}");
    assert_eq!(tickets(&cp).await, 0);

    checking_worker(&cp).await;
    let requested = cp
        .request_original_check("/synthetic-2.mkv", None)
        .await
        .unwrap();
    let state = cp.original_check(requested.record).await.unwrap();
    assert_eq!(state, OriginalCheckState::Unfinished);
    run(&cp, "DELETE FROM worker_grants").await;
    let error = cp.original_check(requested.record).await.unwrap_err();
    assert!(error.to_string().contains(advice), "{error}");
}

#[tokio::test]
async fn only_the_node_that_has_both_files_compares_them() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;
    for sql in [
        "INSERT INTO nodes SELECT 7, 'other', kind, status, registered_at, last_seen_at, \
             retired_at, heartbeat_ttl_seconds, auth_token_hash, auth_token_hint, metadata, epoch, \
             active_incarnation_id FROM nodes WHERE id = 9000001",
        "UPDATE workers SET node_id = 7 WHERE id = 4",
    ] {
        run(&cp, sql).await;
    }

    let other_worker = cp.request_original_check("/synthetic-2.mkv", None).await;
    for sql in [
        "UPDATE workers SET node_id = 9000001 WHERE id = 4",
        "CREATE TABLE other AS SELECT * FROM library_roots",
        "UPDATE other SET id = 8, owner_node_id = 7, provider_locator = '/other', \
             display_locator = '/other'",
        "INSERT INTO library_roots SELECT * FROM other",
        "UPDATE file_locations SET storage_root_id = 8 WHERE id = 1",
    ] {
        run(&cp, sql).await;
    }
    let other_owner = cp.request_original_check("/synthetic-2.mkv", None).await;

    for (result, reason) in [
        (other_worker, "node 9000001 has no running worker"),
        (other_owner, "belong to different nodes"),
    ] {
        let error = result.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::ConfigInvalid);
        assert!(error.to_string().contains(reason), "{error}");
    }
    assert_eq!(tickets(&cp).await, 0);
}

#[tokio::test]
async fn the_result_is_returned_and_explained_for_both_files() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;
    let requested = cp
        .request_original_check("/synthetic-2.mkv", None)
        .await
        .unwrap();
    let content = json!({"stated_ms": 9000, "errors": 0, "first_error": null, "streams": [
        {"kind": "video", "frames": 225, "start_ms": 0, "end_ms": 9000, "pauses_ms": 0}
    ]});
    // What the node agent and the control plane add.
    let result = json!({"problems": ["no audio"], "original": content, "finished": content,
        "agent_observed": {"outputs": []}, "artifact_access": {"validated": true}});
    finish(&cp, requested.record, "succeeded", Some(result)).await;

    let state = cp.original_check(requested.record).await.unwrap();

    let OriginalCheckState::Finished(result) = state else {
        unreachable!("{state:?}");
    };
    assert_eq!(result.problems, ["no audio"]);
    for path in ["/synthetic-1.mkv", "/synthetic-2.mkv"] {
        let subject = ExplainSubject::Path {
            path: path.to_owned(),
            root: None,
        };
        let checks = cp.explain_file(&subject).await.unwrap().checks;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].result.as_ref(), Some(&result));
        assert_eq!(checks[0].work.record, requested.record);
    }
}

#[tokio::test]
async fn a_failed_check_gives_its_reason() {
    let (cp, _tmp) = cp().await;
    converted_file(&cp).await;
    checking_worker(&cp).await;
    let requested = cp
        .request_original_check("/synthetic-2.mkv", None)
        .await
        .unwrap();
    finish(&cp, requested.record, "failed", None).await;

    let state = cp.original_check(requested.record).await.unwrap();

    let unknown = OriginalCheckState::Failed("no reason was recorded".to_owned());
    assert_eq!(state, unknown);
    run(&cp, "UPDATE tickets SET kind = 'probe_file'").await;
    let error = cp.original_check(requested.record).await.unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::NotFound);
}
