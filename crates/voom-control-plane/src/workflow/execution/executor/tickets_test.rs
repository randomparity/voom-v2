use std::sync::Arc;

use voom_core::{
    ArtifactAccessEntry, ArtifactAccessRight, ArtifactAccessTarget, FileLocationAccess,
    OperationKind, StorageRootAccess, StorageRootId, SystemClock,
};
use voom_store::repo::execution::jobs::NewJob;
use voom_store::test_support::{T0, TEST_STORAGE_ROOT_ID, seed_test_rooted_location};

use super::*;
use crate::workflow::execution::executor::WorkflowExecutorOptions;
use crate::workflow::execution::runtime::WorkerRuntimeRegistry;
use crate::workflow::plan::envelope::parent_envelope_output;
use crate::workflow::plan::model::{ConcurrencyPolicy, FanOutPolicy, TimingPolicy};

const SECOND_ROOT: StorageRootId = StorageRootId(9_000_002);

/// Seed a second root in the test library and make it the test root's backup
/// default — the two-root shape whose write the declaration must name (#484).
async fn point_backup_at_second_root(cp: &crate::ControlPlane) {
    let test_root = i64::try_from(TEST_STORAGE_ROOT_ID.0).unwrap();
    sqlx::query(
        "INSERT INTO library_roots \
         (id, library_id, owner_node_id, provider_kind, provider_locator, display_locator, \
          state, root_epoch, activation_identity, include_globs, exclude_globs, \
          extension_allowlist, scan_mode, symlink_policy, hidden_file_policy, max_depth, \
          stability_seconds, debounce_seconds, default_output_root_id, \
          default_staging_root_id, default_backup_root_id, enabled, created_at, updated_at) \
         SELECT ?, library_id, owner_node_id, provider_kind, '/second', '/second', \
          state, root_epoch, 'second-root', include_globs, exclude_globs, \
          extension_allowlist, scan_mode, symlink_policy, hidden_file_policy, max_depth, \
          stability_seconds, debounce_seconds, NULL, NULL, NULL, enabled, created_at, \
          updated_at FROM library_roots WHERE id = ?",
    )
    .bind(i64::try_from(SECOND_ROOT.0).unwrap())
    .bind(test_root)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query("UPDATE library_roots SET default_backup_root_id = ? WHERE id = ?")
        .bind(i64::try_from(SECOND_ROOT.0).unwrap())
        .bind(test_root)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

fn backup_plan(location: voom_core::FileLocationId) -> WorkflowPlan {
    WorkflowPlan {
        id: "root-backup-test".to_owned(),
        seed: 1,
        nodes: vec![OperationNode {
            id: "backup".to_owned(),
            operation: OperationKind::BackUpFile,
            policy_target: Some(voom_plan::TargetRef::FileLocation { id: location }),
            operation_payload: serde_json::json!({}),
            depends_on: Vec::new(),
            depends_on_selected: Vec::new(),
            provides_selected: None,
        }],
        fan_out: FanOutPolicy { max_files: 1 },
        concurrency: ConcurrencyPolicy {
            max_in_flight_dispatches: 1,
        },
        timing: TimingPolicy {
            base_duration_ms: 10,
            jitter_ms: 0,
        },
    }
}

#[tokio::test]
async fn root_backup_ticket_declares_write_on_the_backup_root() {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", tmp.path().display());
    let _ = voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let location = seed_test_rooted_location(&pool).await.unwrap();
    let cp = crate::ControlPlane::open_with_pool(pool.into(), Arc::new(SystemClock))
        .await
        .unwrap();
    point_backup_at_second_root(&cp).await;
    let job = cp
        .open_job(NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let plan = backup_plan(location);
    let executor = WorkflowExecutor::with_options(
        cp.clone(),
        WorkerRuntimeRegistry::new(),
        WorkflowExecutorOptions::for_tests(),
    );

    let ticket = executor
        .render_node_ticket(&plan, &plan.nodes[0], "workflow-test", job.id, T0)
        .await
        .unwrap();

    let payload =
        WorkflowTicketPayload::parse_ticket(ticket.input.kind.as_str(), ticket.input.payload)
            .unwrap();
    assert_eq!(
        payload.declared_artifact_access.unwrap().entries(),
        [
            ArtifactAccessEntry {
                target: ArtifactAccessTarget::StorageRoot(StorageRootAccess {
                    storage_root_id: SECOND_ROOT,
                }),
                rights: vec![ArtifactAccessRight::Write],
            },
            ArtifactAccessEntry {
                target: ArtifactAccessTarget::FileLocation(FileLocationAccess {
                    storage_root_id: TEST_STORAGE_ROOT_ID,
                    file_location_id: location,
                }),
                rights: vec![ArtifactAccessRight::Read],
            },
        ]
    );
    assert_eq!(
        payload.rendered_payload["destination_storage_root_id"],
        serde_json::json!(SECOND_ROOT.0)
    );
    assert_eq!(
        parent_envelope_output(&payload.rendered_payload).map(|(root, _)| root),
        Some(SECOND_ROOT),
        "the envelope writes where the declaration says"
    );
}
